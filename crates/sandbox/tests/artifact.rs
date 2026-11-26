//! The embedded runtime bundle (src/js/sandbox-runtime.js) must have been
//! generated from today's sources in runtime/. The generator lives in the CLI
//! workspace (it needs Rolldown, which this workspace must not depend on) and
//! records a digest of its inputs in the artifact's first line; this test
//! recomputes it. The CLI workspace's `tests/artifacts.rs` compares the whole
//! output when the runtime's npm packages are installed.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const FIX: &str = "run `npm ci --prefix crates/sandbox/runtime` and \
     `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate -- --runtime`";

/// Must stay identical to `runtime_inputs_digest` in cli/bundler/src/regen.rs:
/// SHA-256 over the files directly in `dir`, in name order, each as
/// `name\0len\0contents`.
fn inputs_digest(dir: &Path) -> String {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let mut h = Sha256::new();
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        h.update(f.file_name().unwrap().to_string_lossy().as_bytes());
        h.update(b"\0");
        h.update(bytes.len().to_string().as_bytes());
        h.update(b"\0");
        h.update(&bytes);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn runtime_artifact_matches_its_sources() {
    let krate = Path::new(env!("CARGO_MANIFEST_DIR"));
    let artifact = std::fs::read_to_string(krate.join("src/js/sandbox-runtime.js")).unwrap();
    let first = artifact.lines().next().unwrap_or_default();
    let recorded = first
        .split_once("(inputs sha256:")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(hex, _)| hex)
        .unwrap_or_else(|| panic!("src/js/sandbox-runtime.js has no inputs digest: {FIX}"));
    assert_eq!(
        recorded,
        inputs_digest(&krate.join("runtime")),
        "src/js/sandbox-runtime.js is stale: {FIX}"
    );
}
