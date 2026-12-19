//! `hrafnar man [TOPIC]`: the bundled topics behind `--help`.
//!
//! `--help` and `hrafnar list` are meant to be enough to drive `hrafnar`; a
//! topic is for when an agent needs the rule behind what it saw. Each is one
//! `docs/*.md` file compiled in with `include_str!` and printed raw: markdown
//! is what an agent reads best, and `hrafnar` prints plain text everywhere.
//!
//! A topic is printed whole. There is no section addressing; each topic is
//! capped in size instead (`tests::MAX_TOPIC_BYTES`), so one that grows is split into
//! another topic, and every topic has to be safe to act on alone: a rule and
//! its exception live in the same file.
//!
//! The docs describe observable behaviour. They never link into `reference/`
//! or by repository path (an installed binary has no checkout to follow the
//! link into) and refer to each other only as complete `hrafnar man <topic>`
//! commands, which the tests below resolve.

struct Topic {
    name: &'static str,
    summary: &'static str,
    /// Relative to the repository root. Read only by the catalog test, which
    /// checks it against both `docs/` and what `include_str!` compiled in.
    #[cfg_attr(not(test), allow(dead_code))]
    path: &'static str,
    content: &'static str,
}

/// Every topic, in listing order. `include_str!` paths are relative to `src/`.
const TOPICS: &[Topic] = &[
    Topic {
        name: "run",
        summary: "a fresh run: archetype, profile, dry runs, auto-resume, exit status",
        path: "docs/run.md",
        content: include_str!("../docs/run.md"),
    },
    Topic {
        name: "nested",
        summary: "hrafnar run inside a session: relaying, environment, teardown with the turn, nesting limits",
        path: "docs/nested.md",
        content: include_str!("../docs/nested.md"),
    },
    Topic {
        name: "limits",
        summary: "how long one command, a nested hrafnar call included, may run, per harness",
        path: "docs/limits.md",
        content: include_str!("../docs/limits.md"),
    },
    Topic {
        name: "deadline",
        summary: "--deadline-secs: a run or message that stops by itself, and exit 7",
        path: "docs/deadline.md",
        content: include_str!("../docs/deadline.md"),
    },
    Topic {
        name: "config",
        summary: "the config files, how they layer, every section, reserved words",
        path: "docs/config.md",
        content: include_str!("../docs/config.md"),
    },
    Topic {
        name: "claude-token",
        summary: "claude_token_command, which sessions get CLAUDE_CODE_OAUTH_TOKEN, who sees it",
        path: "docs/claude-token.md",
        content: include_str!("../docs/claude-token.md"),
    },
    Topic {
        name: "profiles",
        summary: "[profiles.<name>], -p and --harness: entries per harness, every field",
        path: "docs/profiles.md",
        content: include_str!("../docs/profiles.md"),
    },
    Topic {
        name: "profile-errors",
        summary: "every error a profile produces at load or launch, why, and the fix",
        path: "docs/profile-errors.md",
        content: include_str!("../docs/profile-errors.md"),
    },
    Topic {
        name: "versions",
        summary: "supported harness versions, the check before a run, list --json",
        path: "docs/versions.md",
        content: include_str!("../docs/versions.md"),
    },
    Topic {
        name: "instructions",
        summary: "claudemd: exactly which instruction files a claude session reads",
        path: "docs/instructions.md",
        content: include_str!("../docs/instructions.md"),
    },
    Topic {
        name: "sandbox",
        summary: "what each sandbox level lets a run touch, per harness; writable roots",
        path: "docs/sandbox.md",
        content: include_str!("../docs/sandbox.md"),
    },
    Topic {
        name: "remote",
        summary: "-H HOST: running a command on another host over ssh",
        path: "docs/remote.md",
        content: include_str!("../docs/remote.md"),
    },
    Topic {
        name: "writable-roots",
        summary: "the paths outside the project a write run may write: build, cargo and package manager stores",
        path: "docs/writable-roots.md",
        content: include_str!("../docs/writable-roots.md"),
    },
    Topic {
        name: "message",
        summary: "steering a session: interrupt, resume, queued messages, exit status",
        path: "docs/message.md",
        content: include_str!("../docs/message.md"),
    },
    Topic {
        name: "message-settings",
        summary: "session settings and environment a message inherits",
        path: "docs/message-settings.md",
        content: include_str!("../docs/message-settings.md"),
    },
    Topic {
        name: "signals",
        summary: "what SIGINT, SIGTERM, SIGHUP and SIGKILL do to hrafnar, and why not to use them",
        path: "docs/signals.md",
        content: include_str!("../docs/signals.md"),
    },
    Topic {
        name: "deliver",
        summary: "--no-continue and --launch: a message only a run in flight takes",
        path: "docs/deliver.md",
        content: include_str!("../docs/deliver.md"),
    },
    Topic {
        name: "cold",
        summary: "the continuation limit on a cold session, and --cold",
        path: "docs/cold.md",
        content: include_str!("../docs/cold.md"),
    },
    Topic {
        name: "failures",
        summary: "why a run exited 1: death, stall, stated failure, interrupt",
        path: "docs/failures.md",
        content: include_str!("../docs/failures.md"),
    },
    Topic {
        name: "stall",
        summary: "the codex stall watchdog: what counts as progress, reading a stalled run",
        path: "docs/stall.md",
        content: include_str!("../docs/stall.md"),
    },
    Topic {
        name: "left-running",
        summary: "processes a run left running, teardown, and exit 3",
        path: "docs/left-running.md",
        content: include_str!("../docs/left-running.md"),
    },
    Topic {
        name: "denials",
        summary: "what the count of refused tool calls covers, and misses on maki",
        path: "docs/denials.md",
        content: include_str!("../docs/denials.md"),
    },
    Topic {
        name: "sessions",
        summary: "hrafnar sessions, ps and incidents: what a run left behind, and what runs now",
        path: "docs/sessions.md",
        content: include_str!("../docs/sessions.md"),
    },
    Topic {
        name: "ps",
        summary: "hrafnar ps: every launch running on this host, its state, --json",
        path: "docs/ps.md",
        content: include_str!("../docs/ps.md"),
    },
    Topic {
        name: "session-log",
        summary: "the session log: every field of a recorded row, and querying it with jq",
        path: "docs/session-log.md",
        content: include_str!("../docs/session-log.md"),
    },
    Topic {
        name: "usage",
        summary: "hrafnar sessions --usage: what runs spent, per harness and model",
        path: "docs/usage.md",
        content: include_str!("../docs/usage.md"),
    },
    Topic {
        name: "transcript",
        summary: "hrafnar transcript: a session's transcript as decoded entries, by run",
        path: "docs/transcript.md",
        content: include_str!("../docs/transcript.md"),
    },
    Topic {
        name: "tree",
        summary: "the run tree: which run started which, and --json for sessions and runs",
        path: "docs/tree.md",
        content: include_str!("../docs/tree.md"),
    },
    Topic {
        name: "launches",
        summary: "--launch-id, who sent a launch, sessions --launch for a job, refusals",
        path: "docs/launches.md",
        content: include_str!("../docs/launches.md"),
    },
    Topic {
        name: "projects",
        summary: "-C: acting on another project, the per-host project registry",
        path: "docs/projects.md",
        content: include_str!("../docs/projects.md"),
    },
];

/// Print `topic`, or the index with none. Returns the exit status.
///
/// An unknown topic is an error on stderr, index included, with nothing on
/// stdout: a caller capturing stdout must not mistake the index for the
/// document it asked for.
pub fn run(topic: Option<&str>) -> crate::exit::CommandExit {
    let Some(name) = topic else {
        return write_stdout(&index());
    };
    match TOPICS.iter().find(|t| t.name == name) {
        Some(t) => write_stdout(t.content),
        None => {
            errln!("error: no man topic '{name}'\n\n{}", index());
            crate::exit::CommandExit::Failed
        }
    }
}

fn index() -> String {
    let width = TOPICS.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut out = String::from("Topics. Run `hrafnar man <topic>` to read one.\n\n");
    for t in TOPICS {
        out.push_str(&format!("  {:width$}  {}\n", t.name, t.summary));
    }
    out
}

/// A write failure other than a closed pipe fails the command (`crate::out`).
fn write_stdout(text: &str) -> crate::exit::CommandExit {
    out!("{text}");
    crate::exit::CommandExit::Success
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The most a topic may hold. Past it, split the topic rather than grow
    /// it: a topic is printed whole, so its size is what a reader pays.
    const MAX_TOPIC_BYTES: usize = 12_000;

    fn topic(name: &str) -> &'static str {
        TOPICS.iter().find(|t| t.name == name).unwrap().content
    }

    #[test]
    fn names_and_paths_are_unique_and_match_the_docs_folder() {
        let names: BTreeSet<&str> = TOPICS.iter().map(|t| t.name).collect();
        let paths: BTreeSet<&str> = TOPICS.iter().map(|t| t.path).collect();
        assert_eq!(names.len(), TOPICS.len(), "duplicate topic name");
        assert_eq!(paths.len(), TOPICS.len(), "two topics share a file");

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut on_disk = BTreeSet::new();
        for entry in std::fs::read_dir(root.join("docs")).unwrap() {
            let path = entry.unwrap().path();
            assert!(!path.is_dir(), "docs/ is flat: {}", path.display());
            if path.extension().is_some_and(|e| e == "md") {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy();
                on_disk.insert(rel.into_owned());
            }
        }
        let catalog: BTreeSet<String> = paths.iter().map(|p| (*p).to_string()).collect();
        assert_eq!(on_disk, catalog, "docs/*.md and the topic catalog differ");

        for t in TOPICS {
            let file = std::fs::read_to_string(root.join(t.path)).unwrap();
            assert_eq!(
                file, t.content,
                "{} is not what {} includes",
                t.path, t.name
            );
        }
    }

    #[test]
    fn every_topic_is_nonempty_and_within_the_size_cap() {
        for t in TOPICS {
            assert!(!t.content.trim().is_empty(), "{} is empty", t.name);
            assert!(
                t.content.len() <= MAX_TOPIC_BYTES,
                "{} is {} bytes, over {MAX_TOPIC_BYTES}: split it into another topic",
                t.name,
                t.content.len()
            );
        }
    }

    /// A cross-reference is a complete command (`hrafnar man` or `hrafnar man
    /// <topic>` inside backticks, the one spelling the docs use), and every one
    /// must resolve. Anything else around `hrafnar man` is an error, opening
    /// backtick included, so a renamed topic cannot linger in a reference that
    /// no longer works.
    #[test]
    fn every_man_reference_names_a_topic() {
        for t in TOPICS {
            for (i, _) in t.content.match_indices("hrafnar man") {
                assert!(
                    t.content[..i].ends_with('`'),
                    "{}: `hrafnar man` reference not opened by a backtick",
                    t.name
                );
                let rest = &t.content[i + "hrafnar man".len()..];
                if rest.starts_with('`') {
                    continue;
                }
                let target = rest
                    .strip_prefix(' ')
                    .and_then(|r| r.split_once('`'))
                    .map(|(name, _)| name);
                match target {
                    Some(name) if TOPICS.iter().any(|x| x.name == name) => {}
                    _ => panic!(
                        "{}: `hrafnar man{}` is not `hrafnar man` or `hrafnar man <topic>` in backticks",
                        t.name,
                        rest.lines().next().unwrap_or("")
                    ),
                }
            }
        }
    }

    /// Navigation is by command only: a repository path means nothing to a
    /// reader holding only the binary. This catches inline links, reference
    /// definitions, autolinks, HTML anchors and any mention of a `.md` file or
    /// the reference folder. A bare `[shortcut]` reference cannot be told
    /// apart from a TOML table name like `[_audit]`, so it is the one form not
    /// caught; a shortcut without a definition is not a link anyway.
    #[test]
    fn docs_carry_no_links() {
        for t in TOPICS {
            let lower = t.content.to_ascii_lowercase();
            for bad in [
                "](",
                "<a ",
                "<a\n",
                "<a\t",
                "href",
                "<http",
                "reference/",
                ".md",
            ] {
                assert!(!lower.contains(bad), "{} contains {bad:?}", t.name);
            }
            // Any `<scheme:...>` autolink, `mailto:` included, and the bare
            // `<user@host>` email form.
            for (i, _) in t.content.match_indices('<') {
                let rest = &t.content[i + 1..];
                if let Some((inner, _)) = rest.split_once('>') {
                    assert!(
                        !(inner.contains('@') && !inner.contains(char::is_whitespace)),
                        "{}: email autolink <{inner}>",
                        t.name
                    );
                }
                let scheme: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || "+.-".contains(*c))
                    .collect();
                assert!(
                    scheme.is_empty() || !rest[scheme.len()..].starts_with(':'),
                    "{}: autolink <{scheme}:...>",
                    t.name
                );
            }
            // A reference definition, in any container: nothing else in these
            // docs needs the sequence, so it is banned outright rather than
            // parsed for.
            assert!(
                !t.content.contains("]:"),
                "{}: `]:` (a reference definition)",
                t.name
            );
        }
    }

    /// Rows of the first markdown table whose header starts with `header`.
    fn table(doc: &str, header: &str) -> Vec<Vec<String>> {
        let mut lines = doc.lines().skip_while(|l| !l.starts_with(header));
        assert!(lines.next().is_some(), "no table headed {header:?}");
        lines
            .skip(1) // the |---| rule
            .take_while(|l| l.starts_with('|'))
            .map(|l| {
                l.trim_matches('|')
                    .split('|')
                    .map(|c| c.trim().trim_matches('`').to_string())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_stale_cutoff_table_states_every_harnesses_cutoff() {
        let rows = table(
            topic("cold"),
            "| Harness | Refused when last touched more than |",
        );
        let documented: BTreeSet<(String, String)> = rows
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect();
        let actual: BTreeSet<(String, String)> = crate::harness::Harness::all()
            .iter()
            .map(|p| {
                let secs = p.stale_cutoff().as_secs();
                assert_eq!(
                    secs % 60,
                    0,
                    "{p}'s cutoff is not whole minutes; reword the table"
                );
                (p.as_str().to_string(), format!("{} minutes ago", secs / 60))
            })
            .collect();
        assert_eq!(documented, actual);
    }

    #[test]
    fn the_versions_table_states_every_harnesses_bounds() {
        let rows = table(
            topic("versions"),
            "| Harness | First supported | Refused from |",
        );
        let documented: BTreeSet<Vec<String>> = rows.iter().cloned().collect();
        assert_eq!(documented.len(), rows.len(), "duplicate harness rows");
        let actual: BTreeSet<Vec<String>> = crate::harness::Harness::all()
            .iter()
            .map(|h| {
                let bounds = h.version_bounds();
                vec![
                    h.as_str().to_owned(),
                    bounds.minimum.to_string(),
                    bounds
                        .refused_from
                        .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                ]
            })
            .collect();
        assert_eq!(documented, actual);
        let secs = crate::timings::VERSION_PROBE.as_secs();
        assert!(topic("versions").contains(&format!("within {secs} seconds")));
    }

    /// Pins the translation each harness receives and that claude records no
    /// level. It does not prove the harness enforces the level (that is the
    /// harness tests' and diagnostics' job), only that the table says what
    /// `hrafnar` passes on.
    /// One column per harness, so a new harness fails this until the table
    /// says what it does with each level.
    #[test]
    fn the_sandbox_table_states_each_harnesses_level() {
        use crate::harness::Harness;
        // Documentation remains an independent oracle. Derive only its
        // vocabulary/order from the header, not the expected permission cells.
        let header = topic("sandbox")
            .lines()
            .find(|line| line.starts_with("| `sandbox` |"))
            .expect("sandbox header");
        let columns: Vec<&str> = header
            .trim_matches('|')
            .split('|')
            .skip(1)
            .map(str::trim)
            .collect();
        let mut documented: Vec<Harness> = columns
            .iter()
            .map(|name| name.parse().expect("documented provider"))
            .collect();
        documented.sort_unstable();
        let mut all = Harness::all().to_vec();
        all.sort_unstable();
        assert_eq!(
            documented, all,
            "the sandbox table needs exactly one column per provider"
        );
        let rows = table(topic("sandbox"), header);
        let levels: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(
            levels,
            crate::config::SandboxLevel::NAMED
                .iter()
                .map(crate::config::SandboxLevel::as_str)
                .collect::<Vec<_>>()
        );
        for r in &rows {
            assert_eq!(r.len(), columns.len() + 1, "one cell per provider: {r:?}");
            for (i, name) in columns.iter().enumerate() {
                let p: Harness = name.parse().expect("a provider");
                let cell = &r[i + 1];
                let level = crate::config::SandboxLevel::from(r[0].as_str());
                let permissions = crate::harness::Permissions::profile(p, Some(&level));
                assert_eq!(
                    cell,
                    permissions.selector().unwrap_or("unsupported"),
                    "{p}: {r:?}"
                );
            }
        }
    }

    #[test]
    fn the_reserved_words_table_is_reserved_names_exactly() {
        // Clap owns names; the separately authored operator table must still
        // be checked against it. Generating its expected cells would hide drift.
        let rows = table(topic("config"), "| Reserved word | Why |");
        let documented: BTreeSet<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(documented.len(), rows.len(), "duplicate reserved word rows");
        let actual: BTreeSet<&str> = crate::config::reserved_names()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(documented, actual);
    }
}
