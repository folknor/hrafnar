//! Which versions of each harness hrafnar supports, how a harness's
//! `--version` output is read, and the record of one check.
//!
//! The bounds are a compatibility check, not a security boundary: they stop
//! versions known to misreport or break. A harness replaced between its check
//! and its use is accepted as a gap.
//!
//! Everything here is pure; `admission` runs the probe. `VersionCheck` is the
//! one record of a check, whoever reads it: the session row, the launch's
//! attempt, a typed refusal (`launches::Refusal`) and `hrafnar list --json`.
//! It stands on its own (`describe`), so a reader that did not run the check,
//! on this host or another, can show what it found without parsing text.

use super::Harness;

/// `MAJOR.MINOR.PATCH`, the only part of a version the bounds compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Triple(pub u64, pub u64, pub u64);

impl std::fmt::Display for Triple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The supported range of one harness: `minimum` is the first supported
/// version, `refused_from` the first one refused for being too new. Only the
/// numbers count, so a prerelease of `refused_from` is refused as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub minimum: Triple,
    pub refused_from: Option<Triple>,
}

impl Bounds {
    fn judge(self, found: Triple) -> Verdict {
        if found < self.minimum {
            Verdict::BelowMinimum
        } else if self.refused_from.is_some_and(|first| found >= first) {
            Verdict::NotYetSupported
        } else {
            Verdict::Supported
        }
    }
}

impl Harness {
    /// The versions hrafnar supports, each with why. The table in
    /// `docs/versions.md` is tested against this one.
    pub fn version_bounds(self) -> Bounds {
        match self {
            // Before 2.1.352 a `claude -p` result could hold only the last
            // part of the answer, or nothing, with `is_error` false
            // (reproduced on 2.1.350 and 2.1.351). Claude ships breaking
            // changes in minor versions, so the next one is not assumed.
            Harness::Claude => Bounds {
                minimum: Triple(2, 1, 352),
                refused_from: Some(Triple(2, 2, 0)),
            },
            // Below 0.156 a filesystem-restricted command with network could
            // reach codex's app-server control socket, and hrafnar turns the
            // network on at both sandboxed levels. From 0.153 to 0.162 the
            // usage of an incomplete response is in no record. Below 0.174 a
            // symlinked writable root could be mounted over a deny rule, and
            // usage records name no model. From 0.178 the usage of an exec's
            // `turn.completed` events adds up; before, each carried the
            // running total. Codex has no 1.x yet and breaks in minors, so a
            // minor bound would refuse every release.
            Harness::Codex => Bounds {
                minimum: Triple(0, 178, 0),
                refused_from: Some(Triple(1, 0, 0)),
            },
            // The first version with `--no-server`, which every launch passes
            // and an older agy refuses as unknown. Below it a headless
            // `--mode auto`, which `danger-full-access` passes, was settled
            // before sign-in and the admin controls had loaded. Below 1.5.32
            // an `--add-dir` sorting before the launch directory displaced it
            // as the primary workspace, and hrafnar grants its broker
            // directory that way.
            Harness::Agy => Bounds {
                minimum: Triple(1, 6, 0),
                refused_from: Some(Triple(2, 0, 0)),
            },
            // Below 0.7.4 malformed tool-call JSON became `{}`, and a stale
            // multiedit could edit the wrong span and report success.
            Harness::Maki => Bounds {
                minimum: Triple(0, 7, 4),
                refused_from: None,
            },
            // 1.0.40 is the oldest version observed. 2.0.x is a separate
            // release channel that merges in another agent harness, and
            // nothing hrafnar relies on has been checked there: `--trust`,
            // `--permission-mode`, the event names in `updates.jsonl`. A
            // renamed event would let a lost background result pass as a
            // finished run.
            Harness::Grok => Bounds {
                minimum: Triple(1, 0, 40),
                refused_from: Some(Triple(2, 0, 0)),
            },
        }
    }
}

/// A version as a harness printed it: its triple, and the whole text, so a
/// prerelease is kept and shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessVersion {
    triple: Triple,
    text: String,
}

/// The longest version token accepted: past it, it is not one.
const TOKEN_MAX: usize = 64;

impl HarnessVersion {
    /// A semantic version: `1.2.3`, then optionally `-prerelease` and
    /// `+build`, each validated as semver does.
    fn parse(token: &str) -> Option<Self> {
        if token.len() > TOKEN_MAX {
            return None;
        }
        let (rest, build) = match token.split_once('+') {
            Some((rest, build)) => (rest, Some(build)),
            None => (token, None),
        };
        let (core, prerelease) = match rest.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (rest, None),
        };
        let mut numbers = core
            .split('.')
            .map(|part| number(part).then(|| part.parse::<u64>().ok()).flatten());
        let triple = Triple(numbers.next()??, numbers.next()??, numbers.next()??);
        let whole = numbers.next().is_none()
            && build.is_none_or(|b| b.split('.').all(identifier))
            && prerelease.is_none_or(|p| {
                p.split('.')
                    .all(|id| identifier(id) && (!digits(id) || number(id)))
            });
        whole.then(|| Self {
            triple,
            text: token.to_owned(),
        })
    }

    /// The version in `output`, the whole stdout of `harness --version`. The
    /// format is the harness's own, anchored at both ends: the first triple
    /// found anywhere could be another program's, a wrapper's or a runtime's.
    pub fn read(harness: Harness, output: &str) -> Option<Self> {
        let line = output.trim_end_matches(['\n', '\r']);
        if line.contains(['\n', '\r']) {
            return None;
        }
        let token = match harness {
            // `2.1.352 (Claude Code)`
            Harness::Claude => line.strip_suffix(" (Claude Code)")?,
            // `codex-cli 0.179.0`, `codex-cli 0.180.0-alpha.7`
            Harness::Codex => line.strip_prefix("codex-cli ")?,
            // `maki 0.7.4`
            Harness::Maki => line.strip_prefix("maki ")?,
            // `grok 1.0.40 (eb1a2256660d)`, and newer ones ` [stable]` after
            Harness::Grok => grok_token(line)?,
            // `1.6.0`
            Harness::Agy => line,
        };
        Self::parse(token)
    }
}

fn digits(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
}

/// Digits without a leading zero, as semver writes a number.
fn number(part: &str) -> bool {
    digits(part) && (part == "0" || !part.starts_with('0'))
}

/// One dot-separated part of a prerelease or of build metadata.
fn identifier(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl std::fmt::Display for HarnessVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

fn grok_token(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("grok ")?;
    let rest = match rest.strip_suffix(']') {
        Some(inner) => {
            let (before, channel) = inner.rsplit_once(" [")?;
            let named = !channel.is_empty()
                && channel
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-');
            if !named {
                return None;
            }
            before
        }
        None => rest,
    };
    let (token, commit) = rest.strip_suffix(')')?.split_once(" (")?;
    (!commit.is_empty() && commit.bytes().all(|b| b.is_ascii_hexdigit())).then_some(token)
}

/// What a check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Supported,
    BelowMinimum,
    NotYetSupported,
    /// The version could not be established; `VersionCheck::cause` says why.
    Unavailable,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

/// Why a version could not be established.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    CouldNotStart,
    Timeout,
    /// It exited with another status than 0 (`VersionCheck::exit_code`), or
    /// on a signal, with no code.
    NonzeroExit,
    /// It printed something else than its version, or nothing.
    MalformedOutput,
    OutputTooLong,
    /// What it started could not be confirmed over.
    TeardownUnknown,
    /// Read only: a value written by a newer hrafnar. Never written.
    #[serde(other)]
    Unknown,
}

/// One check of one harness's version. Strings and numbers only, so a reader
/// with other harnesses, bounds or verdicts still reads it whole. It never
/// holds the command, its environment or anything it printed but a version it
/// could read: a failed probe can print a secret, and records are kept.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VersionCheck {
    pub harness: String,
    /// As the harness printed it, prerelease included; null when it could
    /// not be established.
    #[serde(default)]
    pub version: Option<String>,
    /// When the check ran, in UNIX seconds.
    pub checked_epoch: u64,
    /// The first supported version.
    pub minimum: String,
    /// The first version refused as too new; null when there is none.
    #[serde(default)]
    pub refused_from: Option<String>,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// How much of a failed check's output is shown, before escaping.
const EXCERPT_CHARS: usize = 160;

/// The start of `text` on one line, safe to print: nothing in it can move a
/// cursor or break the line.
pub(super) fn excerpt_of(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| {
        let mut out: String = text
            .chars()
            .take(EXCERPT_CHARS)
            .flat_map(char::escape_debug)
            .collect();
        if text.chars().count() > EXCERPT_CHARS {
            out.push_str("...");
        }
        out
    })
}

impl VersionCheck {
    fn blank(harness: Harness, checked_epoch: u64, verdict: Verdict) -> Self {
        let bounds = harness.version_bounds();
        Self {
            harness: harness.as_str().to_owned(),
            version: None,
            checked_epoch,
            minimum: bounds.minimum.to_string(),
            refused_from: bounds.refused_from.map(|v| v.to_string()),
            verdict,
            cause: None,
            exit_code: None,
        }
    }

    /// `found` judged against the harness's bounds.
    pub(crate) fn of(harness: Harness, found: &HarnessVersion, checked_epoch: u64) -> Self {
        Self {
            version: Some(found.to_string()),
            ..Self::blank(
                harness,
                checked_epoch,
                harness.version_bounds().judge(found.triple),
            )
        }
    }

    pub(super) fn unavailable(
        harness: Harness,
        cause: Cause,
        exit_code: Option<i32>,
        checked_epoch: u64,
    ) -> Self {
        Self {
            cause: Some(cause),
            exit_code,
            ..Self::blank(harness, checked_epoch, Verdict::Unavailable)
        }
    }

    pub fn supported(&self) -> bool {
        self.verdict == Verdict::Supported
    }

    /// `2.1.352 or later, before 2.2.0`.
    pub fn range(&self) -> String {
        match &self.refused_from {
            Some(first) => format!("{} or later, before {first}", self.minimum),
            None => format!("{} or later", self.minimum),
        }
    }

    /// Why no version was established, in words.
    fn failure(&self) -> String {
        match (self.cause, self.exit_code) {
            (Some(Cause::CouldNotStart), _) => "it could not be started".to_owned(),
            (Some(Cause::Timeout), _) => "it did not finish in time".to_owned(),
            (Some(Cause::NonzeroExit), Some(code)) => format!("it exited with status {code}"),
            (Some(Cause::NonzeroExit), None) => "it did not exit normally".to_owned(),
            (Some(Cause::MalformedOutput), _) => {
                "it did not print a version in the form hrafnar knows".to_owned()
            }
            (Some(Cause::OutputTooLong), _) => "it printed far more than a version".to_owned(),
            (Some(Cause::TeardownUnknown), _) => {
                "what it started could not be confirmed over, and may still be running".to_owned()
            }
            (Some(Cause::Unknown) | None, _) => {
                "for a reason this hrafnar does not know".to_owned()
            }
        }
    }

    /// The mark `hrafnar list` puts beside a harness a run would refuse;
    /// `None` when it is supported.
    pub fn mark(&self) -> Option<String> {
        match self.verdict {
            Verdict::Supported => None,
            Verdict::BelowMinimum | Verdict::NotYetSupported | Verdict::Unknown => {
                Some(format!("NOT SUPPORTED: needs {}", self.range()))
            }
            Verdict::Unavailable => Some(format!("VERSION UNKNOWN: {}", self.failure())),
        }
    }

    /// The check as a message: the harness, what was found, the bound and
    /// what to do. Built from the record alone.
    pub fn describe(&self) -> String {
        let harness = &self.harness;
        let range = self.range();
        let found = self.version.as_deref().unwrap_or("of unknown version");
        match self.verdict {
            Verdict::Supported => format!("{harness} {found} is supported ({range})"),
            Verdict::BelowMinimum => format!(
                "{harness} {found} is too old: hrafnar supports {range}\n  \
                 Update {harness} on the host it runs on."
            ),
            Verdict::NotYetSupported => format!(
                "{harness} {found} is newer than this hrafnar supports: {range}\n  \
                 Pin or downgrade {harness}, or wait for a hrafnar that supports it."
            ),
            Verdict::Unavailable => format!(
                "the version of {harness} could not be established: {}\n  \
                 hrafnar supports {range}. Run `{harness} --version` yourself, in the same \
                 project, to see what is wrong.",
                self.failure()
            ),
            Verdict::Unknown => format!(
                "{harness} {found} was refused for a reason this hrafnar does not know \
                 (supported: {range})"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(harness: Harness, output: &str) -> Option<String> {
        HarnessVersion::read(harness, output).map(|v| v.to_string())
    }

    fn judged(harness: Harness, output: &str) -> Verdict {
        let found = HarnessVersion::read(harness, output).expect("a version");
        VersionCheck::of(harness, &found, 0).verdict
    }

    #[test]
    fn every_real_format_is_read() {
        for (harness, output, version) in [
            (Harness::Claude, "2.1.352 (Claude Code)\n", "2.1.352"),
            (Harness::Codex, "codex-cli 0.179.0\n", "0.179.0"),
            (
                Harness::Codex,
                "codex-cli 0.180.0-alpha.7\n",
                "0.180.0-alpha.7",
            ),
            (Harness::Codex, "codex-cli 0.0.0\n", "0.0.0"),
            (Harness::Agy, "1.6.0\n", "1.6.0"),
            (Harness::Maki, "maki 0.7.4\n", "0.7.4"),
            (Harness::Grok, "grok 1.0.40 (eb1a2256660d)\n", "1.0.40"),
            (
                Harness::Grok,
                "grok 1.0.41 (eb1a2256660d) [stable]\n",
                "1.0.41",
            ),
            (Harness::Agy, "1.6.0", "1.6.0"),
            (
                Harness::Codex,
                "codex-cli 0.179.0-rc-1.0.x7+build.007-a\n",
                "0.179.0-rc-1.0.x7+build.007-a",
            ),
            (Harness::Agy, "1.6.0+20261218\n", "1.6.0+20261218"),
        ] {
            assert_eq!(read(harness, output).as_deref(), Some(version), "{output}");
        }
    }

    /// Each of these holds a triple somewhere, and none is the harness's own
    /// answer.
    #[test]
    fn a_near_miss_is_not_a_version() {
        for (harness, output) in [
            // Another program's version, beside or instead of the harness's.
            (Harness::Claude, "v22.11.0\n"),
            (Harness::Claude, "2.1.352\n"),
            (Harness::Claude, "node 22.11.0\n2.1.352 (Claude Code)\n"),
            (Harness::Claude, "2.1.352 (Claude Code)\nnode 22.11.0\n"),
            (Harness::Claude, "wrapper 1.0.0: 2.1.352 (Claude Code)\n"),
            (Harness::Codex, "codex-wrapper 9.9.9 codex-cli 0.179.0\n"),
            (Harness::Codex, "codex-cli 0.179.0 (node 22.11.0)\n"),
            (Harness::Codex, "0.179.0\n"),
            (Harness::Maki, "grok 1.0.40 (eb1a2256660d)\n"),
            (Harness::Maki, "maki 0.7.4 with rustc 1.100.0\n"),
            (Harness::Grok, "grok 1.0.40\n"),
            (Harness::Grok, "grok 1.0.40 (not a commit)\n"),
            (Harness::Grok, "grok 1.0.40 (eb1a2256660d) []\n"),
            (Harness::Agy, "agy 1.6.0\n"),
            (Harness::Agy, " 1.6.0\n"),
            // Not a triple.
            (Harness::Agy, "1.6\n"),
            (Harness::Agy, "1.6.0.1\n"),
            (Harness::Agy, "1.+6.0\n"),
            (Harness::Agy, "1..0\n"),
            (Harness::Agy, "1.6.0-\n"),
            (Harness::Agy, "1.6.0-a b\n"),
            (Harness::Agy, "01.6.0\n"),
            // A triple, with what semver allows neither before nor after `+`.
            (Harness::Codex, "codex-cli 0.179.0-..\n"),
            (Harness::Codex, "codex-cli 0.179.0++\n"),
            (Harness::Codex, "codex-cli 0.179.0-a..b\n"),
            (Harness::Codex, "codex-cli 0.179.0-alpha.\n"),
            (Harness::Codex, "codex-cli 0.179.0-alpha.07\n"),
            (Harness::Codex, "codex-cli 0.179.0+\n"),
            (Harness::Codex, "codex-cli 0.179.0+a+b\n"),
            (Harness::Codex, "codex-cli 0.179.0-+b\n"),
            (Harness::Agy, "99999999999999999999.0.0\n"),
            (Harness::Agy, "fixture-version\n"),
            (Harness::Agy, ""),
        ] {
            assert_eq!(read(harness, output), None, "{harness}: {output:?}");
        }
    }

    #[test]
    fn the_bounds_include_the_minimum_and_exclude_the_cutoff() {
        for (harness, output, verdict) in [
            (
                Harness::Claude,
                "2.1.351 (Claude Code)",
                Verdict::BelowMinimum,
            ),
            (Harness::Claude, "2.1.352 (Claude Code)", Verdict::Supported),
            (Harness::Claude, "2.1.999 (Claude Code)", Verdict::Supported),
            (
                Harness::Claude,
                "2.2.0 (Claude Code)",
                Verdict::NotYetSupported,
            ),
            (Harness::Codex, "codex-cli 0.0.0", Verdict::BelowMinimum),
            (Harness::Codex, "codex-cli 0.177.9", Verdict::BelowMinimum),
            (Harness::Codex, "codex-cli 0.178.0", Verdict::Supported),
            (
                Harness::Codex,
                "codex-cli 0.180.0-alpha.7",
                Verdict::Supported,
            ),
            (Harness::Codex, "codex-cli 1.0.0", Verdict::NotYetSupported),
            (Harness::Agy, "1.5.32", Verdict::BelowMinimum),
            (Harness::Agy, "1.6.0", Verdict::Supported),
            (Harness::Agy, "2.0.0", Verdict::NotYetSupported),
            (Harness::Maki, "maki 0.7.3", Verdict::BelowMinimum),
            (Harness::Maki, "maki 0.7.4", Verdict::Supported),
            (Harness::Maki, "maki 99.0.0", Verdict::Supported),
            (Harness::Grok, "grok 1.0.39 (ab)", Verdict::BelowMinimum),
            (Harness::Grok, "grok 1.0.40 (ab)", Verdict::Supported),
            (Harness::Grok, "grok 1.99.0 (ab)", Verdict::Supported),
            (
                Harness::Grok,
                "grok 2.0.0 (ab) [stable]",
                Verdict::NotYetSupported,
            ),
        ] {
            assert_eq!(judged(harness, output), verdict, "{harness}: {output}");
        }
    }

    /// A prerelease counts as its numbers, at both ends.
    #[test]
    fn a_prerelease_is_judged_by_its_numbers() {
        assert_eq!(
            judged(Harness::Claude, "2.2.0-beta.1 (Claude Code)"),
            Verdict::NotYetSupported
        );
        assert_eq!(
            judged(Harness::Codex, "codex-cli 1.0.0-alpha.1"),
            Verdict::NotYetSupported
        );
        assert_eq!(
            judged(Harness::Grok, "grok 2.0.0-beta.3 (ab)"),
            Verdict::NotYetSupported
        );
        assert_eq!(
            judged(Harness::Codex, "codex-cli 0.178.0-alpha.1"),
            Verdict::Supported
        );
    }

    #[test]
    fn a_record_holds_its_bounds_and_explains_itself() {
        let old = HarnessVersion::read(Harness::Claude, "2.1.340 (Claude Code)").expect("version");
        let check = VersionCheck::of(Harness::Claude, &old, 7);
        assert_eq!(
            serde_json::to_value(&check).expect("json"),
            serde_json::json!({
                "harness": "claude",
                "version": "2.1.340",
                "checked_epoch": 7,
                "minimum": "2.1.352",
                "refused_from": "2.2.0",
                "verdict": "below_minimum",
            })
        );
        let text = check.describe();
        for part in ["claude 2.1.340", "2.1.352 or later", "Update claude"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let new = HarnessVersion::read(Harness::Claude, "2.2.0 (Claude Code)").expect("version");
        let text = VersionCheck::of(Harness::Claude, &new, 7).describe();
        assert!(
            text.contains("before 2.2.0") && text.contains("Pin"),
            "{text}"
        );
        let check = VersionCheck::unavailable(Harness::Maki, Cause::NonzeroExit, Some(3), 7);
        let json = serde_json::to_value(&check).expect("json");
        assert_eq!(json["version"], serde_json::Value::Null);
        assert_eq!(json["refused_from"], serde_json::Value::Null);
        assert_eq!(json["cause"], "nonzero_exit");
        let text = check.describe();
        assert!(
            text.contains("status 3") && text.contains("maki --version"),
            "{text}"
        );
    }

    /// A value from a newer hrafnar reads as `unknown`, never as an error.
    #[test]
    fn a_record_from_a_newer_hrafnar_still_reads() {
        let check: VersionCheck = serde_json::from_value(serde_json::json!({
            "harness": "some-future-harness",
            "version": "3.0.0",
            "checked_epoch": 7,
            "minimum": "3.1.0",
            "refused_from": null,
            "verdict": "some_future_verdict",
            "cause": "some_future_cause",
            "some_future_field": 1,
        }))
        .expect("reads");
        assert_eq!(check.verdict, Verdict::Unknown);
        assert_eq!(check.cause, Some(Cause::Unknown));
        assert!(!check.supported());
        assert!(check.describe().contains("some-future-harness 3.0.0"));
    }

    #[test]
    fn an_excerpt_is_bounded_and_escaped() {
        let escaped = excerpt_of("no\x1b[2J such\nlibrary").expect("some");
        assert!(!escaped.contains(['\x1b', '\n']), "{escaped:?}");
        let long = excerpt_of(&"x".repeat(EXCERPT_CHARS + 1)).expect("some");
        assert_eq!(long.len(), EXCERPT_CHARS + 3);
        assert_eq!(excerpt_of(" \n"), None);
    }
}
