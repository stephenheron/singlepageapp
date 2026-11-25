//! Package corpus: every `tests/fixtures/corpus/server/*` entry is bundled by
//! Bun (src/bundle.ts's `bundleEntry`, via tests/tools/bun-bundle.ts) and by
//! this crate, both bundles run in the real Rust sandbox, and the results must
//! be identical. This gates Rolldown and polyfill upgrades (README.md).
//!
//! Needs bun on PATH and the fixture's packages installed (not committed):
//!
//!   bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus
//!
//! Skipped with a message otherwise. `CORPUS_VERBOSE=1` prints both results
//! for every fixture, not only differing ones.
#![allow(clippy::unwrap_used)]

mod common;

use std::{collections::BTreeMap, path::Path, process::Command, time::Instant};

use common::{SandboxEnv, repo_root};
use serde::Deserialize;
use serde_json::{Value, json};
use singlepage_bundler::{bundle_entry, bundled_path, is_code_entry};
use singlepage_sandbox::RunResult;

/// Entries that fail in the sandbox with both bundlers, and why. The test
/// fails if one starts working, so the entry can be removed from here.
const KNOWN_FAILURES: &[(&str, &str)] = &[(
    "server/jwt.ts",
    // jsonwebtoken checks `key instanceof crypto.KeyObject`; the node:crypto
    // shim (src/bundle-shims.ts) has no KeyObject. Same in the Bun sandbox.
    "invalid 'instanceof' right operand",
)];

const INSTALL: &str = "bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus";

#[derive(Deserialize)]
struct BunResult {
    ok: bool,
    code: Option<String>,
    error: Option<String>,
    inputs: Option<Vec<String>>,
}

/// What a bundle does in the sandbox, as comparable JSON.
fn outcome(r: &RunResult) -> Value {
    match r {
        RunResult::Ok(json) => {
            let v: Value = serde_json::from_str(json).unwrap();
            match v.get("body").and_then(Value::as_str) {
                Some(b) => serde_json::from_str(b).unwrap_or(Value::String(b.into())),
                None => v,
            }
        }
        other => json!({ "error": format!("{other:?}") }),
    }
}

#[tokio::test]
async fn corpus_bun_and_rolldown_bundles_behave_the_same_in_the_sandbox() {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
    if !project.join("node_modules").is_dir() {
        eprintln!("skipped: corpus packages aren't installed; run `{INSTALL}`");
        return;
    }
    if !repo_root().join("src/bundle.ts").is_file() {
        eprintln!("skipped: src/bundle.ts (the Bun bundler) is gone");
        return;
    }
    let project = project.canonicalize().unwrap();
    let mut rels: Vec<String> = std::fs::read_dir(project.join("server"))
        .unwrap()
        .map(|e| format!("server/{}", e.unwrap().file_name().to_string_lossy()))
        .filter(|rel| is_code_entry(rel))
        .collect();
    rels.sort();

    let bun = match Command::new("bun")
        .arg(repo_root().join("cli/bundler/tests/tools/bun-bundle.ts"))
        .arg(&project)
        .args(&rels)
        .output()
    {
        Ok(out) => out,
        Err(_) => {
            eprintln!("skipped: bun is not on PATH");
            return;
        }
    };
    assert!(
        bun.status.success(),
        "bun-bundle.ts failed: {}",
        String::from_utf8_lossy(&bun.stderr)
    );
    let bun: BTreeMap<String, BunResult> = serde_json::from_slice(&bun.stdout).unwrap();

    let env = SandboxEnv::new();
    let verbose = std::env::var_os("CORPUS_VERBOSE").is_some();
    let mut table = vec![
        "| fixture | Bun KB | Rolldown KB | Rolldown ms | inputs Bun/Rolldown | sandbox result |"
            .to_string(),
        "| --- | --- | --- | --- | --- | --- |".to_string(),
    ];
    let mut diffs = Vec::new();
    let mut failed = Vec::new();
    for rel in &rels {
        let b = &bun[rel];
        let start = Instant::now();
        let r = bundle_entry(rel, &project);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let out = bundled_path(rel);
        let bun_outcome = match (&b.ok, &b.code) {
            (true, Some(code)) => outcome(&env.run("bun-site", &out, code, json!({})).await),
            _ => json!({ "buildError": b.error }),
        };
        let rd_outcome = match &r {
            Ok(bundle) => outcome(&env.run("rd-site", &out, &bundle.code, json!({})).await),
            Err(e) => json!({ "buildError": e.message }),
        };
        let same = bun_outcome == rd_outcome;
        let kb = |n: Option<usize>| n.map_or("-".into(), |n| format!("{:.1}", n as f64 / 1024.0));
        table.push(format!(
            "| {rel} | {} | {} | {ms:.0} | {}/{} | {} |",
            kb(b.code.as_ref().map(String::len)),
            kb(r.as_ref().ok().map(|b| b.code.len())),
            b.inputs.as_ref().map_or(0, Vec::len),
            r.as_ref().map_or(0, |b| b.inputs.len()),
            if same { "same" } else { "**DIFF**" },
        ));
        if !same || verbose {
            let detail = format!("{rel}\n  Bun:      {bun_outcome}\n  Rolldown: {rd_outcome}");
            if same {
                eprintln!("{detail}");
            } else {
                diffs.push(detail);
            }
        }
        // An error in the sandbox on both sides would compare equal; the
        // corpus entries are all meant to run.
        let failure = rd_outcome
            .get("error")
            .or_else(|| rd_outcome.get("buildError"));
        match (KNOWN_FAILURES.iter().find(|(r, _)| r == rel), failure) {
            (None, None) => {}
            (Some((_, want)), Some(got)) if got.to_string().contains(want) => {
                eprintln!("{rel}: known failure: {want}");
            }
            (Some((_, want)), _) => failed.push(format!(
                "{rel}: expected the known failure {want:?}, got {rd_outcome}: update KNOWN_FAILURES"
            )),
            (None, Some(_)) => failed.push(format!("{rel}: {rd_outcome} (Bun: {bun_outcome})")),
        }
    }
    eprintln!("{}", table.join("\n"));
    assert!(diffs.is_empty(), "results differ:\n{}", diffs.join("\n"));
    assert!(failed.is_empty(), "entries failed:\n{}", failed.join("\n"));
}
