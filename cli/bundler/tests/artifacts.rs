//! The embedded artifacts must be what the generator (src/regen.rs) produces
//! today: the shims from src/bundle-shims.ts (always checked), and the
//! polyfills and THIRD_PARTY_NOTICES from polyfills/node_modules (checked when
//! installed: `npm ci --prefix cli/bundler/polyfills`).
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use singlepage_bundler::regen;

const FIX: &str =
    "run `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn assert_fresh(artifacts: &[regen::Artifact]) {
    let stale: Vec<String> = artifacts
        .iter()
        .filter(|a| {
            std::fs::read_to_string(crate_dir().join(&a.path))
                .ok()
                .as_deref()
                != Some(a.contents.as_str())
        })
        .map(|a| a.path.display().to_string())
        .collect();
    assert!(stale.is_empty(), "stale artifacts {stale:?}: {FIX}");
}

#[test]
fn shims_match_src_bundle_shims_ts() {
    if !common::repo_root().join("src/bundle-shims.ts").is_file() {
        eprintln!(
            "skipped: src/bundle-shims.ts is gone (the shims in generated/shims/ are now the source)"
        );
        return;
    }
    assert_fresh(&regen::shim_artifacts(common::repo_root()).unwrap());
}

#[test]
fn polyfills_and_notices_are_fresh() {
    if !crate_dir().join("polyfills/node_modules").is_dir() {
        eprintln!(
            "skipped: polyfills aren't installed; to check them run `npm ci --prefix cli/bundler/polyfills`"
        );
        return;
    }
    assert_fresh(&regen::all_artifacts(crate_dir(), common::repo_root()).unwrap());
}

#[test]
fn no_orphaned_polyfill_files() {
    let mut want: Vec<String> = regen::polyfill_names()
        .iter()
        .map(|n| format!("{n}.js"))
        .collect();
    want.sort();
    let mut have: Vec<String> = std::fs::read_dir(crate_dir().join("generated/polyfills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    have.sort();
    assert_eq!(
        have, want,
        "generated/polyfills/ doesn't match the polyfill table: {FIX}"
    );
}
