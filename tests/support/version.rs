//! What a stub harness answers to `--version`: hrafnar admits a harness on
//! it before it runs one, stubs included.
#![allow(dead_code)]

use hrafnar::harness::{Harness, Triple};

/// The line `harness` prints for `version`, in its own format.
pub fn line(harness: Harness, version: &str) -> String {
    match harness {
        Harness::Claude => format!("{version} (Claude Code)"),
        Harness::Codex => format!("codex-cli {version}"),
        Harness::Grok => format!("grok {version} (eb1a2256660d)"),
        Harness::Maki => format!("maki {version}"),
        Harness::Agy => version.to_owned(),
    }
}

/// The oldest version of `harness` hrafnar supports.
pub fn supported(harness: Harness) -> String {
    harness.version_bounds().minimum.to_string()
}

/// The last patch before it, which hrafnar refuses.
pub fn too_old(harness: Harness) -> String {
    let Triple(major, minor, patch) = harness.version_bounds().minimum;
    let before = match patch.checked_sub(1) {
        Some(patch) => Triple(major, minor, patch),
        None => Triple(major, minor - 1, 999),
    };
    before.to_string()
}

/// Shell lines for the top of a stub: answer `--version` as the oldest
/// supported `harness` and exit, before the stub does anything else.
pub fn answer(harness: Harness) -> String {
    format!(
        "if [ \"$1\" = --version ]; then printf '%s\\n' '{}'; exit 0; fi\n",
        line(harness, &supported(harness))
    )
}

/// `script`, a whole `/bin/sh` stub, answering `--version` first.
pub fn answering(harness: Harness, script: &str) -> String {
    let body = script
        .strip_prefix("#!/bin/sh\n")
        .expect("a stub starts with its shebang");
    format!("#!/bin/sh\n{}{body}", answer(harness))
}
