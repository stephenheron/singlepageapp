//! The embedded runtime bundle must be what `tools/build-runtime.ts` builds
//! from today's sources.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

#[test]
fn runtime_artifact_is_fresh() {
    let Ok(out) = Command::new("bun")
        .arg("crates/sandbox/tools/build-runtime.ts")
        .arg("--check")
        .current_dir(repo())
        .output()
    else {
        eprintln!("skipped: bun is not on PATH");
        return;
    };
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
