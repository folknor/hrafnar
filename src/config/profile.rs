//! Harness-specific semantic checks after the shared profile schema is read.
use super::{Harness, Profile};
use crate::harness::{ContextWindow, ModelSpec, Permissions};
use anyhow::{Result, bail};

impl Profile {
    pub(super) fn validate(&self, harness: Harness) -> Result<()> {
        if let Some(env) = &self.env {
            crate::harness::refuse_moved(harness, env)?;
        }
        match harness {
            Harness::Claude => {
                if self.sandbox.is_some() {
                    bail!(
                        "claude does not honour 'sandbox'; remove sandbox from this profile and configure permissions in Claude Code instead"
                    );
                }
                if let Some(env) = &self.env {
                    if env.contains_key(crate::harness::FORCE_5M_VAR) {
                        bail!(
                            "{} in env would not reach a message to the session; remove it and \
                             set prompt_cache_ttl = \"5m\" or \"1h\"",
                            crate::harness::FORCE_5M_VAR
                        );
                    }
                    if self.claudemd.is_some()
                        && env.contains_key(crate::harness::claudemd::DISABLE_MEMORY_VAR)
                    {
                        bail!(
                            "hrafnar sets {} itself for an entry with claudemd; remove it from env",
                            crate::harness::claudemd::DISABLE_MEMORY_VAR
                        );
                    }
                }
            }
            Harness::Maki => {
                if self.sandbox.is_some() {
                    bail!(
                        "maki does not honour 'sandbox'; remove sandbox from this profile and configure permissions in maki's permissions.toml instead"
                    );
                }
            }
            Harness::Agy => {
                if let Some(level) = &self.sandbox
                    && Permissions::profile(harness, Some(level))
                        .recorded_level()
                        .is_none_or(|l| l != "workspace-write" && l != "danger-full-access")
                {
                    bail!(
                        "agy does not honour sandbox = \"{}\": agy has no read-only sandbox and no named profiles; set workspace-write or danger-full-access, or remove sandbox to run on agy's own settings",
                        level.as_str()
                    );
                }
            }
            Harness::Codex | Harness::Grok => {}
        }
        if self.prompt_cache_ttl.is_some() {
            if harness != Harness::Claude {
                bail!("'prompt_cache_ttl' is a claude setting; {harness} has none");
            }
            if self
                .env
                .as_ref()
                .is_some_and(|env| env.contains_key(crate::harness::PromptCacheTtl::VAR))
            {
                bail!(
                    "set the prompt cache TTL once: 'prompt_cache_ttl' and env.{} are the \
                     same setting",
                    crate::harness::PromptCacheTtl::VAR
                );
            }
        }
        if self.claudemd.is_some() && harness != Harness::Claude {
            bail!("'claudemd' is a claude setting; {harness} has none");
        }
        // hrafnar states the switch on every claude launch (`claudemd`);
        // `claudemd = []` is how a profile turns discovery off.
        if harness == Harness::Claude
            && self
                .env
                .as_ref()
                .is_some_and(|env| env.contains_key(crate::harness::claudemd::DISABLE_VAR))
        {
            bail!(
                "hrafnar sets {} itself; remove it from env, and write claudemd = [] for a \
                 session that reads no CLAUDE.md",
                crate::harness::claudemd::DISABLE_VAR
            );
        }
        if let Some(window) = self.context_window {
            self.validate_context_window(harness, window)?;
        }
        if !self.writable_roots.is_empty()
            && !Permissions::profile(harness, self.sandbox.as_ref()).accepts_profile_roots()
        {
            match harness {
                Harness::Claude => bail!(
                    "claude does not honour 'writable_roots'; remove writable_roots from this profile and configure permissions in Claude Code instead"
                ),
                Harness::Maki => bail!(
                    "maki does not honour 'writable_roots'; remove writable_roots from this profile and configure permissions in maki's permissions.toml instead"
                ),
                Harness::Agy | Harness::Codex | Harness::Grok => bail!(
                    "writable_roots are not honoured at this sandbox level; remove writable_roots or set sandbox = \"workspace-write\""
                ),
            }
        }
        ModelSpec::new(
            harness,
            self.model.as_deref(),
            self.effort.as_deref(),
            &self.config,
        )
        .validate(harness)
    }

    /// One spelling per entry, so what the row records is what the child got:
    /// the profile's `env` is applied under hrafnar's value and a codex
    /// `config` override after it, and either would make the record lie.
    fn validate_context_window(&self, harness: Harness, window: ContextWindow) -> Result<()> {
        if !ContextWindow::honoured_by(harness) {
            bail!(
                "'context_window' is a claude and codex setting; {harness} has none, so \
                 remove it from this entry"
            );
        }
        if window.tokens() == 0 {
            bail!("'context_window' must be a positive number of tokens");
        }
        if harness == Harness::Claude {
            if window.tokens() < ContextWindow::CLAUDE_MIN {
                bail!(
                    "'context_window' for claude must be at least {} tokens; claude raises \
                     anything smaller to that",
                    ContextWindow::CLAUDE_MIN
                );
            }
            if self
                .env
                .as_ref()
                .is_some_and(|env| env.contains_key(ContextWindow::CLAUDE_VAR))
            {
                bail!(
                    "set the context window once: 'context_window' and env.{} are the same \
                     setting",
                    ContextWindow::CLAUDE_VAR
                );
            }
        }
        if harness == Harness::Codex
            && self.config.iter().any(|entry| {
                entry
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim() == ContextWindow::CODEX_KEY)
            })
        {
            bail!(
                "set the context window once: 'context_window' and a '{}' config override \
                 are the same setting",
                ContextWindow::CODEX_KEY
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Layer, parse_file};

    #[test]
    fn unsupported_profile_fields_fail_in_every_layer() {
        for layer in [Layer::Local, Layer::Global] {
            for (harness, field) in [
                ("claude", "sandbox = 'read-only'"),
                ("claude", "writable_roots = ['/srv/cache']"),
                ("claude", "config = ['a=b']"),
                ("grok", "config = ['a=b']"),
                ("maki", "sandbox = 'read-only'"),
                ("maki", "writable_roots = ['/srv/cache']"),
                ("maki", "config = ['a=b']"),
                ("maki", "effort = 'high'"),
                ("agy", "sandbox = 'read-only'"),
                ("agy", "sandbox = 'custom'"),
                ("agy", "writable_roots = ['/srv/cache']"),
                (
                    "agy",
                    "sandbox = 'danger-full-access'\nwritable_roots = ['/srv/cache']",
                ),
                ("agy", "config = ['a=b']"),
                ("agy", "effort = 'high'"),
                ("agy", "model = 'gemini-4-neon-xhigh'"),
                ("codex", "writable_roots = ['/srv/cache']"),
                (
                    "grok",
                    "sandbox = 'custom'\nwritable_roots = ['/srv/cache']",
                ),
            ] {
                let error = parse_file(
                    &format!("[profiles.test.{harness}]\n{field}"),
                    "source.toml",
                    layer,
                )
                .expect_err("ignored field must fail")
                .to_string();
                assert!(
                    error.contains(&format!("[profiles.test.{harness}]")),
                    "{error}"
                );
                assert!(error.contains("source.toml"), "{error}");
                assert!(error.contains("remove"), "{error}");
            }
        }
    }

    #[test]
    fn prompt_cache_ttl_is_claudes_and_set_once() {
        for harness in ["codex", "grok", "maki", "agy"] {
            let error = parse_file(
                &format!("[profiles.t.{harness}]\nprompt_cache_ttl = '5m'"),
                "s.toml",
                Layer::Global,
            )
            .expect_err("claude only")
            .to_string();
            assert!(error.contains("claude setting"), "{error}");
        }
        let both = "[profiles.t.claude]\nprompt_cache_ttl = '5m'\n\
                    env = { CLAUDE_CODE_PROMPT_CACHE_TTL = '1h' }";
        let error = parse_file(both, "s.toml", Layer::Global)
            .expect_err("two spellings")
            .to_string();
        assert!(error.contains("once"), "{error}");
        assert!(
            parse_file(
                "[profiles.t.claude]\nprompt_cache_ttl = '2h'",
                "s.toml",
                Layer::Global
            )
            .is_err(),
            "only 5m and 1h"
        );
        let file = parse_file(
            "[profiles.t.claude]\nenv = { CLAUDE_CODE_PROMPT_CACHE_TTL = '5m' }",
            "s.toml",
            Layer::Global,
        )
        .expect("the env spelling loads");
        assert_eq!(
            file.profiles["t"].entries[&Harness::Claude].prompt_cache_ttl(),
            Some(crate::harness::PromptCacheTtl::FiveMinutes),
            "and is read as the setting, so messages carry it"
        );
        let force = |harness: &str| {
            format!("[profiles.t.{harness}]\nenv = {{ FORCE_PROMPT_CACHING_5M = '1' }}")
        };
        let error = parse_file(&force("claude"), "s.toml", Layer::Global)
            .expect_err("a message would lose it")
            .to_string();
        assert!(error.contains("prompt_cache_ttl"), "{error}");
        parse_file(&force("maki"), "s.toml", Layer::Global).expect("claude's alone");
    }

    #[test]
    fn an_entry_cannot_move_sessions_where_a_message_could_not_find_them() {
        let parse = |harness: &str, var: &str| {
            parse_file(
                &format!("[profiles.t.{harness}]\nenv = {{ {var} = '/elsewhere' }}"),
                "s.toml",
                Layer::Global,
            )
        };
        for (harness, var) in [
            ("claude", "HOME"),
            ("claude", "CLAUDE_CONFIG_DIR"),
            ("maki", "HOME"),
            ("maki", "XDG_STATE_HOME"),
            ("agy", "HOME"),
        ] {
            let error = parse(harness, var)
                .expect_err("a message could not find the session")
                .to_string();
            assert!(error.contains(var), "{error}");
            assert!(
                error.contains(&format!("[profiles.t.{harness}]")),
                "{error}"
            );
        }
        for (harness, var) in [
            // Recorded, and selected again by a message.
            ("codex", "CODEX_HOME"),
            ("codex", "HOME"),
            ("grok", "GROK_HOME"),
            ("grok", "HOME"),
            // Moves nothing of the harness's.
            ("agy", "XDG_STATE_HOME"),
            ("maki", "CLAUDE_CONFIG_DIR"),
        ] {
            parse(harness, var).expect("loads");
        }
    }

    #[test]
    fn claudemd_is_claudes_and_owns_its_switch() {
        let parse = |text: &str| parse_file(text, "s.toml", Layer::Global);
        for harness in ["codex", "grok", "maki", "agy"] {
            let error = parse(&format!("[profiles.t.{harness}]\nclaudemd = []"))
                .expect_err("claude only")
                .to_string();
            assert!(error.contains("claude setting"), "{error}");
        }
        let file = parse("[profiles.t.claude]\nclaudemd = ['AGENTS.md', '~/.claude/CLAUDE.md']")
            .expect("loads");
        assert_eq!(
            file.profiles["t"].entries[&Harness::Claude]
                .claudemd
                .as_deref(),
            Some(&["AGENTS.md".to_owned(), "~/.claude/CLAUDE.md".to_owned()][..])
        );
        let empty = parse("[profiles.t.claude]\nclaudemd = []").expect("empty loads");
        assert_eq!(
            empty.profiles["t"].entries[&Harness::Claude].claudemd,
            Some(Vec::new()),
            "empty is set, not unset"
        );
        for entry in ["claudemd = []\n", ""] {
            let error = parse(&format!(
                "[profiles.t.claude]\n{entry}env = {{ CLAUDE_CODE_DISABLE_CLAUDE_MDS = '1' }}"
            ))
            .expect_err("hrafnar sets the switch")
            .to_string();
            assert!(error.contains("remove it from env"), "{error}");
        }
        let memory = "env = { CLAUDE_CODE_DISABLE_AUTO_MEMORY = '1' }";
        let error = parse(&format!("[profiles.t.claude]\nclaudemd = []\n{memory}"))
            .expect_err("set with a list")
            .to_string();
        assert!(error.contains("remove it from env"), "{error}");
        parse(&format!("[profiles.t.claude]\n{memory}")).expect("the entry's own without one");
    }

    #[test]
    fn context_window_is_claudes_and_codexs_and_set_once() {
        let parse = |text: &str| parse_file(text, "s.toml", Layer::Global);
        for harness in ["grok", "maki", "agy"] {
            let error = parse(&format!("[profiles.t.{harness}]\ncontext_window = 400000"))
                .expect_err("claude and codex only")
                .to_string();
            assert!(error.contains("claude and codex setting"), "{error}");
        }
        for harness in ["claude", "codex"] {
            let file = parse(&format!("[profiles.t.{harness}]\ncontext_window = 400000"))
                .expect("honoured");
            let entry = &file.profiles["t"].entries[&harness.parse::<Harness>().expect("harness")];
            assert_eq!(
                entry.context_window.map(ContextWindow::tokens),
                Some(400_000)
            );
            assert!(
                parse(&format!("[profiles.t.{harness}]\ncontext_window = 0")).is_err(),
                "zero is no window"
            );
            assert!(
                parse(&format!("[profiles.t.{harness}]\ncontext_window = -1")).is_err(),
                "negative"
            );
            assert!(
                parse(&format!("[profiles.t.{harness}]\ncontext_window = '400k'")).is_err(),
                "a number, not a string"
            );
        }
        let error = parse("[profiles.t.claude]\ncontext_window = 99999")
            .expect_err("below claude's floor")
            .to_string();
        assert!(error.contains("100000"), "{error}");
        parse("[profiles.t.codex]\ncontext_window = 99999").expect("codex has no floor");
        let error = parse(
            "[profiles.t.claude]\ncontext_window = 400000\n\
             env = { CLAUDE_CODE_AUTO_COMPACT_WINDOW = '500000' }",
        )
        .expect_err("two spellings")
        .to_string();
        assert!(error.contains("once"), "{error}");
        let error = parse(
            "[profiles.t.codex]\ncontext_window = 400000\n\
             config = ['model_context_window = 500000']",
        )
        .expect_err("two spellings")
        .to_string();
        assert!(error.contains("once"), "{error}");
        parse("[profiles.t.codex]\nconfig = ['model_context_window=500000']")
            .expect("the raw override alone is still the operator's to write");
    }

    #[test]
    fn supported_profiles_and_harmless_empty_lists_still_load() {
        for harness in Harness::all() {
            // maki honours a model but not an effort, and agy offers only its
            // own models with the effort in the id (see ModelSpec::validate).
            let (model, effort) = match harness {
                Harness::Maki => ("m", ""),
                Harness::Agy => (crate::harness::AGY_DEFAULT_MODEL, ""),
                Harness::Claude | Harness::Codex | Harness::Grok => ("m", "\neffort='high'"),
            };
            parse_file(
                &format!(
                    "[profiles.test.{harness}]\nmodel='{model}'{effort}\nconfig=[]\nwritable_roots=[]"
                ),
                "source",
                Layer::Local,
            )
            .expect("every provider applies its supported selectors");
        }
        for (harness, level) in [
            ("codex", "workspace-write"),
            ("grok", "workspace-write"),
            ("grok", "workspace"),
            ("agy", "workspace-write"),
        ] {
            parse_file(
                &format!(
                    "[profiles.test.{harness}]\nsandbox='{level}'\nwritable_roots=['/srv/cache']"
                ),
                "source",
                Layer::Local,
            )
            .expect("honoured roots remain supported");
        }
    }

    #[test]
    fn invalid_selector_types_fail_with_repair_instructions() {
        let error = parse_file(
            "[profiles.test.codex]\nconfig=['model_reasoning_effort=123']",
            "source",
            Layer::Local,
        )
        .expect_err("invalid scalar")
        .to_string();
        assert!(error.contains("model_reasoning_effort"), "{error}");
        assert!(error.contains("string"), "{error}");
    }
}
