//! Which bytes of a session transcript one invocation appended.
//!
//! A session transcript (a codex rollout, a claude session file) is one
//! append-only JSONL file (of a compressed rollout, its decoded bytes) that every invocation of the session writes to, so
//! attributing a record to an invocation needs the interval that invocation
//! appended. The interval is measured by the harness adapter around the
//! attempt itself: opened before the harness is spawned and sealed after its
//! teardown, before any recovery attempt runs. Measuring it when rows are
//! written instead would charge a dead run with its recovery's bytes, since
//! both rows are written after the recovery ends.
//!
//! An offset only means something within one generation of the file. So the
//! opening keeps a digest of everything before the start, and the seal
//! re-reads the file and refuses the span when that prefix changed (the
//! harness rewrote the file during the attempt) or the artifact moved. The
//! sealed span carries a digest of its own bytes, which a reader verifies
//! before attributing anything: a later rewrite that keeps sizes and line
//! boundaries still fails it. A failed check never falls back to a guess; the
//! bytes are then attributed to nobody.
//!
//! What a span proves is that its bytes appeared while that attempt ran, not
//! who authored them: a harness that copies old records forward (claude
//! compaction) copies them into the span of the attempt that ran then.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The verified interval of a transcript one invocation appended, as
/// recorded on its session row.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptSpan {
    /// The transcript file the attempt appended to, exactly: a reader
    /// attributes only against the very file it was sealed against
    /// (`transcript::identity`).
    pub path: crate::recorded_path::RecordedPath,
    /// Byte offset where the attempt's first record begins.
    pub start: u64,
    /// Byte offset just past the attempt's last complete record.
    pub end: u64,
    /// Hex sha256 of the bytes `start..end`.
    pub sha256: String,
}

impl TranscriptSpan {
    /// Whether `bytes`, the transcript as read now, still holds this span
    /// exactly: in range, on line boundaries, and with the sealed digest.
    pub fn verifies(&self, bytes: &[u8]) -> bool {
        let (Ok(start), Ok(end)) = (usize::try_from(self.start), usize::try_from(self.end)) else {
            return false;
        };
        start <= end
            && end <= bytes.len()
            && line_start(bytes, start)
            && (end == start || bytes[end - 1] == b'\n')
            && hex(&Sha256::digest(&bytes[start..end])) == self.sha256
    }
}

/// What was known about the transcript before the attempt began.
#[derive(Clone, Debug)]
pub(crate) struct Opening {
    /// The file the attempt resumes; `None` for a fresh session, whose
    /// transcript did not exist yet, so every byte in it will be the attempt's.
    path: Option<PathBuf>,
    start: u64,
    /// Digest of the bytes before `start`.
    prefix: String,
}

impl Opening {
    /// A fresh session: its transcript does not exist yet.
    pub(crate) fn fresh() -> Self {
        Self {
            path: None,
            start: 0,
            prefix: hex(&Sha256::digest([])),
        }
    }

    /// A resume of the transcript at `path`: the attempt's bytes begin at its
    /// current end.
    pub(crate) fn existing(path: &Path) -> std::io::Result<Self> {
        let bytes = crate::transcript::read_transcript(path)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            start: bytes.len() as u64,
            prefix: hex(&Sha256::digest(&bytes)),
        })
    }

    pub(crate) fn start(&self) -> u64 {
        self.start
    }

    pub(crate) fn is_fresh(&self) -> bool {
        self.path.is_none()
    }
}

/// A sealed span and the transcript bytes it was sealed against, so the
/// adapter can read the attempt's own records without reading the file again.
pub(crate) struct Sealed {
    pub span: TranscriptSpan,
    pub bytes: Vec<u8>,
}

impl Sealed {
    /// The attempt's own bytes.
    pub(crate) fn own(&self) -> &[u8] {
        // In range by construction (`seal`).
        let start = usize::try_from(self.span.start).unwrap_or(usize::MAX);
        let end = usize::try_from(self.span.end).unwrap_or(usize::MAX);
        self.bytes.get(start..end).unwrap_or_default()
    }

    /// The bytes before the attempt.
    pub(crate) fn before(&self) -> &[u8] {
        let start = usize::try_from(self.span.start).unwrap_or(usize::MAX);
        self.bytes.get(..start).unwrap_or_default()
    }
}

/// Seal the attempt `opening` began, against the transcript now at `path`.
/// An `Err` says why no span can be attributed; it is never a partial span.
pub(crate) fn seal(opening: &Opening, path: &Path) -> Result<Sealed, String> {
    // Codex restores a compressed rollout to the plain file before appending.
    if let Some(opened) = &opening.path
        && crate::transcript::plain_path(opened) != crate::transcript::plain_path(path)
    {
        return Err(format!(
            "the transcript moved from {} to {} during the run",
            opened.display(),
            path.display()
        ));
    }
    let bytes = crate::transcript::read_transcript(path)
        .map_err(|e| format!("the transcript {} could not be read: {e}", path.display()))?;
    let Ok(start) = usize::try_from(opening.start) else {
        return Err("the transcript start offset does not fit in memory".to_owned());
    };
    if start > bytes.len() {
        return Err("the transcript is shorter than it was when the run began".to_owned());
    }
    if hex(&Sha256::digest(&bytes[..start])) != opening.prefix {
        return Err("the transcript was rewritten during the run".to_owned());
    }
    if !line_start(&bytes, start) {
        return Err("the run began in the middle of a transcript record".to_owned());
    }
    // A record still being written belongs to nobody yet; the harness has
    // been torn down, so in practice there is none.
    let end = bytes[start..]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(start, |i| start + i + 1);
    let span = TranscriptSpan {
        path: path.into(),
        start: opening.start,
        end: end as u64,
        sha256: hex(&Sha256::digest(&bytes[start..end])),
    };
    Ok(Sealed { span, bytes })
}

fn line_start(bytes: &[u8], at: usize) -> bool {
    at == 0 || bytes.get(at - 1) == Some(&b'\n')
}

/// Lowercase hex, for digests.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Hex sha256 of `bytes`.
/// The digest of the parts concatenated, without copying them together.
pub(crate) fn sha256_parts(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target/test-scratch")
                .join(format!("span-{name}-{}", crate::config::generate_uuid()));
            std::fs::create_dir_all(&dir).expect("scratch");
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_resume_owns_exactly_what_it_appended() {
        let scratch = Scratch::new("resume");
        let path = scratch.0.join("t.jsonl");
        std::fs::write(&path, "old\n").expect("write");
        let opening = Opening::existing(&path).expect("open");
        std::fs::write(&path, "old\nnew\nhalf").expect("append");
        let sealed = seal(&opening, &path).expect("seal");
        assert_eq!(sealed.own(), b"new\n");
        assert_eq!(sealed.before(), b"old\n");
        assert!(sealed.span.verifies(&sealed.bytes));
        assert!(
            sealed.span.verifies(b"old\nnew\nlater\n"),
            "appends keep it"
        );
    }

    #[test]
    fn a_resume_of_a_compressed_rollout_seals_on_the_restored_file() {
        let scratch = Scratch::new("compressed");
        let path = scratch.0.join("rollout-1.jsonl");
        let compressed = scratch.0.join("rollout-1.jsonl.zst");
        let cold = zstd::stream::encode_all(&b"old\n"[..], 3).expect("zstd");
        std::fs::write(&compressed, cold).expect("write");
        let opening = Opening::existing(&compressed).expect("open");
        assert_eq!(opening.start(), 4, "of the decoded bytes");
        std::fs::remove_file(&compressed).expect("restored");
        std::fs::write(&path, "old\nnew\n").expect("append");
        let sealed = seal(&opening, &path).expect("seal");
        assert_eq!(sealed.own(), b"new\n");
        assert_eq!(sealed.span.path.as_path(), path);
    }

    #[test]
    fn a_rewrite_during_the_run_seals_nothing() {
        let scratch = Scratch::new("rewrite");
        let path = scratch.0.join("t.jsonl");
        std::fs::write(&path, "aaa\n").expect("write");
        let opening = Opening::existing(&path).expect("open");
        std::fs::write(&path, "bbb\nnew\n").expect("rewrite");
        assert!(seal(&opening, &path).is_err());
        std::fs::write(&path, "aa\n").expect("shrink");
        assert!(seal(&opening, &path).is_err());
        assert!(seal(&opening, &scratch.0.join("other.jsonl")).is_err());
    }

    #[test]
    fn a_later_equal_length_rewrite_fails_verification() {
        let span = TranscriptSpan {
            path: "t".into(),
            start: 4,
            end: 8,
            sha256: sha256_parts(&[b"bbb\n"]),
        };
        assert!(span.verifies(b"aaa\nbbb\n"));
        // The shift-and-replace rewrite: same size, same line boundaries.
        assert!(!span.verifies(b"bbb\nccc\n"));
        assert!(!span.verifies(b"aaa\nbb"), "past the end");
        assert!(!span.verifies(b"aaaabbb\n"), "not on a line boundary");
    }

    #[test]
    fn a_fresh_session_owns_its_whole_file() {
        let scratch = Scratch::new("fresh");
        let path = scratch.0.join("t.jsonl");
        std::fs::write(&path, "one\ntwo\n").expect("write");
        let sealed = seal(&Opening::fresh(), &path).expect("seal");
        assert_eq!(sealed.own(), b"one\ntwo\n");
        assert!(Opening::fresh().is_fresh());
    }
}
