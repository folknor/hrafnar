//! The source identity of this build: a hash of every file the binary is
//! compiled from, so two hosts can tell whether they run the same `hrafnar`
//! without comparing bytes, which their own toolchains make differ.
//!
//! The inputs are `src/` and `docs/` (compiled in through `include_str!`),
//! `Cargo.toml`, `Cargo.lock` and this file, each recorded as its path and
//! content with lengths in front, in sorted order, so neither a rename nor a
//! moved byte can collide with another tree. It identifies the source, not
//! the behaviour: a test-only change refuses an otherwise equal build, and
//! that is the price of a check that never passes two different sources.
//!
//! `rerun-if-changed` names each directory (cargo scans one whole) and each
//! file, so an edit, an addition and a removal all rebuild the identity.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let mut files = Vec::new();
    for dir in ["src", "docs"] {
        println!("cargo:rerun-if-changed={dir}");
        collect(&root.join(dir), &mut files);
    }
    for file in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={file}");
        let path = root.join(file);
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    let mut hash = Sha256::new();
    for path in &files {
        let rel = path.strip_prefix(&root).unwrap_or(path);
        let name = rel.to_string_lossy();
        let content = std::fs::read(path).unwrap_or_default();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((content.len() as u64).to_le_bytes());
        hash.update(&content);
    }
    let digest = hash.finalize();
    let id: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=HRAFNAR_SOURCE_ID={id}");
}

/// Every regular file under `dir`, skipping what an editor or the OS leaves
/// beside sources (dot files), which nothing compiles.
fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect(&path, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}
