//! Complete launch requests. Preparation still belongs to `invoke`: a fresh
//! identity and effective permission grants need not exist when this is built.
use super::{Harness, ModelSpec, Permissions, SessionStart};
use crate::{config, sessions};
use std::{collections::BTreeMap, path::PathBuf};

/// The winning definition selected for this invocation, not session lineage or
/// proof that the requested launch succeeded. No environment values are saved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProfileOrigin {
    pub layer: String,
    pub table: String,
}

/// Claude's prompt cache TTL, set through `CLAUDE_CODE_PROMPT_CACHE_TTL`
/// (claude reads it per process, so a resume takes it as a fresh run does;
/// `scripts/claude_cache_ttl.sh` checks claude honours it). A launch policy,
/// like model and effort: recorded on every row and inherited by a message,
/// because a message carries no profile env and would otherwise revert to
/// whatever its own environment says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl PromptCacheTtl {
    /// The variable claude reads it from.
    pub const VAR: &'static str = "CLAUDE_CODE_PROMPT_CACHE_TTL";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "5m" => Some(Self::FiveMinutes),
            "1h" => Some(Self::OneHour),
            _ => None,
        }
    }
}

impl std::fmt::Display for PromptCacheTtl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The context window a run works in, in tokens: how full the conversation
/// may get before the harness compacts it. A launch policy like the prompt
/// cache TTL: recorded on every row and inherited by a message, which would
/// otherwise revert to the harness's own default (claude's `auto` is a value
/// Anthropic retunes under us).
///
/// - claude: `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, which claude reads per
///   process and ranks above `--autocompact` and every settings scope, so
///   setting it also overrides whatever value hrafnar's own environment
///   carries. Unsuffixed it counts tokens. Claude raises anything below
///   `CLAUDE_MIN` to it and caps it at the model's real window, and compacts
///   a little below it (about 367K of 400K).
/// - codex: `-c model_context_window=N`, which replaces the model catalog's
///   window, silently clamped to the model's `max_context_window`. Codex
///   compacts at 90% of it, and an unconfigurable 95% forces compaction.
///   Codex's own subagents reset it, so it never reaches them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ContextWindow(u64);

impl ContextWindow {
    /// The variable claude reads it from.
    pub const CLAUDE_VAR: &'static str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
    /// The codex config key it is passed as.
    pub const CODEX_KEY: &'static str = "model_context_window";
    /// The smallest window claude accepts.
    pub const CLAUDE_MIN: u64 = 100_000;

    pub fn new(tokens: u64) -> Self {
        Self(tokens)
    }

    pub fn tokens(self) -> u64 {
        self.0
    }

    /// Only claude and codex honour the configured context window.
    pub fn honoured_by(harness: Harness) -> bool {
        matches!(harness, Harness::Claude | Harness::Codex)
    }
}

impl std::fmt::Display for ContextWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone)]
pub struct RunSettings {
    pub(super) selection: ModelSpec,
    pub(super) permissions: Permissions,
    /// Requested roots; effective grants live in PermissionPlan and the result.
    pub(super) writable_roots: Vec<String>,
    pub(super) env: Option<BTreeMap<String, String>>,
    pub(super) config: Vec<String>,
    origin: Option<ProfileOrigin>,
    /// Claude only: a token from `claude_token_command`, passed to the child
    /// as `CLAUDE_CODE_OAUTH_TOKEN`. Its presence is recorded; never its value.
    pub(super) claude_token: Option<super::claude_token::ClaudeToken>,
    /// Claude only: the session's credential source is `claude_token_command`
    /// (`claude_token::CREDENTIAL_TOKEN_COMMAND`). Set with the token on the
    /// launch that creates such a session, and on every continuation of one
    /// even when the token came from the environment instead.
    pub(super) token_command_session: bool,
    /// Claude only: the prompt cache TTL hrafnar sets for the child, over
    /// the profile env and the inherited environment.
    pub(super) prompt_cache_ttl: Option<PromptCacheTtl>,
    /// Claude and codex only: the context window hrafnar sets for the child.
    pub(super) context_window: Option<ContextWindow>,
    /// Claude only: the instruction files the session reads instead of
    /// claude's own discovery (`claudemd`).
    pub(super) claudemd: Option<super::claudemd::ClaudeMd>,
}

impl RunSettings {
    /// `definition` is the chosen harness's entry of the run's profile; its
    /// table (`[profiles.<name>.<harness>]`) is what the session row records.
    pub fn from_profile(harness: Harness, definition: Option<&config::HarnessEntry>) -> Self {
        let default = config::Profile::default();
        let profile = definition.map(|d| &d.profile).unwrap_or(&default);
        Self {
            selection: ModelSpec::new(
                harness,
                profile.model.as_deref(),
                profile.effort.as_deref(),
                &profile.config,
            ),
            permissions: Permissions::profile(harness, profile.sandbox.as_ref()),
            writable_roots: profile.writable_roots.clone(),
            env: profile.env.clone(),
            config: profile.config.clone(),
            origin: definition.map(|d| ProfileOrigin {
                layer: d.layer.as_str().to_owned(),
                table: d.table.clone(),
            }),
            claude_token: None,
            token_command_session: false,
            prompt_cache_ttl: (harness == Harness::Claude)
                .then(|| profile.prompt_cache_ttl())
                .flatten(),
            context_window: profile
                .context_window
                .filter(|_| ContextWindow::honoured_by(harness)),
            claudemd: profile
                .claudemd
                .clone()
                .filter(|_| harness == Harness::Claude)
                .map(super::claudemd::ClaudeMd::Written),
        }
    }

    /// Restores only recorded launch policy. Profile env values and arbitrary
    /// raw config were never saved and must not be reconstructed from today's
    /// profile. CODEX_HOME is a saved storage location, not profile env replay.
    /// `project` is where the continuation runs (`codex_home_selector`).
    pub fn from_inherited(
        harness: Harness,
        inherited: InheritedSettings,
        project: &std::path::Path,
    ) -> anyhow::Result<Self> {
        let codex_home = inherited
            .codex_home
            .as_deref()
            .map(|saved| codex_home_selector(saved, project))
            .transpose()?;
        Ok(Self {
            selection: ModelSpec::new(
                harness,
                inherited.model.as_deref(),
                inherited.effort.as_deref(),
                &[],
            ),
            permissions: inherited
                .sandbox
                .unwrap_or_else(|| Permissions::restore(harness, None, None, &[])),
            writable_roots: inherited.writable_roots,
            env: codex_home.map(|home| BTreeMap::from([("CODEX_HOME".to_owned(), home)])),
            config: Vec::new(),
            origin: None,
            claude_token: None,
            token_command_session: false,
            prompt_cache_ttl: inherited.prompt_cache_ttl,
            context_window: inherited.context_window,
            claudemd: inherited.claudemd.map(super::claudemd::ClaudeMd::Recorded),
        })
    }

    pub fn origin(&self) -> Option<&ProfileOrigin> {
        self.origin.as_ref()
    }

    /// Launch claude with this token from `claude_token_command` in place of
    /// its own login. The session it runs is a token-command session.
    pub fn with_claude_token(mut self, token: super::claude_token::ClaudeToken) -> Self {
        self.claude_token = Some(token);
        self.token_command_session = true;
        self
    }

    /// Continue a token-command session on whatever token the environment
    /// already supplies, keeping the session's recorded source.
    pub fn in_token_command_session(mut self) -> Self {
        self.token_command_session = true;
        self
    }

    /// The child already has a token without the command's help.
    pub fn has_own_claude_token(&self) -> bool {
        super::claude_token::env_has_token(self.env.as_ref())
    }

    /// The credential source this launch records for its session, on its
    /// marker and rows: `None` for anything but claude.
    pub fn credential_policy(&self, harness: Harness) -> Option<&'static str> {
        (harness == Harness::Claude).then_some(if self.token_command_session {
            super::claude_token::CREDENTIAL_TOKEN_COMMAND
        } else {
            super::claude_token::CREDENTIAL_LOGIN
        })
    }
    pub fn prompt_cache_ttl(&self) -> Option<PromptCacheTtl> {
        self.prompt_cache_ttl
    }

    pub fn context_window(&self) -> Option<ContextWindow> {
        self.context_window
    }

    /// The profile's variables, values included: for the process, never for
    /// a record (`env_keys`).
    pub fn env(&self) -> Option<&BTreeMap<String, String>> {
        self.env.as_ref()
    }

    pub fn env_keys(&self) -> Vec<String> {
        self.env
            .as_ref()
            .map(|env| env.keys().cloned().collect())
            .unwrap_or_default()
    }
}

/// What an invocation is sent, and what the operator asked. One value, so a
/// spec built from another's replaces both or neither: a message's `From` text
/// is its own brief, while a primed run and a recovery state the brief they
/// serve (`derived`). Harnesses see the sent text, as which it derefs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    sent: String,
    brief: String,
}

impl Prompt {
    pub fn derived(sent: impl Into<String>, brief: impl Into<String>) -> Self {
        Self {
            sent: sent.into(),
            brief: brief.into(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.sent
    }

    pub fn brief(&self) -> &str {
        &self.brief
    }
}

impl std::ops::Deref for Prompt {
    type Target = str;
    fn deref(&self) -> &str {
        &self.sent
    }
}

impl From<String> for Prompt {
    fn from(text: String) -> Self {
        Self {
            sent: text.clone(),
            brief: text,
        }
    }
}

impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// What one invocation was asked to do, as every record of it states it.
/// Taken from its spec once (`LaunchSpec::sent`): its launch keeps it from
/// admission, for an attempt a panic cuts short, and its result returns it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sent {
    pub kind: sessions::SessionKind,
    pub prompt: Prompt,
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub harness: Harness,
    pub start: SessionStart,
    pub settings: RunSettings,
    pub prompt: Prompt,
    pub root: PathBuf,
}

impl LaunchSpec {
    pub fn sent(&self) -> Sent {
        Sent {
            kind: match self.start {
                SessionStart::Fresh { .. } => sessions::SessionKind::Run,
                SessionStart::Resume(_) => sessions::SessionKind::Resume,
            },
            prompt: self.prompt.clone(),
        }
    }
}

#[derive(Default)]
pub struct InheritedSettings {
    pub sandbox: Option<Permissions>,
    pub writable_roots: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub codex_home: Option<crate::recorded_path::RecordedPath>,
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    pub context_window: Option<ContextWindow>,
    pub claudemd: Option<Vec<String>>,
}

/// The `CODEX_HOME` a continuation passes so codex reopens the store the
/// session was saved under. Codex reads `CODEX_HOME` as UTF-8 only, so a
/// saved home that is not cannot be selected through it; it is still reached
/// when it is codex's default home, and then `CODEX_HOME` is passed empty,
/// which codex treats as unset, so one in hrafnar's own environment cannot
/// redirect the resume. Otherwise the session cannot be continued, which is
/// said before anything is interrupted. The default is resolved as the child
/// resolves it, from `project`, where codex starts.
pub fn codex_home_selector(
    saved: &std::path::Path,
    project: &std::path::Path,
) -> anyhow::Result<String> {
    select_codex_home(
        saved,
        crate::transcript::codex_home(Some(""), None, project).as_deref(),
    )
}

/// `codex_home_selector` against codex's default home as resolved.
fn select_codex_home(
    saved: &std::path::Path,
    default: Option<&std::path::Path>,
) -> anyhow::Result<String> {
    if let Some(text) = saved.to_str() {
        return Ok(text.to_owned());
    }
    if default == Some(saved) {
        return Ok(String::new());
    }
    anyhow::bail!(
        "the session's codex home {} is not valid UTF-8, so CODEX_HOME cannot select it, and \
         it is not codex's default home",
        saved.display()
    )
}

impl InheritedSettings {
    /// What a `hrafnar message` launches with comes from the session's last
    /// recorded run: permissions, writable roots, model and effort, because they
    /// are properties of the session, not of the invocation driving it. A resume
    /// carries no profile, so without this a `workspace-write` session would
    /// come back read-only.
    ///
    /// The row records effective values (what the run received, not what its
    /// profile asked for). Roots go back as profile roots, not a verbatim list,
    /// so they pass the same filters and are re-derived on this host.
    ///
    /// Model and effort are inherited because codex keeps its session's own
    /// only when a resume states neither: given one, it takes its default for
    /// the other. A turn taken outside hrafnar can also have changed both.
    /// Env values and raw `config` are not recorded, so they are not
    /// inherited. A row for another harness inherits nothing.
    /// [`Permissions::restore`] decides what a row without a selector means
    /// (the native one is stored under the `provider_sandbox` key).
    pub fn from_record(record: Option<&sessions::SessionRecord>, harness: Harness) -> Self {
        let Some(record) = record.filter(|r| r.harness == harness.as_str()) else {
            return Self::default();
        };
        Self {
            sandbox: Some(Permissions::restore(
                harness,
                record.sandbox.as_deref(),
                record.harness_sandbox.as_deref(),
                &record.writable_roots,
            )),
            writable_roots: record.writable_roots.clone(),
            model: record.model.clone(),
            effort: record.effort.clone(),
            codex_home: match harness {
                Harness::Codex => record.codex_home.clone(),
                Harness::Claude | Harness::Grok | Harness::Maki | Harness::Agy => None,
            },
            prompt_cache_ttl: match harness {
                Harness::Claude => record.prompt_cache_ttl,
                Harness::Codex | Harness::Grok | Harness::Maki | Harness::Agy => None,
            },
            context_window: record
                .context_window
                .filter(|_| ContextWindow::honoured_by(harness)),
            // The files as resolved for the session, so a message reads the
            // same ones whatever directory it was sent from.
            claudemd: match harness {
                Harness::Claude => record.claudemd.clone(),
                Harness::Codex | Harness::Grok | Harness::Maki | Harness::Agy => None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> sessions::SessionRecord {
        serde_json::from_value(serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "project": "/project",
            "hostname": "host", "audit_id": "audit", "provider": "codex",
            "archetype": "bare", "session_id": "session", "model": "selected",
            "effort": "high", "sandbox": "workspace-write",
            "writable_roots": ["/cache"], "env_keys": ["SECRET"],
            "codex_home": "/saved/codex", "context_window": 400000, "operator_prompt": "p",
            "assembled_prompt": "p", "hrafnar_version": "0.0.0",
            "profile_origin": {"layer": "global", "table": "[codex.old]"}
        }))
        .expect("historical row")
    }

    #[test]
    fn profile_settings_keep_winning_origin_and_selector_precedence() {
        let definition = config::HarnessEntry {
            harness: Harness::Codex,
            profile: config::Profile {
                model: Some("dedicated".into()),
                effort: Some("low".into()),
                config: vec![
                    "model=\"raw\"".into(),
                    "model_reasoning_effort=\"high\"".into(),
                ],
                env: Some(BTreeMap::from([("SECRET".into(), "secret value".into())])),
                writable_roots: vec!["/requested".into()],
                sandbox: Some(config::SandboxLevel::WorkspaceWrite),
                prompt_cache_ttl: None,
                context_window: None,
                claudemd: None,
            },
            layer: config::Layer::Global,
            table: "[profiles.deep.codex]".into(),
        };
        let settings = RunSettings::from_profile(Harness::Codex, Some(&definition));
        assert_eq!(settings.selection.model(), Some("dedicated"));
        assert_eq!(settings.selection.effort(), Some("high"));
        assert_eq!(settings.env_keys(), ["SECRET"]);
        assert_eq!(settings.writable_roots, ["/requested"]);
        assert_eq!(settings.permissions.selector(), Some("workspace-write"));
        assert_eq!(settings.origin().expect("origin").layer, "global");
        assert_eq!(
            settings.origin().expect("origin").table,
            "[profiles.deep.codex]"
        );
        let encoded = serde_json::to_string(&settings.origin()).expect("origin json");
        assert!(!encoded.contains("secret value"));
    }

    #[test]
    fn inherited_settings_preserve_recorded_policy_without_replaying_a_profile() {
        let record = row();
        let settings = RunSettings::from_inherited(
            Harness::Codex,
            InheritedSettings::from_record(Some(&record), Harness::Codex),
            std::path::Path::new("/p"),
        )
        .expect("settings");
        assert_eq!(settings.selection.model(), Some("selected"));
        assert_eq!(settings.selection.effort(), Some("high"));
        assert_eq!(settings.permissions.selector(), Some("workspace-write"));
        assert_eq!(settings.writable_roots, ["/cache"]);
        assert_eq!(settings.env_keys(), ["CODEX_HOME"]);
        assert_eq!(
            settings.env.as_ref().expect("home")["CODEX_HOME"],
            "/saved/codex"
        );
        assert!(settings.config.is_empty());
        assert!(settings.origin().is_none());
        // A codex message keeps the session's window: this read and the
        // row's field are all that carry it, codex having no profile env.
        assert_eq!(
            settings.context_window().map(ContextWindow::tokens),
            Some(400_000)
        );
        assert_eq!(
            serde_json::to_value(&record).expect("row json")["context_window"],
            400_000,
            "written back under the same key"
        );
        let mismatched = RunSettings::from_inherited(
            Harness::Grok,
            InheritedSettings::from_record(Some(&record), Harness::Grok),
            std::path::Path::new("/p"),
        )
        .expect("settings");
        assert!(mismatched.env.is_none());
        assert!(mismatched.writable_roots.is_empty());
        assert!(mismatched.selection.model().is_none());
        assert!(mismatched.permissions.selector().is_none());
        assert!(mismatched.context_window().is_none());
    }

    #[test]
    fn a_non_utf8_saved_codex_home_resumes_only_as_codexs_default() {
        use std::os::unix::ffi::OsStringExt;
        let odd =
            std::path::PathBuf::from(std::ffi::OsString::from_vec(b"/h/\xff/.codex".to_vec()));
        let other = std::path::Path::new("/h/other/.codex");
        let err = select_codex_home(&odd, Some(other)).expect_err("not selectable");
        assert!(err.to_string().contains("not valid UTF-8"), "{err}");
        assert!(select_codex_home(&odd, None).is_err());
        // Codex's own default is reached with CODEX_HOME empty, so one in
        // the environment cannot redirect the resume.
        assert_eq!(select_codex_home(&odd, Some(&odd)).expect("default"), "");
        assert_eq!(
            select_codex_home(std::path::Path::new("/saved/codex"), Some(other)).expect("utf8"),
            "/saved/codex"
        );
    }

    #[test]
    fn unprofiled_settings_have_defaults_without_inventing_provenance() {
        for &harness in Harness::all() {
            let settings = RunSettings::from_profile(harness, None);
            assert!(settings.origin().is_none());
            assert!(settings.env_keys().is_empty());
            assert!(settings.config.is_empty());
            assert_eq!(settings.permissions, Permissions::profile(harness, None));
        }
    }
}
