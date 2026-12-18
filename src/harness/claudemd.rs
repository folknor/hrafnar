//! A claude profile's `claudemd`: the instruction files a session reads,
//! named explicitly instead of discovered by claude.
//!
//! Claude's own controls cannot express "exactly these files" (the probes are
//! in `reference/claude.md`): whether an excluded file's `@` imports load
//! changes between its versions, a catch-all exclude also drops directories
//! added with `--add-dir`, excludes cannot be negated, and imports inside an added directory's CLAUDE.md are
//! not followed in a headless run. So hrafnar switches claude's discovery off
//! (`DISABLE_VAR`, which also stops the nested CLAUDE.md claude attaches when
//! the model reads a file below one) and hands the session the named files
//! itself, through `--append-system-prompt`.
//!
//! Paths resolve as `git -C` would: a relative entry against the project the
//! run targets, whichever config layer named it, so one global profile serves
//! every project; `~`, `$VAR` and `${VAR}` expand as for writable roots. A
//! session's row records the result, and a continuation takes those paths
//! verbatim (`ClaudeMd::Recorded`): expanding them again would read a `$` in
//! a path as a variable. A named file that cannot be read fails the launch.
//!
//! `@path` imports follow claude's rules, because the files are written for
//! claude: relative to the importing file, `\ ` for a space, never inside
//! code, and an import naming no readable text file stays as text. How deep
//! they nest is hrafnar's own limit, `MAX_IMPORT_HOPS`.
//!
//! The text goes on the command line, so one argument's kernel limit bounds
//! it; `MAX_TEXT` keeps well inside it, and no read goes past it.

use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The variable that switches claude's own CLAUDE.md loading off. Set to `1`
/// for a run with `claudemd`, and to `0` for one without, so a session
/// launched from inside a pinned one, which inherits its environment,
/// still discovers its own files as a run typed by hand would.
pub const DISABLE_VAR: &str = "CLAUDE_CODE_DISABLE_CLAUDE_MDS";

/// The variable that switches claude's auto memory off, set to `1` for a run
/// with `claudemd`. `DISABLE_VAR` alone stops claude loading what it
/// remembered but still tells the model it has a memory directory to write
/// to, so the run would save notes it never reads and other sessions do. Left
/// alone without a list: `0` is no neutral value, it turns memory on over the
/// operator's `autoMemoryEnabled: false`.
pub const DISABLE_MEMORY_VAR: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";

/// How many hops of `@` imports are followed from a named file.
const MAX_IMPORT_HOPS: usize = 5;

/// The most text passed as one argument. Linux refuses a single argument
/// over 128 KiB (`MAX_ARG_STRLEN`) with E2BIG.
const MAX_TEXT: usize = 120 * 1024;

/// A run's `claudemd` list, by where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeMd {
    /// As the profile wrote it: expanded and resolved against the project.
    Written(Vec<String>),
    /// As a session's row recorded it: absolute, used as it stands.
    Recorded(Vec<String>),
}

impl ClaudeMd {
    /// The absolute paths the run reads. Reads no files, so a launch and its
    /// record agree on the result.
    pub(crate) fn resolve(&self, root: &Path) -> Result<Vec<String>> {
        match self {
            Self::Recorded(paths) => Ok(paths.clone()),
            Self::Written(written) => written.iter().map(|e| resolve_entry(e, root)).collect(),
        }
    }
}

fn resolve_entry(entry: &str, root: &Path) -> Result<String> {
    let expanded = crate::project::expand_path(entry, &|name| std::env::var(name).ok())
        .map_err(|e| anyhow::anyhow!("claudemd entry '{entry}': {e}"))?;
    if expanded.is_empty() {
        bail!("claudemd entry '{entry}' is empty");
    }
    let path = Path::new(&expanded);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    absolute.into_os_string().into_string().map_err(|p| {
        anyhow::anyhow!(
            "claudemd entry '{entry}' resolves to a path that is not UTF-8: {}",
            Path::new(&p).display()
        )
    })
}

/// The text a session gets for its resolved files: each under a `Contents
/// of` header, as claude presents them, followed by what it imports. Empty
/// when no file is named. A named file that cannot be read as text is an
/// error naming its path.
pub(crate) fn assemble(paths: &[String]) -> Result<String> {
    let mut gather = Gather::default();
    for path in paths {
        let path = Path::new(path);
        let text = read_text(path)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("claudemd file {} could not be read", path.display()))?;
        gather.visit(path, &text, MAX_IMPORT_HOPS)?;
    }
    if gather.blocks.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("{HEADING}\n\n{}", gather.blocks.join("\n\n")))
}

const HEADING: &str =
    "Instruction files named by this session's profile are shown below. Follow them.";

#[derive(Default)]
struct Gather {
    /// Each file shown, by its canonical path: one file, however it was
    /// reached (`..`, a symlink), shows once.
    shown: HashSet<PathBuf>,
    /// The most import hops left any visit had, by canonical path and the
    /// directory its imports resolve from: a file first reached deep in a
    /// chain is followed again when reached with more, such as when the
    /// profile names it, and a file reached through another directory (a
    /// symlink) is followed from there too, as its relative imports differ.
    hops: HashMap<(PathBuf, PathBuf), usize>,
    blocks: Vec<String>,
    bytes: usize,
}

impl Gather {
    fn visit(&mut self, path: &Path, text: &str, hops: usize) -> Result<()> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        // Relative to the file as reached, as claude resolves it.
        let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        // The directory canonical too, so spellings of one directory
        // (`a/..`) cannot multiply the traversal.
        let key = (
            canonical.clone(),
            std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone()),
        );
        if self.hops.get(&key).is_some_and(|&had| had >= hops) {
            return Ok(());
        }
        self.hops.insert(key, hops);
        if self.shown.insert(canonical) {
            let block = format!("Contents of {}:\n\n{}", path.display(), text.trim_end());
            self.bytes += block.len() + 2;
            if self.bytes + HEADING.len() > MAX_TEXT {
                bail!(
                    "the claudemd files come to more than the {MAX_TEXT} bytes hrafnar can pass \
                     to claude, with their imports (at {}); name fewer files",
                    path.display()
                );
            }
            self.blocks.push(block);
        }
        if hops == 0 {
            return Ok(());
        }
        for import in imports(text) {
            let Some(target) = import_target(&import, &dir) else {
                continue;
            };
            match read_text(&target) {
                Ok(text) => self.visit(&target, &text, hops - 1)?,
                // Text too long to pass is a real import that cannot be
                // given, not a mention: dropping it silently would lose
                // instructions.
                Err(ReadError::TooLarge) => bail!(
                    "claudemd import {} is larger than the {MAX_TEXT} bytes hrafnar can pass \
                     to claude",
                    target.display()
                ),
                // Only a readable text file is an import; anything else, like
                // an `@name` mention, stays as the text it is.
                Err(ReadError::NotText(_)) => {}
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
enum ReadError {
    TooLarge,
    NotText(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(
                f,
                "larger than the {MAX_TEXT} bytes hrafnar can pass to claude"
            ),
            Self::NotText(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ReadError {}

/// A regular file's text, read no further than `MAX_TEXT`: not a FIFO or
/// device that could block or never end, and UTF-8 without NUL, which no
/// argument can carry. Opened without blocking and checked on the open
/// descriptor, so a path swapped for a FIFO after a check cannot hang it.
fn read_text(path: &Path) -> std::result::Result<String, ReadError> {
    use std::os::unix::fs::OpenOptionsExt;
    let not_text = |e: std::io::Error| ReadError::NotText(e.to_string());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(not_text)?;
    if !file.metadata().map_err(not_text)?.is_file() {
        return Err(ReadError::NotText("not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_TEXT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(not_text)?;
    if bytes.len() > MAX_TEXT {
        return Err(ReadError::TooLarge);
    }
    let text = String::from_utf8(bytes).map_err(|_| ReadError::NotText("not UTF-8 text".into()))?;
    if text.contains('\0') {
        return Err(ReadError::NotText("contains a NUL byte".into()));
    }
    Ok(text)
}

/// Where an import points: `~/` from the home directory, `/` as written,
/// anything else relative to the importing file's directory.
fn import_target(import: &str, dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = import.strip_prefix("~/") {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        return Some(PathBuf::from(home).join(rest));
    }
    let path = Path::new(import);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    })
}

/// The `@path` imports in a file, in order: an `@` at the start of a line or
/// after whitespace, up to the next unescaped whitespace (`\ ` is a space in
/// the path), outside every code block and code span as Markdown reads them.
fn imports(text: &str) -> Vec<String> {
    let mut masked = text.as_bytes().to_vec();
    for (event, range) in pulldown_cmark::Parser::new(text).into_offset_iter() {
        let code = matches!(
            event,
            pulldown_cmark::Event::Code(_)
                | pulldown_cmark::Event::Start(pulldown_cmark::Tag::CodeBlock(_))
        );
        if code {
            for byte in &mut masked[range] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
        }
    }
    // Only ASCII bytes were replaced, with ASCII, so this stays valid UTF-8.
    let masked = String::from_utf8_lossy(&masked);
    let mut out = Vec::new();
    for line in masked.lines() {
        let mut prev_space = true;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '@' && prev_space {
                let mut path = String::new();
                while let Some(&next) = chars.peek() {
                    if next == '\\' {
                        chars.next();
                        match chars.peek() {
                            Some(' ') => {
                                path.push(' ');
                                chars.next();
                            }
                            _ => path.push('\\'),
                        }
                    } else if next.is_whitespace() {
                        break;
                    } else {
                        path.push(next);
                        chars.next();
                    }
                }
                if !path.is_empty() {
                    out.push(path);
                }
                prev_space = false;
                continue;
            }
            prev_space = c.is_whitespace();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-scratch")
                .join(format!(
                    "claudemd-{name}-{}",
                    crate::config::generate_uuid()
                ));
            std::fs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn write(&self, name: &str, text: &str) -> String {
            let path = self.join(name);
            std::fs::write(&path, text).expect("write");
            path.display().to_string()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn imports_skip_code_and_mid_word_ats() {
        let text = "@a.md and @b.md\nmail me@host.no\n`@inline.md`\n``x ` @span.md``\n\
                    ````\n```\n@fenced.md\n```\n````\n> ```\n> @quoted.md\n> ```\n  @c.md\n";
        assert_eq!(imports(text), ["a.md", "b.md", "c.md"]);
    }

    #[test]
    fn an_escaped_space_stays_in_the_path() {
        assert_eq!(
            imports(r"see @Design\ Docs/api.md now"),
            ["Design Docs/api.md"]
        );
    }

    #[test]
    fn written_entries_resolve_against_the_project_and_recorded_ones_stand() {
        let root = Path::new("/projects/bz");
        let written = ClaudeMd::Written(vec!["AGENTS.md".into(), "/etc/rules.md".into()]);
        assert_eq!(
            written.resolve(root).expect("resolves"),
            ["/projects/bz/AGENTS.md", "/etc/rules.md"]
        );
        assert!(
            ClaudeMd::Written(vec![String::new()])
                .resolve(root)
                .is_err()
        );
        // A `$` a recorded path holds is part of the path, not a variable.
        let recorded = ClaudeMd::Recorded(vec!["/work/$demo/AGENTS.md".into()]);
        assert_eq!(
            recorded.resolve(root).expect("verbatim"),
            ["/work/$demo/AGENTS.md"]
        );
    }

    #[test]
    fn named_files_bring_their_imports_once_and_missing_imports_stay_text() {
        let d = Scratch::new("imports");
        let claude = d.write(
            "CLAUDE.md",
            "@AGENTS.md\n@missing.md\n@./AGENTS.md\nrules\n",
        );
        let agents = d.write("AGENTS.md", "agents @CLAUDE.md\n");
        let text = assemble(std::slice::from_ref(&claude)).expect("assembles");
        let at = |p: &str| text.find(&format!("Contents of {p}:"));
        assert!(at(&claude).is_some() && at(&agents).is_some(), "{text}");
        assert!(
            at(&claude) < at(&agents),
            "imports follow their importer: {text}"
        );
        assert_eq!(
            text.matches("Contents of").count(),
            2,
            "a cycle and an alias add nothing: {text}"
        );
        assert!(text.contains("@missing.md"), "{text}");
    }

    #[test]
    fn an_empty_list_reads_nothing_and_an_unreadable_named_file_fails() {
        assert_eq!(assemble(&[]).expect("empty"), "");
        let d = Scratch::new("missing");
        let missing = d.join("nope.md").display().to_string();
        let err = assemble(std::slice::from_ref(&missing))
            .expect_err("missing")
            .to_string();
        assert!(err.contains(&missing), "{err}");
        let dir = d.0.display().to_string();
        assert!(assemble(&[dir]).is_err(), "a directory is not a file");
        let nul = d.write("nul.md", "a\0b");
        assert!(assemble(&[nul]).is_err(), "no argument carries a NUL");
        let big = d.write("big.md", &"x".repeat(MAX_TEXT + 1));
        assert!(assemble(&[big]).is_err(), "over the argument bound");
    }

    #[test]
    fn imports_stop_at_the_hop_limit_and_a_named_file_gets_its_own() {
        let d = Scratch::new("depth");
        for i in 0..9 {
            d.write(&format!("{i}.md"), &format!("@{}.md\n", i + 1));
        }
        let first = d.join("0.md").display().to_string();
        let text = assemble(std::slice::from_ref(&first)).expect("assembles");
        assert_eq!(
            text.matches("Contents of").count(),
            MAX_IMPORT_HOPS + 1,
            "{text}"
        );
        // 5.md was reached with no hops left; named, it is followed again.
        let fifth = d.join("5.md").display().to_string();
        let text = assemble(&[first, fifth]).expect("assembles");
        assert_eq!(text.matches("Contents of").count(), 9, "{text}");
    }

    #[test]
    fn a_file_reached_through_two_directories_imports_from_each() {
        let d = Scratch::new("alias");
        std::fs::create_dir_all(d.join("a")).expect("a");
        std::fs::create_dir_all(d.join("b")).expect("b");
        d.write("shared.md", "@local.md\n");
        d.write("a/local.md", "from a\n");
        d.write("b/local.md", "from b\n");
        for side in ["a", "b"] {
            std::os::unix::fs::symlink(d.join("shared.md"), d.join(&format!("{side}/rules.md")))
                .expect("symlink");
        }
        let paths =
            ["a", "b"].map(|side| d.join(&format!("{side}/rules.md")).display().to_string());
        let text = assemble(&paths).expect("assembles");
        assert!(text.contains("from a") && text.contains("from b"), "{text}");
        assert_eq!(
            text.matches("@local.md").count(),
            1,
            "the shared file shows once: {text}"
        );
    }

    #[test]
    fn an_import_too_large_to_pass_fails_rather_than_vanishing() {
        let d = Scratch::new("bigimport");
        let named = d.write("CLAUDE.md", "@big.md\n");
        let big = d.write("big.md", &"x".repeat(MAX_TEXT + 1));
        let err = format!("{:#}", assemble(&[named]).expect_err("too large"));
        assert!(err.contains(&big), "{err}");
    }
}
