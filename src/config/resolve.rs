//! Combining the local and global layers into one `HrafnarConfig`. Every
//! resolved value is `Sourced` (layer and table), and each profile records
//! its layer and table, so `hrafnar list --all` can show where it came from.
//! The tests are in `resolve/tests.rs`.
//!
//! The rules, and why:
//!
//! - Archetypes are a union, the project winning per name, because a project
//!   owns its domain archetypes.
//! - Each `[_defaults]` key comes whole from the first layer that sets it.
//! - Profiles are add-only: a project may add a profile but never redefine a
//!   global one. Otherwise `-p deep` would run something different in one
//!   project than everywhere else, and a field of a run could come from a
//!   table that never mentioned it.
//! - `[_audit]` is always the project's, because the audit id identifies the
//!   project. A `.hrafnar.toml` holding only `[_audit]` is a complete config.
//! - Standing writable roots are a union of this host's `[_hosts.<host>]`
//!   writable_roots and the project's `[_sandbox]`.
//! - The claude token command is this host's `[_hosts.<host>]` one when its
//!   table sets the key (`""` meaning none), else `[_defaults]`'s. Both are
//!   global only.

use super::{ConfigFile, ConfigFiles, HrafnarConfig, Layer, ProfileDef, Sourced};
use anyhow::{Result, bail};
use std::collections::BTreeMap;

/// The file a layer was read from, for errors that name both files.
fn layer_file(files: &ConfigFiles, layer: Layer) -> String {
    let path = match layer {
        Layer::Local => files.local.as_deref(),
        Layer::Global => files.global.as_deref(),
    };
    match path {
        Some(p) => p.display().to_string(),
        None => format!("the {} config", layer.as_str()),
    }
}

/// Resolve the local and (optional) global layers for `hostname`, which
/// selects this host's `[_hosts.<host>]` table.
///
/// Archetypes and each `[_defaults]` key are first-definition-wins over the
/// precedence order local, then global. Profiles are add-only: a name both
/// layers define is an error.
pub fn resolve(
    local: ConfigFile,
    global: Option<ConfigFile>,
    hostname: &str,
    files: ConfigFiles,
) -> super::Result<HrafnarConfig> {
    let hostname = &crate::host::Host::new(hostname);
    let project_root = files
        .local
        .as_deref()
        .map(crate::project::ProjectRoot::from_config_path)
        .transpose()?;
    resolve_inner(local, global, hostname, files, project_root)
        .map_err(|source| super::ConfigError::Resolve { source })
}

fn resolve_inner(
    local: ConfigFile,
    global: Option<ConfigFile>,
    hostname: &crate::host::Host,
    files: ConfigFiles,
    project_root: Option<crate::project::ProjectRoot>,
) -> Result<HrafnarConfig> {
    let audit = local.audit.clone();
    let mut layers: Vec<(Layer, ConfigFile)> = vec![(Layer::Local, local)];
    if let Some(g) = global {
        layers.push((Layer::Global, g));
    }

    let mut archetypes: BTreeMap<String, Sourced<String>> = BTreeMap::new();
    let mut profile: Option<Sourced<String>> = None;
    let mut stall_timeout_secs: Option<Sourced<super::StallTimeout>> = None;
    let mut claude_token: Option<Sourced<Option<String>>> = None;
    let mut prefer: Option<Sourced<Vec<super::Harness>>> = None;
    let mut profiles: BTreeMap<String, ProfileDef> = BTreeMap::new();
    let mut projects = BTreeMap::new();
    let mut host_table = None;
    let mut host_roots = None;
    let mut project_roots = None;

    for (layer, mut file) in layers {
        // `parse_file` lets only a project file carry `[_sandbox]`, and only
        // the global file `[_hosts]`.
        if let Some(s) = file.sandbox.take() {
            project_roots = Some(Sourced {
                value: s.writable_roots,
                layer,
                table: "[_sandbox]".into(),
            });
        }
        let global_command = if layer == Layer::Global {
            file.defaults.claude_token_command.take()
        } else {
            None
        };
        if let Some(mine) = file.hosts.remove(hostname) {
            // A named `-C` selection checks this same registry in
            // `global_projects` before the full project config is loaded;
            // both passes use this helper.
            crate::project::registry::check_projects(&mine.projects, &mine.table, layer.as_str())?;
            projects = mine.projects;
            host_table = Some(mine.table.clone());
            if let Some(roots) = mine.writable_roots {
                host_roots = Some(Sourced {
                    value: roots,
                    layer,
                    table: mine.table.clone(),
                });
            }
            if let Some(command) = mine.claude_token_command {
                claude_token = Some(Sourced {
                    value: (!command.is_empty()).then_some(command),
                    layer,
                    table: mine.table,
                });
            }
        }
        if claude_token.is_none()
            && let Some(command) = global_command
        {
            claude_token = Some(Sourced {
                value: Some(command),
                layer,
                table: "[_defaults]".into(),
            });
        }
        for (name, prime) in file.archetypes {
            archetypes.entry(name).or_insert_with(|| Sourced {
                value: prime,
                layer,
                table: "[archetypes]".into(),
            });
        }
        if profile.is_none()
            && let Some(p) = file.defaults.profile
        {
            profile = Some(Sourced {
                value: p,
                layer,
                table: "[_defaults]".into(),
            });
        }
        if stall_timeout_secs.is_none()
            && let Some(s) = file.defaults.stall_timeout_secs
        {
            stall_timeout_secs = Some(Sourced {
                value: s,
                layer,
                table: "[_defaults]".into(),
            });
        }
        if prefer.is_none()
            && let Some(p) = file.defaults.prefer
        {
            prefer = Some(Sourced {
                value: p,
                layer,
                table: "[_defaults]".into(),
            });
        }
        // Profiles are add-only across layers. A project may define new ones,
        // but redefining a global profile is refused: a checked-out repo's
        // config must not be able to change what `-p <name>` means everywhere
        // else (swap its model, widen its sandbox, add env), for the same
        // reason `claude_token_command` is global-only.
        for (name, mut def) in file.profiles {
            // The layer is the slot the file was resolved in.
            def.layer = layer;
            if let Some(earlier) = profiles.get(&name) {
                bail!(
                    "profile '{name}' is defined in both {} and {}\n  \
                     A project may add profiles but not redefine a global one: pick \
                     another name for the project's profile.",
                    layer_file(&files, earlier.layer),
                    layer_file(&files, def.layer)
                );
            }
            profiles.insert(name, def);
        }
    }

    Ok(HrafnarConfig {
        archetypes,
        audit,
        profile,
        stall_timeout_secs,
        claude_token,
        prefer,
        profiles,
        hostname: hostname.clone(),
        files,
        project_root,
        projects,
        host_table,
        // A union, host then project: a project cannot subtract a grant the
        // operator made for every project on this host.
        sandbox_roots: host_roots.into_iter().chain(project_roots).collect(),
    })
}

#[cfg(test)]
mod tests;
