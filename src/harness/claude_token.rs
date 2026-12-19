//! A Claude OAuth token fetched by the operator's global
//! `claude_token_command` (this host's `[_hosts.<host>]`, else `[_defaults]`),
//! for a claude run whose own login failed.
//!
//! Why it exists: an operator who authenticates claude by exporting
//! `CLAUDE_CODE_OAUTH_TOKEN` from a login shell has a claude that works from
//! any terminal, but Claude Code does not pass that variable to the shells it
//! runs. A `hrafnar` launched from inside a Claude Code session therefore
//! starts a claude with no token, which falls back to its saved login and, if
//! that is stale, fails after about 30s with "OAuth session expired and could
//! not be refreshed".
//!
//! The command is run lazily (only after a fresh run failed to authenticate,
//! or before continuing a session that was created with it), so a synced
//! global config is harmless on hosts that log claude in some other way. The
//! key is read from the global layer only, because a project file naming a
//! command would run code from any checkout.
//!
//! The command runs contained, as a preflight of its launch (`preflight`): a
//! daemon it starts is ended with it, and a launch does not settle while
//! anything it started may still run.
//!
//! The token goes only into the environment of that claude process, after
//! the profile's `env`, and is not kept past the `hrafnar` process. The
//! helper's own stderr reaches the terminal unfiltered, so the helper can
//! explain a failure to the operator.
//!
//! A claude, or a wrapper around it, can echo its environment, and that risk
//! does not depend on where its token came from. So `Redactor` removes
//! whichever credential the child was given (`credentials::TRACKED`: the
//! token or an API key), from the command, the profile or `hrafnar`'s own
//! environment, from what the adapter takes out of the run.
//! It works on decoded values, never on the raw stream: replacing text in
//! JSON can break an escape and lose a valid result.

use super::preflight::{Preflight, Ran, Void};

/// The environment variable claude reads an OAuth token from.
pub const TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// A session's credential source when it was created with a token from the
/// command: recorded on every row and marker of that session. Only the fact,
/// never the token. It is the session's, not an attempt's: fixed when the
/// session is created and carried by every continuation, whatever token that
/// continuation happened to run on, so no later observation can disagree.
pub const CREDENTIAL_TOKEN_COMMAND: &str = "token_command";

/// A claude marker's explicit "the session's own login": distinguishes a
/// marker that declares the default from one written before markers carried
/// the policy. Rows leave the field absent for it, as they always have.
pub const CREDENTIAL_LOGIN: &str = "login";

/// Shorter than any Claude OAuth token.
const MIN_TOKEN_LEN: usize = 32;

/// A token. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaudeToken(String);

impl ClaudeToken {
    pub(super) fn value(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ClaudeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaudeToken(<redacted>)")
    }
}

/// The configured command and, once run, its result, shared by every claude
/// run in one `hrafnar` process so it runs at most once per process.
#[derive(Debug)]
pub struct TokenSource {
    command: String,
    fetched: tokio::sync::OnceCell<Result<ClaudeToken, NoToken>>,
}

/// Why the command gave no token. The stop is kept typed, apart from the
/// command's own failures: a caller whose recovery the stop ended reports
/// the stop's status (a deadline's 7), while one that failed on its own
/// first keeps the status of what it was recovering from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoToken {
    /// `hrafnar` was told to stop, and that is why there is no token: the
    /// stop ended or prevented the command, or came after a token it had
    /// given, which is then not used.
    Stopped(crate::supervisor::StopCause),
    /// The command failed on its own, as worded.
    Failed(String),
}

impl std::fmt::Display for NoToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped(cause) => cause.fmt(f),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl TokenSource {
    pub fn new(command: String) -> Self {
        Self {
            command,
            fetched: tokio::sync::OnceCell::new(),
        }
    }

    /// Run the command once, as a preflight of `launch` (`preflight`), and
    /// return its token, or why there is none. Later calls return the first
    /// result.
    pub async fn fetch(
        &self,
        lifecycle: &crate::supervisor::Lifecycle,
        teardown: &crate::contained::Settings,
        launch: Option<&crate::launches::Launch>,
    ) -> Result<ClaudeToken, NoToken> {
        self.fetched
            .get_or_init(|| run_helper(&self.command, lifecycle, teardown, launch))
            .await
            .clone()
    }
}

/// The most the command may print: far more than a token.
const OUTPUT_MAX: usize = 64 << 10;

/// `sh -c <command>` from `$HOME` (never the project, whose files the command
/// is not meant to see), stdin closed, stderr passed through so a helper can
/// explain itself to the operator, stdout read as the token.
async fn run_helper(
    command: &str,
    lifecycle: &crate::supervisor::Lifecycle,
    teardown: &crate::contained::Settings,
    launch: Option<&crate::launches::Launch>,
) -> Result<ClaudeToken, NoToken> {
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
    let process = crate::keeper::Launch::new(
        std::ffi::OsStr::new("/bin/sh"),
        ["-c".into(), command.into()],
        std::path::Path::new(&home),
        crate::keeper::Environment::Inherit(Vec::new()),
    )
    .map_err(|e| NoToken::Failed(format!("could not run claude_token_command: {e}")))?;
    let preflight = Preflight {
        what: crate::launches::Preflight::ClaudeTokenCommand,
        process,
        label: "claude_token_command",
        deadline: teardown.token_timeout,
        output_max: OUTPUT_MAX,
        stderr_inherited: true,
        lifecycle,
        teardown,
    };
    let stopped = || NoToken::Stopped(lifecycle.stop_cause());
    match super::preflight::run(preflight, launch).await {
        Ok(ran) => judge(ran, teardown).map_err(NoToken::Failed),
        // It ended on its own before the stop was seen: a failure of its own
        // stays its own, and a token it gave is not used after a stop.
        Err(Void::Stopped(Some(ran))) => match judge(ran, teardown) {
            Ok(_) => Err(stopped()),
            Err(why) => Err(NoToken::Failed(why)),
        },
        Err(Void::Stopped(None)) => Err(stopped()),
        Err(Void::Unrecorded(why)) => Err(NoToken::Failed(format!(
            "claude_token_command was not run: could not record it in its launch: {why}"
        ))),
        Err(Void::TeardownUnknown) => Err(NoToken::Failed(
            "what claude_token_command started could not be confirmed over, and may still be \
             running"
                .into(),
        )),
    }
}

/// The token a command that ran gave, or why it gave none.
fn judge(ran: Ran, teardown: &crate::contained::Settings) -> Result<ClaudeToken, String> {
    let (status, stdout) = match ran {
        Ran::NotStarted => return Err("could not run claude_token_command".into()),
        Ran::Timeout => {
            return Err(format!(
                "claude_token_command did not finish in {}s",
                teardown.token_timeout.as_secs()
            ));
        }
        Ran::Exited { status, stdout, .. } => (status, stdout),
    };
    if !status.success() {
        let how = match (status.code(), status.signal_name()) {
            (Some(code), _) => format!("exited with status {code}"),
            (None, Some(signal)) => format!("exited on {signal}"),
            (None, None) => "did not report how it exited".to_owned(),
        };
        return Err(format!("claude_token_command {how}"));
    }
    if stdout.over {
        return Err("claude_token_command printed far more than a token".into());
    }
    if !stdout.whole {
        return Err("claude_token_command output could not be read to its end".into());
    }
    parse_token(&stdout.kept)
}

/// The command's stdout, trimmed. One line of printable text, or an error
/// that names the problem without echoing what was printed.
fn parse_token(out: &[u8]) -> Result<ClaudeToken, String> {
    let text = std::str::from_utf8(out)
        .map_err(|_| "claude_token_command printed something that is not text".to_string())?
        .trim();
    if text.is_empty() {
        return Err("claude_token_command printed nothing".into());
    }
    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("claude_token_command printed more than one token".into());
    }
    // Claude OAuth tokens are ASCII. Requiring it also keeps redaction exact:
    // a command line cut mid-character would otherwise hide a token prefix
    // behind a replacement character.
    if !text.is_ascii() {
        return Err("claude_token_command printed non-ASCII text, which is not a token".into());
    }
    // Real tokens are long. A short value is almost certainly not one, and
    // scrubbing claude's output of it would corrupt ordinary words and fields.
    let chars = text.chars().count();
    if chars < MIN_TOKEN_LEN {
        return Err(format!(
            "claude_token_command printed {chars} characters, too short to be a token"
        ));
    }
    Ok(ClaudeToken(text.to_string()))
}

/// Whether the claude child would already have a token: inherited from this
/// process, or set by the profile. Retrying with the command then cannot help:
/// it is that token that was refused.
///
/// Only `CLAUDE_CODE_OAUTH_TOKEN`: this decides whether a token-command
/// session's continuation already has its token, not whether to retry. The
/// token fallback asks `ChildCredentials::usable_vars` instead, which counts
/// an API key too.
pub fn env_has_token(profile_env: Option<&std::collections::BTreeMap<String, String>>) -> bool {
    super::credentials::ChildCredentials::of(profile_env, None).has_usable(TOKEN_VAR)
}

/// The mark put in place of a value, by the variable it came from.
fn mark(var: &str) -> &'static str {
    if var == TOKEN_VAR {
        "<redacted claude token>"
    } else {
        "<redacted anthropic api key>"
    }
}

/// Removes the credentials one child was given (`credentials::TRACKED`)
/// from text about its run; does nothing for a value shorter than
/// `incident::SECRET_MIN`. Longest value first, so one value that contains
/// another is not left half replaced.
#[derive(Clone, Default)]
pub(super) struct Redactor(Vec<(String, &'static str)>);

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Redactor({} values)", self.0.len())
    }
}

impl Redactor {
    /// For a child launched with `env` over this process's environment, as
    /// the child sees it: a value in `env`, an empty one too, shadows the
    /// inherited one.
    pub(super) fn for_child(env: Option<&std::collections::BTreeMap<String, String>>) -> Self {
        Self::of(&super::credentials::ChildCredentials::of(env, None))
    }

    /// Padding is left out of the search and of the length, so a copy without
    /// it is found too.
    pub(super) fn of(credentials: &super::credentials::ChildCredentials) -> Self {
        let mut secrets: Vec<(String, &'static str)> = credentials
            .iter()
            .map(|c| (c.value.trim(), c.var))
            .filter(|(value, _)| value.len() >= crate::incident::SECRET_MIN)
            .map(|(value, var)| (value.to_owned(), mark(var)))
            .collect();
        secrets.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        secrets.dedup_by(|a, b| a.0 == b.0);
        Self(secrets)
    }

    /// A whole text.
    pub(super) fn redact(&self, text: String) -> String {
        self.0.iter().fold(text, |text, (secret, mark)| {
            text.replace(secret.as_str(), mark)
        })
    }

    /// A text that may have been cut part-way through a value.
    pub(super) fn redact_cut(&self, text: &str) -> String {
        self.0.iter().fold(text.to_owned(), |text, (secret, mark)| {
            crate::incident::redact_cut(&text, secret, mark)
        })
    }

    /// Every string and object key in a decoded JSON value.
    pub(super) fn redact_json(&self, value: &mut serde_json::Value) {
        use serde_json::Value;
        if self.0.is_empty() {
            return;
        }
        match value {
            Value::String(text) => *text = self.redact(std::mem::take(text)),
            Value::Array(items) => items.iter_mut().for_each(|v| self.redact_json(v)),
            Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut v)| {
                        self.redact_json(&mut v);
                        (self.redact(key), v)
                    })
                    .collect();
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// An error whose chain shows the token, as redacted text; any other is
    /// returned as it is, type and causes kept.
    pub(super) fn redact_error(&self, error: anyhow::Error) -> anyhow::Error {
        let shown = format!("{error:#}");
        if self
            .0
            .iter()
            .any(|(secret, _)| shown.contains(secret.as_str()))
        {
            let mut parts = error
                .chain()
                .map(|cause| self.redact(cause.to_string()))
                .collect::<Vec<_>>();
            let mut redacted =
                anyhow::Error::msg(parts.pop().expect("an error has a display message"));
            while let Some(context) = parts.pop() {
                redacted = redacted.context(context);
            }
            redacted
        } else {
            error
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_redactor_takes_the_childs_token_whatever_its_source() {
        let token = "sk-ant-oat01-0123456789abcdefghijklmnop";
        let env = |v: &str| std::collections::BTreeMap::from([(TOKEN_VAR.into(), v.into())]);
        let redactor = Redactor::for_child(Some(&env(&format!(" {token} "))));
        assert_eq!(
            redactor.redact(format!("a {token} b")),
            "a <redacted claude token> b"
        );
        // An answer may end in the prefix every token shares; a cut text
        // ending in a piece of it is taken for the token.
        assert_eq!(redactor.redact("sk-ant-oat01-".into()), "sk-ant-oat01-");
        assert_eq!(
            redactor.redact_cut("x sk-ant-oat01-01"),
            "x <redacted claude token>"
        );
        let mut value = serde_json::json!({"a":[token, 1], "b":{(token):token}});
        redactor.redact_json(&mut value);
        assert!(!value.to_string().contains(token), "{value}");
        // A cause deeper in the chain counts; an unrelated error keeps its type.
        let shown = redactor.redact_error(anyhow::anyhow!("{token}").context("outer"));
        assert!(!format!("{shown:#}").contains(token), "{shown:#}");
        let typed = redactor.redact_error(std::io::Error::other("x").into());
        assert!(typed.downcast_ref::<std::io::Error>().is_some());
        // Too short to search for, and an empty value shadows the inherited one.
        for value in ["short", "", "   "] {
            let none = Redactor::for_child(Some(&env(value)));
            assert!(
                !none
                    .0
                    .iter()
                    .any(|(_, mark)| *mark == "<redacted claude token>"),
                "{value:?}"
            );
        }
    }

    #[test]
    fn an_api_key_is_redacted_beside_the_token_longest_first() {
        let token = "sk-ant-oat01-0123456789abcdefghijklmnop";
        // A key that contains the token is still replaced whole.
        let key = format!("{token}-and-more-of-a-key");
        let env = std::collections::BTreeMap::from([
            (TOKEN_VAR.to_owned(), token.to_owned()),
            (
                super::super::credentials::API_KEY_VAR.to_owned(),
                key.clone(),
            ),
        ]);
        let redactor = Redactor::for_child(Some(&env));
        assert_eq!(
            redactor.redact(format!("{key} {token}")),
            "<redacted anthropic api key> <redacted claude token>"
        );
        let cut = &key[..key.len() - 3];
        assert_eq!(
            redactor.redact_cut(&format!("x {cut}")),
            "x <redacted anthropic api key>"
        );
        let shown = redactor.redact_error(anyhow::anyhow!("{key}"));
        assert!(!format!("{shown:#}").contains(token), "{shown:#}");
    }

    #[test]
    fn a_token_is_trimmed_and_never_debug_printed() {
        let token = parse_token(b"  sk-ant-oat01-0123456789abcdefghijklmnop\n").expect("token");
        assert_eq!(token.value(), "sk-ant-oat01-0123456789abcdefghijklmnop");
        assert_eq!(format!("{token:?}"), "ClaudeToken(<redacted>)");
    }

    #[test]
    fn empty_multi_line_and_binary_output_are_refused_without_echo() {
        for out in [
            &b""[..],
            b"  \n",
            b"sekrit\nb",
            b"sekrit b",
            b"\xff\xfe",
            b"sekrit",
        ] {
            let err = parse_token(out).expect_err("refused");
            assert!(!err.contains("sekrit"), "{err}");
        }
    }

    #[test]
    fn a_profile_token_counts_and_a_blank_one_does_not() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(TOKEN_VAR.to_string(), "x".to_string());
        assert!(env_has_token(Some(&env)));
        env.insert(TOKEN_VAR.to_string(), " ".to_string());
        assert!(!env_has_token(Some(&env)));
    }
}
