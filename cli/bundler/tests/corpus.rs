//! Package corpus: every `tests/fixtures/corpus/server/*` entry is bundled,
//! run in the real Rust sandbox, and its result must match the one recorded in
//! `tests/fixtures/corpus/expected.json`. The recorded results were first
//! taken from Bun's bundles of the same entries (identical to Rolldown's at the
//! time), so they are what these packages are known to do. This gates Rolldown
//! and polyfill upgrades (README.md).
//!
//! Needs the fixture's packages installed (not committed):
//!
//!   bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus
//!
//! Skipped with a message otherwise. `CORPUS_VERBOSE=1` prints every result;
//! `CORPUS_RECORD=1` rewrites expected.json (review the diff: a changed result
//! is a behaviour change for sites using that package).
#![allow(clippy::unwrap_used)]

mod common;

use std::{collections::BTreeMap, path::Path, time::Instant};

use common::SandboxEnv;
use serde_json::{Value, json};
use singlepage_bundler::{bundle_entry, bundled_path, is_code_entry};
use singlepage_sandbox::RunResult;

/// Entries that fail in the sandbox, and why. The test fails if one starts
/// working, so the entry can be removed from here.
const KNOWN_FAILURES: &[(&str, &str)] = &[(
    "server/jwt.ts",
    // jsonwebtoken checks `key instanceof crypto.KeyObject`; the node:crypto
    // shim (shims/node-crypto.js) has no KeyObject.
    "invalid 'instanceof' right operand",
)];

const INSTALL: &str = "bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus";

/// What a bundle does in the sandbox, as comparable JSON.
fn outcome(r: &RunResult) -> Value {
    match r {
        RunResult::Ok(reply) => {
            let v: Value = serde_json::from_str(&reply.json).unwrap();
            match v.get("body").and_then(Value::as_str) {
                Some(b) => serde_json::from_str(b).unwrap_or(Value::String(b.into())),
                None => v,
            }
        }
        other => json!({ "error": format!("{other:?}") }),
    }
}

#[tokio::test]
async fn corpus_bundles_behave_as_recorded_in_the_sandbox() {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
    if !project.join("node_modules").is_dir() {
        eprintln!("skipped: corpus packages aren't installed; run `{INSTALL}`");
        return;
    }
    let project = project.canonicalize().unwrap();
    let expected_path = project.join("expected.json");
    let record = std::env::var_os("CORPUS_RECORD").is_some();
    let expected: BTreeMap<String, Value> = if record {
        BTreeMap::new()
    } else {
        serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap()
    };
    let mut rels: Vec<String> = std::fs::read_dir(project.join("server"))
        .unwrap()
        .map(|e| format!("server/{}", e.unwrap().file_name().to_string_lossy()))
        .filter(|rel| is_code_entry(rel))
        .collect();
    rels.sort();

    let env = SandboxEnv::new();
    let verbose = std::env::var_os("CORPUS_VERBOSE").is_some();
    let mut table = vec![
        "| fixture | KB | ms | inputs | sandbox result |".to_string(),
        "| --- | --- | --- | --- | --- |".to_string(),
    ];
    let mut results = BTreeMap::new();
    let mut diffs = Vec::new();
    let mut failed = Vec::new();
    for rel in &rels {
        let start = Instant::now();
        let r = bundle_entry(rel, &project);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let got = match &r {
            Ok(bundle) => outcome(
                &env.run("site", &bundled_path(rel), &bundle.code, json!({}))
                    .await,
            ),
            Err(e) => json!({ "buildError": e.message }),
        };
        let same = record || expected.get(rel) == Some(&got);
        table.push(format!(
            "| {rel} | {} | {ms:.0} | {} | {} |",
            r.as_ref().map_or("-".into(), |b| format!(
                "{:.1}",
                b.code.len() as f64 / 1024.0
            )),
            r.as_ref().map_or(0, |b| b.inputs.len()),
            if same { "as recorded" } else { "**DIFF**" },
        ));
        if !same {
            diffs.push(format!(
                "{rel}\n  recorded: {}\n  now:      {got}",
                expected.get(rel).unwrap_or(&Value::Null)
            ));
        } else if verbose {
            eprintln!("{rel}: {got}");
        }
        // Errors would be recorded like any result; the corpus entries are
        // all meant to run.
        let failure = got.get("error").or_else(|| got.get("buildError"));
        match (KNOWN_FAILURES.iter().find(|(r, _)| r == rel), failure) {
            (None, None) => {}
            (Some((_, want)), Some(e)) if e.to_string().contains(want) => {
                eprintln!("{rel}: known failure: {want}");
            }
            (Some((_, want)), _) => failed.push(format!(
                "{rel}: expected the known failure {want:?}, got {got}: update KNOWN_FAILURES"
            )),
            (None, Some(_)) => failed.push(format!("{rel}: {got}")),
        }
        results.insert(rel.clone(), got);
    }
    eprintln!("{}", table.join("\n"));
    if record {
        let text = serde_json::to_string_pretty(&results).unwrap() + "\n";
        std::fs::write(&expected_path, text).unwrap();
        eprintln!("recorded {}", expected_path.display());
    } else {
        let missing: Vec<&String> = expected
            .keys()
            .filter(|k| !results.contains_key(*k))
            .collect();
        assert!(
            missing.is_empty(),
            "expected.json lists entries that are gone: {missing:?}"
        );
    }
    assert!(diffs.is_empty(), "results differ:\n{}", diffs.join("\n"));
    assert!(failed.is_empty(), "entries failed:\n{}", failed.join("\n"));
}
