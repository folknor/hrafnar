//! Harness-specific semantic checks after the shared profile schema is read.
use super::{Harness, Profile};
use crate::harness::{ModelSpec, Permissions};
use anyhow::{Result, bail};

impl Profile {
    pub(super) fn validate(&self, harness: Harness) -> Result<()> {
        match harness {
            Harness::Claude => {
                if self.sandbox.is_some() {
                    bail!(
                        "claude does not honour 'sandbox'; remove sandbox from this profile and configure permissions in Claude Code instead"
                    );
                }
            }
            Harness::Maki => {
                if self.sandbox.is_some() {
                    bail!(
                        "maki does not honour 'sandbox'; remove sandbox from this profile and configure permissions in maki's permissions.toml instead"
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
                Harness::Codex | Harness::Grok => bail!(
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
        for harness in ["codex", "grok", "maki"] {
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
    }

    #[test]
    fn supported_profiles_and_harmless_empty_lists_still_load() {
        for harness in Harness::all() {
            // maki honours a model but not an effort (see ModelSpec::validate).
            let effort = match harness {
                Harness::Maki => "",
                Harness::Claude | Harness::Codex | Harness::Grok => "\neffort='high'",
            };
            parse_file(
                &format!(
                    "[profiles.test.{harness}]\nmodel='m'{effort}\nconfig=[]\nwritable_roots=[]"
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
