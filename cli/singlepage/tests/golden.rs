//! Byte-identity with the Bun CLI: replays tests/fixtures/scenarios.json
//! against the Rust binary and compares with the goldens the Bun CLI produced
//! (tests/fixtures/regen.ts): exit code, stdout, stderr, every project file
//! afterwards, and every request made to the stub API.

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::stub::{Stub, StubRoute};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn list_files(root: &Path, rel: &str, out: &mut BTreeMap<String, String>) {
    let mut names: Vec<_> = std::fs::read_dir(root.join(rel))
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let r = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let p = root.join(&r);
        if p.is_dir() {
            list_files(root, &r, out);
        } else {
            out.insert(
                r,
                String::from_utf8_lossy(&std::fs::read(p).expect("read")).into_owned(),
            );
        }
    }
}

fn run(stub: &Stub, s: &Value) -> Value {
    let port = stub.port().to_string();
    let denorm = |t: &str| t.replace("127.0.0.1:PORT", &format!("127.0.0.1:{port}"));
    let norm = |t: &str| t.replace(&format!("127.0.0.1:{port}"), "127.0.0.1:PORT");

    let tmp = tempfile::tempdir().expect("tempdir");
    let project = tmp.path().join(s["dir"].as_str().unwrap_or("proj"));
    std::fs::create_dir_all(&project).expect("mkdir");
    if let Some(files) = s["files"].as_object() {
        for (rel, text) in files {
            let p = project.join(rel);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, denorm(text.as_str().expect("text"))).expect("write");
        }
    }
    let routes: Vec<StubRoute> = s["routes"]
        .as_array()
        .map(|a| a.iter().map(StubRoute::from_json).collect())
        .unwrap_or_default();
    stub.reset(routes);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_singlepage"));
    cmd.args(
        s["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|a| a.as_str().expect("arg")),
    )
    .current_dir(&project)
    .env_clear()
    .env("PATH", std::env::var("PATH").unwrap_or_default())
    .env("HOME", tmp.path())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if let Some(env) = s["env"].as_object() {
        for (k, v) in env {
            cmd.env(k, v.as_str().expect("env value"));
        }
    }
    let mut child = cmd.spawn().expect("spawn singlepage");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(denorm(s["stdin"].as_str().unwrap_or("")).as_bytes())
        .expect("stdin");
    drop(stdin);

    let watch = s["watch"].as_bool().unwrap_or(false);
    let mut stdout_text = String::new();
    if watch {
        let mut out = std::io::BufReader::new(child.stdout.take().expect("stdout"));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut line = String::new();
            let n = out.read_line(&mut line).expect("read stdout");
            stdout_text.push_str(&line);
            if n == 0 || line.contains("Ctrl-C to stop.") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watch never got ready: {stdout_text}"
            );
        }
        support::sigint(child.id());
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).expect("read stdout");
        stdout_text.push_str(&rest);
    }
    let output = child.wait_with_output().expect("wait");
    stdout_text.push_str(&String::from_utf8_lossy(&output.stdout));
    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if s["stderr"] == "first-line" {
        stderr = stderr.split('\n').next().unwrap_or("").to_string();
    }
    let mut files = BTreeMap::new();
    list_files(&project, "", &mut files);
    let files: BTreeMap<String, String> = files.into_iter().map(|(k, v)| (k, norm(&v))).collect();

    let mut requests: Vec<Value> = stub
        .take()
        .into_iter()
        .map(|r| {
            let is_file = r.path.split('?').next().unwrap_or("").ends_with("/files");
            let mut body = String::from_utf8_lossy(&r.body).into_owned();
            if is_file && body.starts_with("// Bundled by singlepage from ") {
                body = body.lines().next().unwrap_or("").to_string();
            }
            let mut v = json!({
                "method": r.method,
                "path": r.path,
                "authorization": r.header("authorization"),
                "body": norm(&body),
            });
            if !is_file {
                v["contentType"] = json!(r.header("content-type"));
            }
            v
        })
        .collect();

    let mut golden = json!({ "exit": output.status.code() });
    if watch {
        let mut lines: Vec<String> = norm(&stdout_text).split('\n').map(String::from).collect();
        lines.sort();
        let mut elines: Vec<String> = norm(&stderr).split('\n').map(String::from).collect();
        elines.sort();
        golden["stdoutLines"] = json!(lines);
        golden["stderrLines"] = json!(elines);
        requests.sort_by_key(|r| format!("{}{}", r["method"], r["path"]));
    } else {
        golden["stdout"] = json!(norm(&stdout_text));
        golden["stderr"] = json!(norm(&stderr));
    }
    golden["files"] = json!(files);
    golden["requests"] = json!(requests);
    golden
}

/// Explain the first difference between two JSON values.
fn diff(path: &str, want: &Value, got: &Value, out: &mut Vec<String>) {
    match (want, got) {
        (Value::Object(w), Value::Object(g)) => {
            for k in w.keys().chain(g.keys().filter(|k| !w.contains_key(*k))) {
                diff(
                    &format!("{path}.{k}"),
                    w.get(k).unwrap_or(&Value::Null),
                    g.get(k).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(w), Value::Array(g)) if w.len() == g.len() => {
            for (i, (a, b)) in w.iter().zip(g).enumerate() {
                diff(&format!("{path}[{i}]"), a, b, out);
            }
        }
        _ if want != got => out.push(format!("{path}:\n    bun:  {want}\n    rust: {got}")),
        _ => {}
    }
}

#[test]
fn rust_cli_matches_bun_goldens() {
    let scenarios: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(format!("{FIXTURES}/scenarios.json")).expect("scenarios"),
    )
    .expect("scenarios json");
    let only = std::env::var("GOLDEN_ONLY").ok();
    let stub = Stub::start();
    let mut failures = Vec::new();
    for s in &scenarios {
        let name = s["name"].as_str().expect("name");
        if only
            .as_deref()
            .is_some_and(|o| !o.split(',').any(|n| n == name))
        {
            continue;
        }
        let want: Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{FIXTURES}/golden/{name}.json"))
                .unwrap_or_else(|_| panic!("missing golden for {name}; run regen.ts")),
        )
        .expect("golden json");
        let got = run(&stub, s);
        let mut d = Vec::new();
        diff(name, &want, &got, &mut d);
        failures.extend(d);
    }
    assert!(
        failures.is_empty(),
        "differences from the Bun CLI:\n{}",
        failures.join("\n")
    );
}
