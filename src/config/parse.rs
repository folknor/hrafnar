//! Parsing one config file. The sections (`[archetypes]`, `[profiles]`,
//! `[_defaults]`, `[_audit]`, `[_sandbox]`, `[_hosts]`) are peeled off a `toml::Table`,
//! and anything left over is an unknown section.
//! Each `[profiles.<name>]` holds an optional `comment` and `nested`, and one entry per
//! harness, each read strictly as a `Profile`, so a misspelled field is still
//! an error. `[_audit]` in the global file is an error. The format itself is
//! documented in `docs/config.md` and `docs/profiles.md`.

use super::{
    AuditConfig, BARE, CONFIG_FILENAME, ConfigFile, DefaultsConfig, Harness, Layer, Profile,
    ProfileDef, reserved_names, toml_key,
};
use anyhow::{Result, bail};
use std::collections::BTreeMap;

/// Parse one config file. `origin` names it in errors. Checks everything that
/// can be checked within the file alone. A host's project names are checked
/// later, once the current host is known, by `resolve` or `global_projects`.
pub fn parse_file(raw: &str, origin: &str, layer: Layer) -> super::Result<ConfigFile> {
    parse_file_inner(raw, origin, layer).map_err(|source| super::ConfigError::InvalidFile {
        origin: origin.to_string(),
        source,
    })
}

fn parse_file_inner(raw: &str, origin: &str, layer: Layer) -> Result<ConfigFile> {
    // Parse to a table first, then peel off the sections by name. This avoids
    // serde `flatten`, which does not coexist with a sibling named field
    // (`archetypes`).
    let mut table: toml::Table =
        toml::from_str(raw).map_err(|e| anyhow::anyhow!("failed to parse {origin}: {e}"))?;

    let audit: AuditConfig = match table.remove("_audit") {
        Some(_) if layer == Layer::Global => bail!(
            "[_audit] in {origin}: the audit block identifies a project, so it belongs \
             in that project's {CONFIG_FILENAME}, not in the global config"
        ),
        Some(v) => v
            .try_into()
            .map_err(|e| anyhow::anyhow!("[_audit] in {origin}: {e}"))?,
        None => AuditConfig::default(),
    };
    let defaults: DefaultsConfig = match table.remove("_defaults") {
        Some(v) => v
            .try_into()
            .map_err(|e| anyhow::anyhow!("[_defaults] in {origin}: {e}"))?,
        None => DefaultsConfig::default(),
    };
    if let Some(command) = &defaults.claude_token_command {
        if layer == Layer::Local {
            bail!(
                "[_defaults].claude_token_command in {origin}: a command hrafnar runs to fetch a \
                 credential belongs in the global config; one named by a project's \
                 {CONFIG_FILENAME} would run code from any checkout"
            );
        }
        check_token_command(command, &format!("[_defaults] in {origin}"), false)?;
    }
    // The global file's per-host tables all live under [_hosts]; the older
    // [_projects.HOST] and [_sandbox.HOST] are pointed at their new home.
    if layer == Layer::Global {
        if table.contains_key("_projects") {
            bail!(
                "[_projects.HOST] in {origin}: a host's project registry is now \
                 [_hosts.HOST.projects]\n  Rename each [_projects.HOST] to [_hosts.HOST.projects]."
            );
        }
        if table.contains_key("_sandbox") {
            bail!(
                "[_sandbox.HOST] in {origin}: a host's standing writable roots are now \
                 writable_roots in [_hosts.HOST]\n  Move each table's writable_roots there."
            );
        }
    }
    if layer == Layer::Local {
        for (key, what) in [
            ("_projects", "the project registry"),
            ("_hosts", "per-host settings"),
        ] {
            if table.contains_key(key) {
                bail!(
                    "[{key}] in {origin}: {what} belong in the global config, under \
                     [_hosts.HOST], not in a project's {CONFIG_FILENAME}"
                );
            }
        }
    }
    let hosts = match table.remove("_hosts") {
        None => BTreeMap::new(),
        Some(toml::Value::Table(t)) => parse_hosts(t, origin)?,
        Some(_) => bail!("[_hosts] in {origin}: expected [_hosts.HOST] tables"),
    };
    let sandbox = match table.remove("_sandbox") {
        None => None,
        Some(toml::Value::Table(t)) => {
            if let Some((key, _)) = t.iter().find(|(_, v)| v.is_table()) {
                bail!(
                    "[_sandbox.{}] in {origin}: per-host settings belong in the global \
                     config, under [_hosts.HOST]; a project's {CONFIG_FILENAME} takes \
                     [_sandbox] itself",
                    toml_key(key)
                );
            }
            Some(
                toml::Value::Table(t)
                    .try_into()
                    .map_err(|e| anyhow::anyhow!("[_sandbox] in {origin}: {e}"))?,
            )
        }
        Some(_) => bail!("[_sandbox] in {origin}: expected a table"),
    };
    let archetypes: BTreeMap<String, String> = match table.remove("archetypes") {
        Some(v) => v
            .try_into()
            .map_err(|e| anyhow::anyhow!("[archetypes] in {origin}: {e}"))?,
        None => BTreeMap::new(),
    };
    let profiles = match table.remove("profiles") {
        Some(toml::Value::Table(t)) => parse_profiles(t, origin, layer)?,
        Some(_) => bail!("[profiles] in {origin}: expected a table of [profiles.<name>] tables"),
        None => BTreeMap::new(),
    };

    if let Some(key) = table.keys().next() {
        bail!(
            "unknown section '{key}' in {origin}\n  \
             Sections are [archetypes], [profiles.<name>], [_defaults], [_audit], \
             [_sandbox] and, in the global config, [_hosts.<host>]."
        );
    }

    for (name, prime) in &archetypes {
        if reserved_names().contains(name) {
            bail!("'{name}' is a reserved name and cannot be used as an archetype in {origin}");
        }
        if name == BARE && !prime.trim().is_empty() {
            bail!(
                "archetype 'bare' in {origin} has a prompt, but `bare` means no archetype \
                 (`-a bare` sends only stdin)\n  \
                 Give it an empty prompt (bare = \"\") or rename it."
            );
        }
    }

    Ok(ConfigFile {
        archetypes,
        audit,
        defaults,
        profiles,
        hosts,
        sandbox,
    })
}

/// `[_hosts.<host>]` tables, keyed by the host's normal form (`crate::host`).
/// Two keys naming one host are an error for the whole file: each would
/// otherwise contribute settings to the same machine. A host's project
/// registry is checked only on that host (`resolve`, `global_projects`).
fn parse_hosts(
    t: toml::Table,
    origin: &str,
) -> Result<BTreeMap<crate::host::Host, super::HostSection>> {
    let mut hosts: BTreeMap<crate::host::Host, super::HostSection> = BTreeMap::new();
    for (key, value) in t {
        let table = format!("[_hosts.{}]", toml_key(&key));
        let at = format!("{table} in {origin}");
        if !value.is_table() {
            bail!(
                "[_hosts] in {origin}: expected [_hosts.HOST] tables; found `{key}` directly \
                 under [_hosts]"
            );
        }
        let raw: super::HostTable = value.try_into().map_err(|e| anyhow::anyhow!("{at}: {e}"))?;
        if let Some(command) = &raw.claude_token_command {
            check_token_command(command, &at, true)?;
        }
        if !crate::host::is_name(&key) {
            bail!("{at}: not a host name (letters, digits, `-` and `.`)");
        }
        let host = crate::host::Host::new(&key);
        if let Some(prev) = hosts.get(&host) {
            bail!(
                "{} and {table} in {origin} both name the host `{host}`: host names match \
                 ignoring case and anything from the first dot\n  Merge them into one table.",
                prev.table
            );
        }
        hosts.insert(
            host,
            super::HostSection {
                table,
                projects: raw.projects,
                writable_roots: raw.writable_roots,
                claude_token_command: raw.claude_token_command,
            },
        );
    }
    Ok(hosts)
}

/// A claude token command is a command, or, in a host table, the empty
/// string that turns `[_defaults]`'s off for that host. Text that is only
/// whitespace is neither, and is refused rather than guessed at.
fn check_token_command(command: &str, at: &str, may_be_empty: bool) -> Result<()> {
    if command.is_empty() && may_be_empty {
        return Ok(());
    }
    if command.trim().is_empty() {
        bail!(
            "{at}: claude_token_command is blank{}",
            if may_be_empty {
                "; \"\" turns [_defaults]'s off for this host"
            } else {
                ""
            }
        );
    }
    Ok(())
}

/// Keys of a harness entry, so a profile that writes one at the top level
/// (the format before profiles held one entry per harness) is told where it
/// goes rather than only that the key is unknown.
const ENTRY_KEYS: &[&str] = &[
    "model",
    "effort",
    "sandbox",
    "env",
    "config",
    "writable_roots",
    "prompt_cache_ttl",
    "context_window",
    "claudemd",
];

/// `[profiles.<name>]` tables: an optional `comment` and `nested`, and one entry per
/// harness, `[profiles.<name>.<harness>]`, each read strictly as a `Profile`
/// and validated against its harness. Any other key is an error, and so is a
/// profile with no harness entry.
fn parse_profiles(
    t: toml::Table,
    origin: &str,
    layer: Layer,
) -> Result<BTreeMap<String, ProfileDef>> {
    let mut out = BTreeMap::new();
    for (name, v) in t {
        let table = format!("[profiles.{}]", toml_key(&name));
        let at = format!("{table} in {origin}");
        let entry_table = |harness: &str| format!("[profiles.{}.{harness}]", toml_key(&name));
        let toml::Value::Table(fields) = v else {
            bail!("{at}: expected a table");
        };
        let mut comment = None;
        let mut nested = crate::config::Nested::default();
        let mut entries = BTreeMap::new();
        for (key, value) in fields {
            if key == "comment" {
                let toml::Value::String(c) = value else {
                    bail!("{at}: `comment` must be a string");
                };
                comment = Some(c);
                continue;
            }
            if key == "nested" {
                nested = match &value {
                    toml::Value::String(s) => crate::config::Nested::parse(s),
                    _ => None,
                }
                .ok_or_else(|| {
                    anyhow::anyhow!("{at}: `nested` must be \"required\" or \"optional\"")
                })?;
                continue;
            }
            let Ok(harness) = key.parse::<Harness>() else {
                let hint = if ENTRY_KEYS.contains(&key.as_str()) {
                    format!(
                        "\n  `{key}` belongs to one harness: move it under {}.",
                        entry_table("<harness>")
                    )
                } else {
                    String::new()
                };
                bail!(
                    "{at}: unknown key '{key}'; a profile takes `comment`, `nested` and one entry \
                     per harness ({}){hint}",
                    Harness::supported()
                );
            };
            let at = format!("{} in {origin}", entry_table(harness.as_str()));
            let profile: Profile = match value {
                toml::Value::Table(_) => {
                    value.try_into().map_err(|e| anyhow::anyhow!("{at}: {e}"))?
                }
                _ => bail!(
                    "{at}: expected a table of settings (`{harness} = {{}}` for its defaults)"
                ),
            };
            profile
                .validate(harness)
                .map_err(|e| anyhow::anyhow!("{at}: {e}"))?;
            entries.insert(harness, profile);
        }
        if entries.is_empty() {
            bail!(
                "{at}: no harness entry; a profile names at least one harness it runs on \
                 ({}), as {} (`{{}}` for that harness's defaults)",
                Harness::supported(),
                entry_table("<harness>")
            );
        }
        out.insert(
            name,
            ProfileDef {
                comment,
                nested,
                entries,
                layer,
                table,
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::{HrafnarConfig, resolve};
    use super::*;

    /// Parse a single local file and resolve it alone, as a project with no
    /// global config would be.
    fn local_only(raw: &str) -> Result<HrafnarConfig> {
        Ok(resolve(
            parse_file(raw, "local", Layer::Local)?,
            None,
            "h",
            crate::config::ConfigFiles::default(),
        )?)
    }

    /// A project file naming a command hrafnar would run is code execution
    /// from any checkout; only the operator's global file may.
    #[test]
    fn claude_token_command_is_global_only() {
        let raw = "[_defaults]\nclaude_token_command = \"echo t\"\n";
        let err = local_only(raw).unwrap_err().to_string();
        assert!(err.contains("global config"), "{err}");
        let cfg = resolve(
            parse_file("", "local", Layer::Local).unwrap(),
            Some(parse_file(raw, "global", Layer::Global).unwrap()),
            "h",
            crate::config::ConfigFiles::default(),
        )
        .unwrap();
        assert_eq!(cfg.claude_token_command(), Some("echo t"));
        // A host table is global-only too.
        let err = local_only("[_hosts.h]\nclaude_token_command = \"echo t\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("global config"), "{err}");
    }

    fn resolved(local: &str, global: &str, host: &str) -> Result<HrafnarConfig> {
        Ok(resolve(
            parse_file(local, "local", Layer::Local)?,
            Some(parse_file(global, "global", Layer::Global)?),
            host,
            crate::config::ConfigFiles::default(),
        )?)
    }

    /// This host's table, then the project's, each kept as written with its
    /// source; another host's table is not read.
    #[test]
    fn standing_roots_union_this_hosts_table_and_the_projects() {
        let cfg = resolved(
            "[_sandbox]\nwritable_roots = ['/srv/project']\n",
            "[_hosts.h]\nwritable_roots = ['/mnt/store']\n[_hosts.other]\nwritable_roots = ['/nope']\n",
            "h",
        )
        .unwrap();
        let got: Vec<_> = cfg
            .sandbox_roots
            .iter()
            .map(|s| (s.layer, s.table.as_str(), s.value.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (Layer::Global, "[_hosts.h]", vec!["/mnt/store".to_string()]),
                (Layer::Local, "[_sandbox]", vec!["/srv/project".to_string()]),
            ]
        );
        assert!(resolved("", "", "h").unwrap().sandbox_roots.is_empty());
    }

    /// One global file may serve several machines, so it takes only
    /// per-host tables; a project file takes only its own.
    #[test]
    fn each_file_takes_only_its_own_form_of_sandbox() {
        let err = resolved("", "[_sandbox]\nwritable_roots = ['/x']\n", "h")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[_hosts.HOST]"), "{err}");
        let err = local_only("[_sandbox.h]\nwritable_roots = ['/x']\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("belong in the global config"), "{err}");
        let err = local_only("[_sandbox]\nwritable_root = ['/x']\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("writable_root"), "{err}");
    }

    #[test]
    fn parses_archetypes() {
        let raw = "\
[archetypes]
security = \"be a security expert\"
bugs = \"find edge cases\"
";
        let cfg = local_only(raw).unwrap();
        assert_eq!(cfg.archetypes.len(), 2);
        assert_eq!(cfg.archetype("security"), Some("be a security expert"));
        assert_eq!(cfg.archetype("bugs"), Some("find edge cases"));
    }

    #[test]
    fn parses_profiles_with_one_entry_per_harness() {
        let raw = "\
[profiles.review]
comment = \"Standard reviewer.\"
codex = { model = \"gpt-5.6-terra\", effort = \"low\", sandbox = \"workspace-write\" }
claude = { model = \"Opus 4.8\", env = { ANTHROPIC_BASE_URL = \"http://localhost:8787\" } }

[profiles.plain]
grok = {}
";
        let cfg = local_only(raw).unwrap();
        let review = cfg.resolve_profile("review").unwrap();
        assert_eq!(review.table, "[profiles.review]");
        assert_eq!(review.layer, Layer::Local);
        assert_eq!(review.comment.as_deref(), Some("Standard reviewer."));
        assert_eq!(
            review.harnesses().collect::<Vec<_>>(),
            [Harness::Claude, Harness::Codex]
        );
        let claude = review.entry(Harness::Claude).unwrap();
        assert_eq!(claude.table, "[profiles.review.claude]");
        assert_eq!(claude.profile.model.as_deref(), Some("Opus 4.8"));
        assert_eq!(
            claude.profile.env.as_ref().unwrap()["ANTHROPIC_BASE_URL"],
            "http://localhost:8787"
        );
        let codex = review.entry(Harness::Codex).unwrap();
        assert_eq!(
            codex
                .profile
                .sandbox
                .as_ref()
                .map(crate::config::SandboxLevel::as_str),
            Some("workspace-write")
        );
        assert!(review.entry(Harness::Grok).is_none());
        // An empty entry is that harness on its own defaults.
        let plain = cfg.resolve_profile("plain").unwrap();
        assert!(plain.comment.is_none());
        assert!(plain.entries[&Harness::Grok].model.is_none());
        assert!(cfg.resolve_profile("nope").is_none());
    }

    #[test]
    fn a_dotted_profile_name_is_quoted_in_entry_tables() {
        let cfg = local_only("[profiles.\"a.b\".codex]\n").unwrap();
        let def = cfg.resolve_profile("a.b").unwrap();
        assert_eq!(def.table, "[profiles.\"a.b\"]");
        assert_eq!(
            def.entry(Harness::Codex).unwrap().table,
            "[profiles.\"a.b\".codex]"
        );
    }

    #[test]
    fn a_profile_needs_a_harness_entry() {
        for raw in ["[profiles.x]\n", "[profiles.x]\ncomment = \"c\"\n"] {
            let err = local_only(raw).unwrap_err().to_string();
            assert!(err.contains("no harness entry"), "{err}");
            assert!(err.contains("[profiles.x]"), "{err}");
        }
    }

    #[test]
    fn unknown_profile_keys_name_the_allowed_ones() {
        let err = local_only("[profiles.x]\ngpt = {}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown key 'gpt'"), "{err}");
        assert!(err.contains("`comment`"), "{err}");
        assert!(err.contains("claude, codex, grok, maki"), "{err}");
        // An entry setting written at the profile level is pointed at its home.
        let err = local_only("[profiles.x]\nmodel = \"m\"\ncodex = {}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown key 'model'"), "{err}");
        assert!(
            err.contains("move it under [profiles.x.<harness>]"),
            "{err}"
        );
    }

    #[test]
    fn entries_and_comments_must_have_the_right_shape() {
        let err = local_only("[profiles.x]\ncodex = \"gpt\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[profiles.x.codex]"), "{err}");
        assert!(err.contains("expected a table"), "{err}");
        let err = local_only("[profiles.x]\ncomment = 1\ncodex = {}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`comment` must be a string"), "{err}");
    }

    #[test]
    fn nested_is_a_profile_setting_with_two_values() {
        let cfg = local_only(
            "[profiles.o]\nnested = \"required\"\nclaude = {}\n[profiles.p]\ncodex = {}\n",
        )
        .unwrap();
        assert_eq!(
            cfg.resolve_profile("o").unwrap().nested,
            crate::config::Nested::Required
        );
        assert_eq!(
            cfg.resolve_profile("p").unwrap().nested,
            crate::config::Nested::Optional
        );
        for bad in ["\"always\"", "true"] {
            let err = local_only(&format!("[profiles.o]\nnested = {bad}\nclaude = {{}}\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("`nested` must be"), "{err}");
        }
        // A profile setting, not a harness one.
        let err = local_only("[profiles.o.claude]\nnested = \"required\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("nested"), "{err}");
    }

    #[test]
    fn a_misspelled_entry_key_is_still_an_error() {
        let err = local_only("[profiles.x.codex]\nmodle = \"m\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("modle"), "{err}");
        assert!(err.contains("[profiles.x.codex]"), "{err}");
    }

    #[test]
    fn each_entry_is_validated_against_its_own_harness() {
        // sandbox is fine for codex, refused for claude, in the same profile.
        let err = local_only(
            "[profiles.x]\ncodex = { sandbox = \"read-only\" }\nclaude = { sandbox = \"read-only\" }\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("[profiles.x.claude]"), "{err}");
        assert!(err.contains("claude does not honour 'sandbox'"), "{err}");
    }

    #[test]
    fn parses_defaults_prefer() {
        let cfg = local_only("[_defaults]\nprefer = [\"codex\", \"claude\"]\n").unwrap();
        assert_eq!(cfg.prefer(), [Harness::Codex, Harness::Claude]);
        let err = local_only("[_defaults]\nprefer = [\"gpt\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("gpt"), "{err}");
    }

    #[test]
    fn empty_config_parses() {
        let cfg = local_only("").unwrap();
        assert!(cfg.archetypes.is_empty());
        assert!(cfg.profiles.is_empty());
        assert!(cfg.profile.is_none());
    }

    #[test]
    fn parses_defaults_profile() {
        let cfg =
            local_only("[_defaults]\nprofile = \"deep\"\n[profiles.deep]\ncodex = {}\n").unwrap();
        assert_eq!(cfg.default_profile(), Some("deep"));
    }

    #[test]
    fn unrecognized_config_uses_generic_errors() {
        for (raw, expected) in [
            ("[myhost.codex.deep]", "unknown section 'myhost'"),
            ("[codex.deep]", "unknown section 'codex'"),
            ("[_groups]", "unknown section '_groups'"),
            ("[profiles.x]\nprovider = 'codex'", "unknown key 'provider'"),
            (
                "[_defaults]\nprovider = 'codex'",
                "unknown field `provider`",
            ),
            (
                "[_defaults]\nproviders = ['codex']",
                "unknown field `providers`",
            ),
        ] {
            let err = local_only(raw).unwrap_err().to_string();
            assert!(err.contains(expected), "{raw}: {err}");
        }
    }

    #[test]
    fn config_and_resume_are_available_as_archetype_names() {
        assert!(local_only("[archetypes]\nconfig = 'a'\nresume = 'b'").is_ok());
    }

    #[test]
    fn reserved_archetype_name_errors() {
        let err = local_only("[archetypes]\nhelp = \"a\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved"), "{err}");
    }

    #[test]
    fn subcommand_names_are_reserved_as_archetype_names() {
        for name in ["sessions", "help", "init", "incidents"] {
            let as_archetype = format!("[archetypes]\n{name} = \"x\"\n");
            let err = local_only(&as_archetype).unwrap_err().to_string();
            assert!(err.contains("reserved"), "{name} as archetype: {err}");
        }
    }

    #[test]
    fn bare_may_only_be_an_empty_archetype() {
        assert!(local_only("[archetypes]\nbare = \"\"\n").is_ok());
        let err = local_only("[archetypes]\nbare = \"be terse\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("bare"), "{err}");
    }
}
