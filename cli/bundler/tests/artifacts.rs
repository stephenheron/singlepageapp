//! The checked-in artifacts must be what the generator (src/regen.rs) produces
//! today: the polyfills and the bundler's THIRD_PARTY_NOTICES when
//! `cli/bundler/polyfills` is installed, and the sandbox runtime and its
//! notices when `crates/sandbox/runtime` is installed (`npm ci --prefix <dir>`).
//! Without the packages only the cheap checks run (and the sandbox crate's own
//! tests check the runtime's inputs digest).
#![allow(clippy::unwrap_used)]

mod common;

use singlepage_bundler::regen;

const FIX: &str =
    "run `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`";

fn assert_fresh(artifacts: &[regen::Artifact]) {
    let stale: Vec<String> = artifacts
        .iter()
        .filter(|a| {
            std::fs::read_to_string(common::repo_root().join(&a.path))
                .ok()
                .as_deref()
                != Some(a.contents.as_str())
        })
        .map(|a| a.path.display().to_string())
        .collect();
    assert!(stale.is_empty(), "stale artifacts {stale:?}: {FIX}");
}

fn installed(dir: &str) -> bool {
    let ok = common::repo_root().join(dir).join("node_modules").is_dir();
    if !ok {
        eprintln!("skipped: {dir} isn't installed; to check it run `npm ci --prefix {dir}`");
    }
    ok
}

#[test]
fn polyfills_and_notices_are_fresh() {
    if installed("cli/bundler/polyfills") {
        assert_fresh(&regen::polyfill_artifacts(common::repo_root()).unwrap());
    }
}

#[test]
fn sandbox_runtime_and_notices_are_fresh() {
    if installed(regen::RUNTIME_DIR) {
        assert_fresh(&regen::runtime_artifacts(common::repo_root()).unwrap());
    }
}

#[test]
fn no_orphaned_polyfill_files() {
    let mut want: Vec<String> = regen::polyfill_names()
        .iter()
        .map(|n| format!("{n}.js"))
        .collect();
    want.sort();
    let mut have: Vec<String> =
        std::fs::read_dir(common::repo_root().join("cli/bundler/generated/polyfills"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
    have.sort();
    assert_eq!(
        have, want,
        "generated/polyfills/ doesn't match the polyfill table: {FIX}"
    );
}
