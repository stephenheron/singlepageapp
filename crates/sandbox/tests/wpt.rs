//! web-platform-tests for the runtime's own web APIs: every `*.any.js` test in
//! `dom/events`, `dom/abort`, `fetch/api/headers`, `fetch/api/request`,
//! `fetch/api/response` and `html/webappapis/structured-clone`, run in the
//! real sandbox under WPT's own `testharness.js` (its shell environment).
//!
//! The files are vendored in `tests/wpt/` at the commit in `tests/wpt/COMMIT`
//! (`tests/wpt/update.sh` re-vendors them). `tests/wpt/expectations.json`
//! records, per file, the subtests that fail, or why the file is skipped. The
//! test fails on any difference: a subtest that newly fails is a regression,
//! and one that newly passes must be removed from the list so it stays
//! passing. `WPT_RECORD=1` rewrites the expectations (keeping the skips);
//! review the diff and update the counts in docs/sandbox-web-apis.md.
//! `WPT_VERBOSE=1` prints every failure's message.
//!
//! Each test file becomes one handler module that loads, as classic global
//! scripts, `testharness.js`, the helper scripts the test's `// META:
//! script=` lines name, then the test; its default export waits for the
//! harness to finish. Tests that never settle are ended by testharness's own
//! `timeout()` after `HARNESS_TIMEOUT_MS`. See [`prelude`] for the little the
//! harness adds to the global scope.
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::{Value, json};
use singlepage_sandbox::RunResult;

const HARNESS_TIMEOUT_MS: u64 = 10_000;
const DEADLINE_MS: u64 = 30_000;
const DIRS: &[&str] = &[
    "dom/events",
    "dom/abort",
    "fetch/api/headers",
    "fetch/api/request",
    "fetch/api/response",
    "html/webappapis/structured-clone",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wpt")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Every `*.any.js` under `DIRS`, as paths relative to the wpt root.
fn test_files() -> Vec<String> {
    let mut out = Vec::new();
    for d in DIRS {
        for e in std::fs::read_dir(root().join(d)).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name.ends_with(".any.js") {
                out.push(format!("{d}/{name}"));
            }
        }
    }
    out.sort();
    out
}

/// `// META: script=` paths of `test`, resolved against the wpt root.
fn meta_scripts(test: &str, src: &str) -> Vec<String> {
    let dir = Path::new(test).parent().unwrap();
    src.lines()
        .filter_map(|l| l.strip_prefix("// META: script="))
        .map(|s| {
            let s = s.trim();
            match s.strip_prefix('/') {
                Some(abs) => abs.to_owned(),
                None => normalize(&dir.join(s)),
            }
        })
        .collect()
}

fn normalize(p: &Path) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in p.components() {
        match c.as_os_str().to_str().unwrap() {
            "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// The stand-in for the test page's URL. Server code has no document base, so
/// the runtime's `Request` rejects relative URLs; tests write `new
/// Request("")` at load time, which would stop whole files. The harness
/// resolves a `Request` input that isn't a `Request` (as the standard does,
/// via its string form) against this base before construction
/// (a `Proxy`, so `Request.prototype`, `name` and `instanceof` are the
/// runtime's own) and exposes it as `location`. Nothing else is resolved.
const BASE: &str = "https://wpt.test/";

/// Runs before testharness.js. `GLOBAL` is what WPT's server-side `.any.js`
/// wrapper defines; the sandbox is closest to a worker (no document).
fn prelude(test: &str) -> String {
    format!(
        r#"
globalThis.self ??= globalThis;
globalThis.GLOBAL = {{ isWindow: () => false, isWorker: () => true, isShadowRealm: () => false }};
globalThis.location = new URL({base});
{{
  const base = location.href;
  globalThis.Request = new Proxy(Request, {{
    construct(target, args, newTarget) {{
      if (args.length && !(args[0] instanceof target)) args[0] = new URL(String(args[0]), base).href;
      return Reflect.construct(target, args, newTarget);
    }},
  }});
}}
const __wpt = {{ results: [], loadError: null }};
__wpt.finished = new Promise((resolve) => {{ __wpt.resolve = resolve; }});
// Each file runs as a classic script in the global scope, as a <script> tag
// would: sloppy mode, top-level declarations shared between files.
__wpt.load = (name, src) => {{
  try {{ (0, eval)(src); }} catch (e) {{ __wpt.loadError ??= `${{name}}: ${{e}}`; }}
}};
"#,
        base = Value::from(format!("{BASE}{test}"))
    )
}

// Names and messages can hold lone surrogates, which JSON can't carry: they
// are written as `\uXXXX` text.
const HOOKS: &str = r#"
const __wptText = (s) => s == null ? null : String(s).replace(/[\uD800-\uDFFF]/gu,
  (c) => "\\u" + c.charCodeAt(0).toString(16).toUpperCase());
add_result_callback((t) => {
  __wpt.results.push({ name: __wptText(t.name), status: t.status, message: __wptText(t.message) });
});
add_completion_callback((_tests, status) => {
  __wpt.resolve({ status: status.status, message: __wptText(status.message) });
});
"#;

fn module_source(test: &str) -> String {
    let src = read(test);
    let load = |name: &str, src: &str| {
        format!("__wpt.load({}, {});\n", Value::from(name), Value::from(src))
    };
    let mut out = prelude(test);
    out.push_str(&load(
        "resources/testharness.js",
        &read("resources/testharness.js"),
    ));
    out.push_str(HOOKS);
    for s in meta_scripts(test, &src) {
        out.push_str(&load(&s, &share_top_level(&read(&s))));
    }
    out.push_str(&load(test, &src));
    // All tests are registered, as WPT's worker wrapper for .any.js says.
    out.push_str("done();\n");
    out.push_str(&format!(
        r#"
export default async () => {{
  const timer = setTimeout(() => timeout(), {HARNESS_TIMEOUT_MS});
  const harness = await __wpt.finished;
  clearTimeout(timer);
  return {{ harness, loadError: __wpt.loadError, results: __wpt.results }};
}};
"#
    ));
    out
}

/// A helper script's top-level `const`/`let` declarations (the ones at column
/// 0) as `var`. On a page, `<script>`s share one global lexical scope, so a
/// test sees its helpers' `const`s; an indirect `eval` keeps them to itself.
/// `var` reaches the global object instead. Only helpers are rewritten; test
/// files run as written.
fn share_top_level(src: &str) -> String {
    src.lines()
        .map(|l| {
            for kw in ["const ", "let "] {
                if let Some(rest) = l.strip_prefix(kw) {
                    return format!("var {rest}\n");
                }
            }
            format!("{l}\n")
        })
        .collect()
}

/// testharness's `Test` status codes.
fn status_name(n: u64) -> &'static str {
    match n {
        0 => "PASS",
        1 => "FAIL",
        2 => "TIMEOUT",
        3 => "NOTRUN",
        4 => "PRECONDITION_FAILED",
        _ => "?",
    }
}

/// testharness's harness status codes.
fn harness_name(n: u64) -> &'static str {
    match n {
        0 => "OK",
        1 => "ERROR",
        2 => "TIMEOUT",
        3 => "PRECONDITION_FAILED",
        _ => "?",
    }
}

/// One file's outcome, in the shape `expectations.json` stores.
#[derive(Debug, PartialEq)]
struct Outcome {
    pass: usize,
    /// Failing subtest name -> its status (FAIL, TIMEOUT, ...).
    fail: BTreeMap<String, String>,
    /// Harness status other than OK, or a load error, as text; None if clean.
    harness: Option<String>,
}

impl Outcome {
    fn from_reply(v: &Value) -> Self {
        let mut pass = 0;
        let mut fail = BTreeMap::new();
        for r in v["results"].as_array().unwrap() {
            let status = r["status"].as_u64().unwrap();
            let name = r["name"].as_str().unwrap().to_owned();
            if status == 0 {
                pass += 1;
            } else {
                fail.insert(name, status_name(status).to_owned());
            }
        }
        let hs = harness_name(v["harness"]["status"].as_u64().unwrap());
        let harness = match (hs, v["loadError"].as_str()) {
            ("OK", None) => None,
            (_, Some(e)) => Some(format!("load error: {e}")),
            (s, None) => Some(match v["harness"]["message"].as_str() {
                Some(m) => format!("{s}: {m}"),
                None => s.to_owned(),
            }),
        };
        Self {
            pass,
            fail,
            harness,
        }
    }

    fn from_run(r: &RunResult) -> Self {
        match r {
            RunResult::Ok(r) => Self::from_reply(&serde_json::from_str(&r.json).unwrap()),
            other => Self {
                pass: 0,
                fail: BTreeMap::new(),
                harness: Some(format!(
                    "run failed: {}",
                    other.error_message().unwrap_or("?")
                )),
            },
        }
    }

    fn to_json(&self) -> Value {
        let mut o = json!({ "pass": self.pass, "fail": self.fail });
        if let Some(h) = &self.harness {
            o["harness"] = json!(h);
        }
        o
    }

    fn from_json(v: &Value) -> Self {
        Self {
            pass: v["pass"].as_u64().unwrap_or(0) as usize,
            fail: v["fail"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                        .collect()
                })
                .unwrap_or_default(),
            harness: v["harness"].as_str().map(str::to_owned),
        }
    }
}

fn diff(file: &str, want: &Outcome, got: &Outcome, out: &mut Vec<String>) {
    for (name, st) in &got.fail {
        match want.fail.get(name) {
            None => out.push(format!("{file}: newly {st}: {name}")),
            Some(w) if w != st => out.push(format!("{file}: {name}: {w} -> {st}")),
            _ => {}
        }
    }
    for name in want.fail.keys() {
        if !got.fail.contains_key(name) {
            out.push(format!(
                "{file}: now passes or is gone (remove it from expectations.json): {name}"
            ));
        }
    }
    if want.pass != got.pass {
        out.push(format!(
            "{file}: {} passing subtests, expected {}",
            got.pass, want.pass
        ));
    }
    if want.harness != got.harness {
        out.push(format!(
            "{file}: harness {:?}, expected {:?}",
            got.harness, want.harness
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn web_platform_tests() {
    let exp_path = root().join("expectations.json");
    let expected: Value = std::fs::read_to_string(&exp_path)
        .map(|s| serde_json::from_str(&s).unwrap())
        .unwrap_or_else(|_| json!({}));
    let record = std::env::var_os("WPT_RECORD").is_some();
    let verbose = std::env::var_os("WPT_VERBOSE").is_some();

    let env = Env::new();
    let files = test_files();
    let mut runnable = Vec::new();
    for f in &files {
        if expected[f]["skip"].is_string() {
            continue;
        }
        let rel = format!("server/{}", f.replace('/', "__"));
        env.write(&rel, &module_source(f));
        runnable.push((f.clone(), rel));
    }
    let runs = join_all(runnable.iter().map(|(f, rel)| {
        let env = &env;
        async move {
            let t0 = std::time::Instant::now();
            let r = env.run(rel, Value::Null, DEADLINE_MS).await;
            if verbose {
                eprintln!("{f}: ran in {} ms", t0.elapsed().as_millis());
            }
            r
        }
    }))
    .await;

    let mut new_exp = serde_json::Map::new();
    let mut problems = Vec::new();
    let (mut total_pass, mut total_fail) = (0, 0);
    let mut by_file: BTreeMap<String, Outcome> = BTreeMap::new();
    for ((f, _), r) in runnable.iter().zip(&runs) {
        let got = Outcome::from_run(r);
        if verbose && let RunResult::Ok(reply) = r {
            let v: Value = serde_json::from_str(&reply.json).unwrap();
            for t in v["results"].as_array().unwrap() {
                if t["status"] != 0 {
                    eprintln!("{f}: {}: {}", t["name"], t["message"]);
                }
            }
        }
        total_pass += got.pass;
        total_fail += got.fail.len();
        by_file.insert(f.clone(), got);
    }
    for f in &files {
        if let Some(reason) = expected[f]["skip"].as_str() {
            new_exp.insert(f.clone(), json!({ "skip": reason }));
            continue;
        }
        let got = &by_file[f];
        new_exp.insert(f.clone(), got.to_json());
        match expected.get(f) {
            Some(want) => diff(f, &Outcome::from_json(want), got, &mut problems),
            None => problems.push(format!("{f}: not in expectations.json")),
        }
    }
    for f in expected.as_object().into_iter().flat_map(|m| m.keys()) {
        if !files.contains(f) {
            problems.push(format!("{f}: in expectations.json but not vendored"));
        }
    }

    // Per-directory counts, for docs/sandbox-web-apis.md.
    eprintln!(
        "wpt {}: {total_pass} passing, {total_fail} failing subtests",
        read("COMMIT").trim()
    );
    for d in DIRS {
        let (mut p, mut n, mut files_run, mut skipped) = (0, 0, 0, 0);
        for f in files.iter().filter(|f| f.starts_with(&format!("{d}/"))) {
            match by_file.get(f) {
                Some(o) => {
                    p += o.pass;
                    n += o.fail.len();
                    files_run += 1;
                }
                None => skipped += 1,
            }
        }
        eprintln!(
            "  {d}: {p} of {} subtests pass ({files_run} files run, {skipped} skipped)",
            p + n
        );
    }

    if record {
        let mut s = serde_json::to_string_pretty(&Value::Object(new_exp)).unwrap();
        s.push('\n');
        std::fs::write(&exp_path, s).unwrap();
        eprintln!("rewrote {}", exp_path.display());
        return;
    }
    assert!(
        problems.is_empty(),
        "web-platform-tests differ from tests/wpt/expectations.json \
         (WPT_RECORD=1 rewrites it):\n{}",
        problems.join("\n")
    );
}
