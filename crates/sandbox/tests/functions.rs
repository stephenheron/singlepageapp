//! The sandbox-level scenarios of conformance/fn.test.ts and
//! conformance/limits.test.ts: return values (as the JSON the server turns into
//! a response), errors and their messages, ctx, console logging, module
//! imports, reloads, concurrency, memory/stack limits and the per-handler cap.
//! HTTP-only details (status mapping, headers, the body cap) are the server's.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};
use singlepage_sandbox::{LogLine, RunOptions, RunResult};

fn err(msg: &str) -> RunResult {
    RunResult::Error(msg.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn return_shapes_are_the_json_of_the_value() {
    let env = Env::new();
    let files: &[(&str, &str, Value)] = &[
        (
            "json",
            "export default (req, ctx) => ctx.json({ a: 1 });",
            json!({ "headers": [["content-type", "application/json"]], "body": "{\"a\":1}" }),
        ),
        (
            "json-ct",
            r#"export default (req, ctx) => ctx.json({ ok: 1 }, { status: 418, headers: { "Content-Type": "application/vnd.x+json" } });"#,
            json!({ "status": 418, "headers": [["content-type", "application/vnd.x+json"]], "body": "{\"ok\":1}" }),
        ),
        (
            "text",
            r#"export default (req, ctx) => ctx.text("hi");"#,
            json!({ "headers": [["content-type", "text/plain; charset=utf-8"]], "body": "hi" }),
        ),
        (
            "text-obj",
            r#"export default (req, ctx) => ctx.text({ not: "a string" });"#,
            json!({ "headers": [["content-type", "text/plain; charset=utf-8"]], "body": "{\"not\":\"a string\"}" }),
        ),
        (
            "html",
            r#"export default (req, ctx) => ctx.html("<p>x</p>", { status: 202 });"#,
            json!({ "status": 202, "headers": [["content-type", "text/html; charset=utf-8"]], "body": "<p>x</p>" }),
        ),
        (
            "object",
            r#"export default () => ({ a: [1, "two"] });"#,
            json!({ "a": [1, "two"] }),
        ),
        ("string", r#"export default () => "hello";"#, json!("hello")),
        ("number", "export default () => 42;", json!(42)),
        ("bool", "export default () => false;", json!(false)),
        ("nul", "export default () => null;", Value::Null),
        ("undef", "export default () => undefined;", Value::Null),
        (
            "async",
            "export default async () => { await new Promise((r) => setTimeout(r, 5)); return { late: true }; };",
            json!({ "late": true }),
        ),
        (
            "descriptor-undef",
            "export default () => ({ status: 202, body: undefined });",
            json!({ "status": 202, "body": null }),
        ),
        (
            "headers-object",
            r#"export default () => { const h = new Headers({ "x-a": "1" }); h.append("Set-Cookie", "a=1"); h.append("set-cookie", "b=2"); return { headers: h, body: "c" }; };"#,
            json!({ "headers": [["set-cookie", "a=1"], ["set-cookie", "b=2"], ["x-a", "1"]], "body": "c" }),
        ),
        (
            "json-cookies",
            r#"export default (req, ctx) => ctx.json(1, { headers: [["set-cookie", "a=1"], ["set-cookie", "b=2"]] });"#,
            json!({ "headers": [["content-type", "application/json"], ["set-cookie", "a=1"], ["set-cookie", "b=2"]], "body": "1" }),
        ),
        (
            "status-999",
            r#"export default () => ({ status: 999, body: "x" });"#,
            json!({ "status": 999, "body": "x" }),
        ),
        (
            "redirect",
            r#"export default (req, ctx) => ctx.redirect("/posts/");"#,
            json!({ "status": 302, "headers": [["location", "/posts/"]], "body": null }),
        ),
        (
            "redirect-status",
            r#"export default (req, ctx) => ctx.redirect(new URL("https://example.com/a"), 308);"#,
            json!({ "status": 308, "headers": [["location", "https://example.com/a"]], "body": null }),
        ),
        (
            "redirect-bad-status",
            r#"export default (req, ctx) => { try { ctx.redirect("/x", 200); } catch (e) { return String(e); } };"#,
            json!("RangeError: ctx.redirect: the status must be 301, 302, 303, 307 or 308"),
        ),
        // { status, headers } and nothing else is a response without a body;
        // any other object without `body` is data.
        (
            "bodyless",
            r#"export default () => ({ status: 302, headers: { location: "/x" } });"#,
            json!({ "status": 302, "headers": { "location": "/x" }, "body": null }),
        ),
        (
            "status-only",
            "export default () => ({ status: 202 });",
            json!({ "status": 202 }),
        ),
        (
            "status-headers-more",
            r#"export default () => ({ status: 1, headers: 2, more: 3 });"#,
            json!({ "status": 1, "headers": 2, "more": 3 }),
        ),
    ];
    for (name, src, want) in files {
        env.write(&format!("server/ret/{name}.js"), src);
        assert_eq!(
            &env.ok(&format!("server/ret/{name}.js"), json!({})).await,
            want,
            "{name}"
        );
    }
    // Binary bodies (a Response's, or bytes in a descriptor) are handed over
    // exactly, beside the JSON, whose `body` is then null.
    let binary: &[(&str, &str, Value, Option<&[u8]>)] = &[
        (
            "response-bytes",
            "export default () => new Response(new Uint8Array([0, 255, 128, 104, 105]));",
            json!({ "status": 200, "headers": [], "body": null }),
            Some(&[0, 255, 128, 104, 105]),
        ),
        (
            "response-cookies",
            r#"export default () => { const h = new Headers(); h.append("set-cookie", "a=1"); h.append("set-cookie", "b=2"); return new Response("cé", { headers: h }); };"#,
            json!({ "status": 200, "headers": [["content-type", "text/plain;charset=UTF-8"], ["set-cookie", "a=1"], ["set-cookie", "b=2"]], "body": null }),
            Some("c\u{e9}".as_bytes()),
        ),
        (
            "response-empty",
            "export default () => new Response(null, { status: 204 });",
            json!({ "status": 204, "headers": [], "body": null }),
            None,
        ),
        (
            "descriptor-u8",
            r#"export default () => ({ status: 201, headers: { "content-type": "image/png" }, body: new Uint8Array([137, 80, 78, 71]) });"#,
            json!({ "status": 201, "headers": { "content-type": "image/png" }, "body": null }),
            Some(&[137, 80, 78, 71]),
        ),
        (
            "descriptor-arraybuffer",
            "export default () => ({ body: new Uint8Array([1, 2, 3]).buffer });",
            json!({ "body": null }),
            Some(&[1, 2, 3]),
        ),
        (
            "descriptor-view",
            "export default () => ({ body: new DataView(new Uint8Array([9, 8, 7, 6]).buffer, 1, 2) });",
            json!({ "body": null }),
            Some(&[8, 7]),
        ),
        (
            "descriptor-subarray",
            "export default () => ({ body: new Uint16Array([0x0201, 0x0403]).subarray(1) });",
            json!({ "body": null }),
            Some(&[3, 4]),
        ),
    ];
    for (name, src, want, bytes) in binary {
        let rel = format!("server/ret/{name}.js");
        env.write(&rel, src);
        let r = match env.run(&rel, json!({}), 2000).await {
            RunResult::Ok(r) => r,
            other => panic!("{name}: {other:?}"),
        };
        let got: Value = serde_json::from_str(&r.json).unwrap();
        assert_eq!(&got, want, "{name}");
        assert_eq!(r.body.as_deref(), *bytes, "{name}");
    }

    // Raw text: key order follows the handler's object (header emission order).
    env.write("server/ret/order.js", r#"export default () => ({ status: 203, headers: { "x-b": "2", "cache-control": "max-age=60" }, body: "raw" });"#);
    assert_eq!(
        env.run("server/ret/order.js", json!({}), 2000).await,
        RunResult::Ok(
            r#"{"status":203,"headers":{"x-b":"2","cache-control":"max-age=60"},"body":"raw"}"#
                .into()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn thrown_errors_report_their_message() {
    let env = Env::new();
    let cases = [
        (
            "throw",
            r#"export default () => { throw new Error("boom"); };"#,
            "boom",
        ),
        (
            "throw-type",
            r#"export default () => { throw new TypeError("bad type"); };"#,
            "bad type",
        ),
        (
            "throw-string",
            r#"export default () => { throw "just a string"; };"#,
            "just a string",
        ),
        (
            "reject",
            r#"export default async () => { await null; throw new Error("async boom"); };"#,
            "async boom",
        ),
        (
            "top-throw",
            r#"throw new Error("at load"); export default () => 1;"#,
            "at load",
        ),
        (
            "no-default",
            "export const x = 1;",
            "server/err/no-default.js must `export default` a function",
        ),
        (
            "not-fn",
            "export default 42;",
            "server/err/not-fn.js must `export default` a function",
        ),
        // Thrown values without a message are stringified.
        (
            "obj",
            "export default () => { throw { a: 1 }; };",
            "[object Object]",
        ),
        ("null", "export default () => { throw null; };", "null"),
        ("num", "export default () => { throw 42; };", "42"),
        (
            "named",
            r#"export default () => { const e = new Error("x"); e.name = "Custom"; throw e; };"#,
            "x",
        ),
        ("empty", "export default () => { throw new Error(); };", ""),
        (
            "fn",
            "export default () => () => 1;",
            "the handler returned a value JSON can't represent (a function or a symbol)",
        ),
        ("bad-input", "export default () => 1;", ""),
    ];
    for (name, src, msg) in cases {
        env.write(&format!("server/err/{name}.js"), src);
        if name == "bad-input" {
            continue;
        }
        assert_eq!(
            env.err(&format!("server/err/{name}.js")).await,
            err(msg),
            "{name}"
        );
    }
    // A syntax error reports the engine's message and where it is.
    env.write(
        "server/err/syntax.js",
        "export default () => {\n  let x = ;\n};",
    );
    assert_eq!(
        env.err("server/err/syntax.js").await,
        err("unexpected token in expression: ';' at server/err/syntax.js:2:11")
    );
    // Input that isn't JSON fails in the driver's JSON.parse.
    let r = env
        .sb
        .run_module(
            SITE,
            "server/err/bad-input.js",
            "{nope",
            RunOptions::new(Duration::from_secs(2)),
        )
        .await;
    assert!(matches!(r, RunResult::Error(_)), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stack_overflow_is_reported_and_the_handler_recovers() {
    let env = Env::new();
    env.write(
        "server/stack.js",
        "function f(n) { return f(n + 1) + 1; } export default () => f(0);",
    );
    // QuickJS compiled at -O0 (a debug build) needs ~9x the stack per call.
    let depth = if cfg!(debug_assertions) { 300 } else { 3000 };
    env.write("server/ok.js", &format!("function f(n) {{ return n === 0 ? 0 : f(n - 1) + 1; }} export default () => f({depth});"));
    assert_eq!(env.err("server/stack.js").await, err("stack overflow"));
    assert_eq!(env.err("server/stack.js").await, err("stack overflow"));
    assert_eq!(env.ok("server/ok.js", json!({})).await, depth);
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_limit_out_of_memory_and_recovery() {
    let env = Env::new();
    env.write(
        "server/oom.js",
        r#"export default (req) => {
          if (req.query.small) return "small ok";
          const a = []; for (;;) a.push(new Array(100000).fill(1));
        };"#,
    );
    env.write("server/alloc.js", "export default () => { const a = new Uint8Array(32 * 1024 * 1024); a[a.length - 1] = 7; return a[a.length - 1]; };");
    env.write(
        "server/alloc-big.js",
        "export default () => { const a = new Uint8Array(80 * 1024 * 1024); return a.length; };",
    );
    assert_eq!(
        env.run("server/oom.js", json!({ "query": {} }), 20_000)
            .await,
        err("out of memory")
    );
    assert_eq!(
        env.ok("server/oom.js", json!({ "query": { "small": 1 } }))
            .await,
        "small ok"
    );
    assert_eq!(env.ok("server/alloc.js", json!({})).await, 7);
    assert_eq!(env.err("server/alloc-big.js").await, err("out of memory"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_body_arrives_as_bytes_and_text() {
    let env = Env::new();
    env.write(
        "server/body.js",
        // Wrapped, so the result is never a { body } descriptor.
        "export default (req) => ({ r: { keys: Object.keys(req), body: req.body, bytes: req.bytes && [...req.bytes], isU8: req.bytes instanceof Uint8Array } });",
    );
    let run = |body: Option<Vec<u8>>| {
        let mut opts = RunOptions::new(Duration::from_secs(2));
        opts.body = body;
        env.run_opts("server/body.js", json!({ "method": "POST" }), opts)
    };
    let RunResult::Ok(r) = run(Some(b"\xEF\xBB\xBFhi\xff".to_vec())).await else {
        panic!("call failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&r.json).unwrap(),
        json!({ "r": { "keys": ["method", "body", "bytes"], "body": "hi\u{fffd}", "bytes": [0xef, 0xbb, 0xbf, b'h', b'i', 0xff], "isU8": true } })
    );
    // An empty body; and none at all (cron), which leaves the input alone.
    let RunResult::Ok(r) = run(Some(Vec::new())).await else {
        panic!("call failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&r.json).unwrap(),
        json!({ "r": { "keys": ["method", "body", "bytes"], "body": "", "bytes": [], "isU8": true } })
    );
    let RunResult::Ok(r) = run(None).await else {
        panic!("call failed");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&r.json).unwrap(),
        json!({ "r": { "keys": ["method"], "isU8": false } })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_exposes_the_documented_keys() {
    let env = Env::new();
    env.write("server/keys.js", "export default (req, ctx) => ({ keys: Object.keys(ctx).sort(), fetchSame: ctx.fetch === fetch, consoleSame: ctx.console === console });");
    assert_eq!(
        env.ok("server/keys.js", json!({})).await,
        json!({ "keys": ["console", "env", "fetch", "files", "html", "json", "kv", "redirect", "sql", "text", "user"], "fetchSame": true, "consoleSame": true })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_env_from_env_file_and_mutation() {
    let env = Env::new();
    env.write(
        "server/env.js",
        "export default (req, ctx) => ({ env: ctx.env, frozen: Object.isFrozen(ctx.env) });",
    );
    assert_eq!(
        env.ok("server/env.js", json!({})).await,
        json!({ "env": {}, "frozen": true })
    );
    env.write(".env", "API_KEY=first\nQUOTED=\"a b\"\n");
    assert_eq!(
        env.ok("server/env.js", json!({})).await["env"],
        json!({ "API_KEY": "first", "QUOTED": "a b" })
    );
    std::fs::remove_file(env.path(SITE, ".env")).unwrap();
    assert_eq!(env.ok("server/env.js", json!({})).await["env"], json!({}));

    env.write(".env", "A=1\n");
    env.write("server/mutate.js", r#"export default (req, ctx) => { try { ctx.env.A = "x"; ctx.env.B = "y"; } catch (e) {} return ctx.env; };"#);
    assert_eq!(
        env.ok("server/mutate.js", json!({})).await,
        json!({ "A": "1" })
    );
    assert_eq!(
        env.ok("server/mutate.js", json!({})).await,
        json!({ "A": "1" })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_kv_get_set_remove_keys() {
    let env = Env::new();
    env.write(
        "server/kv.js",
        r#"export default (req, ctx) => {
        ctx.kv.set("n", 1);
        ctx.kv.set("obj", { a: [1] });
        ctx.kv.set("undef", undefined);
        ctx.kv.set("p", "secret", { class: "private" });
        ctx.user.kv.set("mine", true);
        const before = ctx.kv.keys();
        const got = [ctx.kv.get("n"), ctx.kv.get("obj"), ctx.kv.get("undef"), ctx.kv.get("missing"), ctx.kv.get("p")];
        ctx.kv.remove("n");
        return { before, got, after: ctx.kv.keys().filter((k) => !k.startsWith("user:")), user: ctx.user.kv.keys() };
      };"#,
    );
    let mut opts = RunOptions::new(Duration::from_secs(2));
    opts.user = Some("abc".into());
    let v = json(&env.run_opts("server/kv.js", json!({}), opts).await);
    assert_eq!(
        v["before"],
        json!(["n", "obj", "p", "undef", "user:abc:mine"])
    );
    assert_eq!(v["got"], json!([1, { "a": [1] }, null, null, "secret"]));
    assert_eq!(v["after"], json!(["obj", "p", "undef"]));
    assert_eq!(v["user"], json!(["mine"]));
    assert_eq!(env.host.kv_entry(SITE, "obj").unwrap().0, r#"{"a":[1]}"#);
    assert_eq!(env.host.kv_entry(SITE, "undef").unwrap().0, "null");
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_kv_errors_surface_as_thrown_errors() {
    let env = Env::new();
    // A raw (non-JSON) value written by a client: ctx.kv.get's JSON.parse throws.
    use singlepage_sandbox::SandboxHost;
    env.host.kv_set(SITE, "raw", "not json", None).unwrap();
    env.write(
        "server/get.js",
        r#"export default (req, ctx) => ctx.kv.get("raw");"#,
    );
    assert!(matches!(
        env.err("server/get.js").await,
        RunResult::Error(_)
    ));

    // Quota and class errors are thrown with the host's message, and catchable.
    env.host.set_max_keys(Some(1));
    env.write(
        "server/quota.js",
        r#"export default (req, ctx) => {
          const out = [];
          for (const f of [() => ctx.kv.set("q1", 1), () => ctx.kv.set("q2", 2), () => ctx.kv.set("q1", 3, { class: "bogus" }), () => ctx.kv.setClass("q1", "nope")]) {
            try { f(); out.push("ok"); } catch (e) { out.push(e.constructor.name + ": " + e.message); }
          }
          return out;
        };"#,
    );
    assert_eq!(
        env.ok("server/quota.js", json!({})).await,
        json!([
            "Error: site key limit exceeded (1 keys)",
            "Error: site key limit exceeded (1 keys)",
            "Error: invalid kv class: bogus",
            "Error: invalid kv class: nope"
        ])
    );
    env.host.set_max_keys(None);
    env.write(
        "server/quota-uncaught.js",
        r#"export default (req, ctx) => { ctx.kv.set("q3", 1); return 1; };"#,
    );
    env.host.set_max_keys(Some(1));
    assert_eq!(
        env.err("server/quota-uncaught.js").await,
        err("site key limit exceeded (1 keys)")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_sql_marshals_parameters_and_rows() {
    use singlepage_sandbox::{SqlCall, SqlParams, SqlStatement, SqlValue};
    let env = Env::new();
    // MemoryHost echoes each statement as one row: `sql`, then its parameters.
    let v = env
        .js(
            "",
            r#"
        const bytes = ctx.sql.get("b", new Uint8Array([1, 2, 255]));
        return {
          spread: ctx.sql.all("a", 1, 2.5, "s", null, undefined, true, 2 ** 52, 12n),
          list: ctx.sql.get("l", [7, 8]),
          named: ctx.sql.get("n", { id: 3, __proto__x: "p" }),
          bytes: [bytes.sql, Array.from(bytes["0"]), bytes["0"] instanceof Uint8Array],
          big: typeof ctx.sql.get("g", 2n ** 62n)["0"],
          run: ctx.sql.run("r"),
          batch: ctx.sql.batch(["x", ["y", 1], ["z", { a: 2 }]]),
          exec: ctx.sql.exec("CREATE TABLE t (x)"),
        };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
          "spread": [{ "sql": "a", "0": 1, "1": 2.5, "2": "s", "3": null, "4": null, "5": 1, "6": 4_503_599_627_370_496u64, "7": 12 }],
          "list": { "sql": "l", "0": 7, "1": 8 },
          "named": { "sql": "n", "id": 3, "__proto__x": "p" },
          "bytes": ["b", [1, 2, 255], true],
          "big": "bigint",
          "run": { "changes": 1, "lastInsertRowid": 0 },
          "batch": [
            { "rows": [{ "sql": "x" }], "changes": 1, "lastInsertRowid": 0 },
            { "rows": [{ "sql": "y", "0": 1 }], "changes": 1, "lastInsertRowid": 1 },
            { "rows": [{ "sql": "z", "a": 2 }], "changes": 1, "lastInsertRowid": 2 }
          ]
        })
    );
    let calls = env.host.sql_calls();
    let st = |sql: &str, params: SqlParams, first| {
        SqlCall::Run(vec![SqlStatement {
            sql: sql.to_owned(),
            params,
            first_row_only: first,
        }])
    };
    assert_eq!(
        calls[1],
        st(
            "a",
            SqlParams::Positional(vec![
                SqlValue::Integer(1),
                SqlValue::Real(2.5),
                SqlValue::Text("s".into()),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Integer(1),
                SqlValue::Integer(1 << 52),
                SqlValue::Integer(12),
            ]),
            false
        )
    );
    assert_eq!(
        calls[0],
        st(
            "b",
            SqlParams::Positional(vec![SqlValue::Blob(vec![1, 2, 255])]),
            true
        )
    );
    assert_eq!(
        calls[3],
        st(
            "n",
            SqlParams::Named(vec![
                ("id".into(), SqlValue::Integer(3)),
                ("__proto__x".into(), SqlValue::Text("p".into()))
            ]),
            true
        )
    );
    assert_eq!(
        calls.last(),
        Some(&SqlCall::Exec("CREATE TABLE t (x)".into()))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_sql_rejects_values_it_cannot_store_and_throws_host_errors() {
    let env = Env::new();
    let v = env
        .js(
            "",
            r#"
        const out = [];
        for (const f of [
          () => ctx.sql.all("a", { nested: { x: 1 } }),
          () => ctx.sql.all("a", new Date(0)),
          () => ctx.sql.all("a", [[1]]),
          () => ctx.sql.all("a", 2n ** 64n),
          () => ctx.sql.all("a", new ArrayBuffer(2)),
          () => ctx.sql.all(42),
          () => ctx.sql.batch("SELECT 1"),
          () => ctx.sql.batch([{ sql: "x" }]),
          () => ctx.sql.run("fail: no such table: t"),
          () => ctx.sql.exec("fail: near \"x\": syntax error"),
        ]) {
          try { f(); out.push("ok"); } catch (e) { out.push(e.constructor.name + ": " + e.message); }
        }
        return out;"#,
        )
        .await;
    let kinds = "must be null, a boolean, a number, a BigInt, a string or a Uint8Array (JSON.stringify objects)";
    assert_eq!(
        v,
        json!([
            format!("TypeError: sql parameter nested {kinds}"),
            format!("TypeError: sql parameter 1 {kinds}"),
            format!("TypeError: sql parameter 1 {kinds}"),
            "RangeError: sql parameter 1: BigInt out of the 64-bit range",
            format!("TypeError: sql parameter 1 {kinds}"),
            "TypeError: ctx.sql: the SQL must be a string",
            "TypeError: ctx.sql.batch takes an array of statements: [sql, ...params] or a string",
            "TypeError: ctx.sql.batch: each statement is [sql, ...params] or a string",
            "Error: no such table: t",
            "Error: near \"x\": syntax error"
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn console_output_is_logged_with_the_call_source() {
    let env = Env::new();
    env.write("server/log.js", r#"export default () => { console.log("persist me", 1); console.warn("w"); console.info({ a: 1 }); console.error("e"); console.log(undefined, null, () => 1, new TypeError("bad"), Symbol("s"), 2n); return 1; };"#);
    let mut opts = RunOptions::new(Duration::from_secs(2));
    opts.source = Some("server/log.js".into());
    assert_eq!(
        env.run_opts("server/log.js", json!({}), opts).await,
        RunResult::Ok("1".into())
    );
    let line = |level: &str, message: &str| LogLine {
        site: SITE.into(),
        source: "server/log.js".into(),
        level: level.into(),
        message: message.into(),
    };
    assert_eq!(
        env.host.logs(),
        vec![
            line("log", "persist me 1"),
            line("warn", "w"),
            line("log", r#"{"a":1}"#),
            line("error", "e"),
            line("log", "undefined null () => 1 TypeError: bad Symbol(s) 2"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_writes_at_most_500_log_lines() {
    let env = Env::new();
    env.write(
        "server/spam.js",
        r#"export default () => { for (let i = 0; i < 600; i++) console.log("line " + i); return 1; };"#,
    );
    for _ in 0..2 {
        assert_eq!(
            env.run("server/spam.js", json!({}), 5000).await,
            RunResult::Ok("1".into())
        );
    }
    // The limit is per call: the second call (same context) logs again.
    let logs = env.host.logs();
    assert_eq!(logs.len(), 2 * 501);
    for call in logs.chunks(501) {
        assert_eq!(call[0].message, "line 0");
        assert_eq!(call[499].message, "line 499");
        assert_eq!(call[500].level, "warn");
        assert!(
            call[500].message.starts_with("log limit reached"),
            "{}",
            call[500].message
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn module_imports_across_roots_and_rejections() {
    let env = Env::new();
    env.write(
        "server/lib/format.js",
        r#"export const format = (v) => "hello " + v;"#,
    );
    env.write(
        "server/lib/nested/deep.js",
        r#"import { format } from "../format.js"; export default (v) => format(v) + "!";"#,
    );
    env.write(
        "public/shared.js",
        r#"export const shared = "from public";"#,
    );
    env.write("cron/helper.js", r#"export const helper = "from cron";"#);
    env.write(
        "server/imports/ok.js",
        r#"import deep from "../lib/nested/deep.js";
       import { shared } from "../../public/shared.js";
       import { helper } from "../../cron/helper.js";
       export default (req) => ({ deep: deep(req.query.n), shared, helper });"#,
    );
    assert_eq!(
        env.ok("server/imports/ok.js", json!({ "query": { "n": "Ada" } }))
            .await,
        json!({ "deep": "hello Ada!", "shared": "from public", "helper": "from cron" })
    );

    let cases = [
        ("lodash", "only relative module imports are allowed: lodash"),
        (
            "node:fs",
            "only relative module imports are allowed: node:fs",
        ),
        (
            "/etc/passwd",
            "only relative module imports are allowed: /etc/passwd",
        ),
        (
            "https://example.com/x.js",
            "only relative module imports are allowed: https://example.com/x.js",
        ),
        (
            "../../../outside.js",
            "module path not allowed: ../../../outside.js",
        ),
        (
            "../../../../../etc/passwd",
            "module path not allowed: ../../../../../etc/passwd",
        ),
    ];
    for (i, (spec, msg)) in cases.iter().enumerate() {
        let rel = format!("server/imports/bad{i}.js");
        env.write(
            &rel,
            &format!("import x from {}; export default () => x;", json!(spec)),
        );
        assert_eq!(env.err(&rel).await, err(msg), "{spec}");
    }

    env.write(
        "server/imports/dyn-bad.js",
        r#"export default async () => { await import("lodash"); return 1; };"#,
    );
    assert_eq!(
        env.err("server/imports/dyn-bad.js").await,
        err("only relative module imports are allowed: lodash")
    );
    env.write(
        "server/imports/dyn-ok.js",
        r#"export default async () => (await import("../lib/format.js")).format("dyn");"#,
    );
    assert_eq!(
        env.ok("server/imports/dyn-ok.js", json!({})).await,
        "hello dyn"
    );

    env.write(
        "server/imports/missing.js",
        r#"import x from "./nope.js"; export default () => x;"#,
    );
    let r = env.err("server/imports/missing.js").await;
    assert!(
        matches!(&r, RunResult::Error(m) if m == "could not load module server/imports/nope.js: no such file"),
        "{r:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reloads_and_module_state() {
    let env = Env::new();
    env.write("server/reload.js", r#"export default () => "v1";"#);
    assert_eq!(env.ok("server/reload.js", json!({})).await, "v1");
    env.write("server/reload.js", r#"export default () => "v2";"#);
    assert_eq!(env.ok("server/reload.js", json!({})).await, "v2");

    env.write("server/counter.js", "let n = 0; export default () => ++n;");
    assert_eq!(env.ok("server/counter.js", json!({})).await, 1);
    assert_eq!(env.ok("server/counter.js", json!({})).await, 2);
    env.write(
        "server/counter.js",
        "let n = 100; export default () => ++n;",
    );
    assert_eq!(env.ok("server/counter.js", json!({})).await, 101);

    env.write("server/flaky.js", r#"export default () => "good";"#);
    assert_eq!(env.ok("server/flaky.js", json!({})).await, "good");
    env.write("server/flaky.js", "export default () => {");
    assert!(matches!(
        env.err("server/flaky.js").await,
        RunResult::Error(_)
    ));
    env.write("server/flaky.js", r#"export default () => "good again";"#);
    assert_eq!(env.ok("server/flaky.js", json!({})).await, "good again");

    // A missing script is NotFound; a script outside the site is refused.
    assert_eq!(
        env.run("server/nope.js", json!({}), 1000).await,
        RunResult::NotFound
    );
    assert_eq!(
        env.run("../../escape.js", json!({}), 1000).await,
        err("path not allowed")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_each_get_their_own_result_and_overlap() {
    let env = Env::new();
    env.write("server/concurrent.js", "export default async (req) => { await new Promise((r) => setTimeout(r, 20)); return { n: Number(req.query.n) }; };");
    let rs = join_all(
        (0..16).map(|i| env.run("server/concurrent.js", json!({ "query": { "n": i } }), 5000)),
    )
    .await;
    let mut ns: Vec<i64> = rs.iter().map(|r| json(r)["n"].as_i64().unwrap()).collect();
    ns.sort();
    assert_eq!(ns, (0..16).collect::<Vec<_>>());

    env.write(
        "server/overlap.js",
        "export default async () => { await new Promise((r) => setTimeout(r, 300)); return 1; };",
    );
    let t0 = Instant::now();
    let rs = join_all((0..4).map(|_| env.run("server/overlap.js", json!({}), 5000))).await;
    assert!(rs.iter().all(|r| matches!(r, RunResult::Ok(_))));
    assert!(
        t0.elapsed() < Duration::from_millis(1100),
        "{:?}",
        t0.elapsed()
    );
}

/// Calls hold their context until the test releases them, so the cap is
/// observed directly rather than inferred from timing: however slowly
/// contexts are built, exactly 8 calls start and the other 4 wait.
#[tokio::test(flavor = "multi_thread")]
async fn at_most_8_calls_to_one_handler_run_at_once() {
    use singlepage_sandbox::SandboxHost;
    let env = Env::new();
    env.write(
        "server/slot.js",
        r#"export default async (req, ctx) => {
        ctx.kv.set("started:" + req.query.n, true);
        while (!ctx.kv.get("release")) await new Promise((r) => setTimeout(r, 5));
        return Number(req.query.n);
      };"#,
    );
    let started = || {
        env.host
            .kv_keys(SITE)
            .unwrap()
            .iter()
            .filter(|k| k.starts_with("started:"))
            .count()
    };
    let calls = join_all(
        (0..12).map(|i| env.run("server/slot.js", json!({ "query": { "n": i } }), 30_000)),
    );
    let check = async {
        let t0 = Instant::now();
        while started() < 8 && t0.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Give any call over the cap time to start, then look again.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let seen = (
            started(),
            env.sb.pool_snapshot(SITE, "server/slot.js").unwrap().live,
        );
        env.host.kv_set(SITE, "release", "true", None).unwrap();
        seen
    };
    let (rs, seen) = tokio::join!(calls, check);
    assert_eq!(seen, (8, 8), "(calls started, live contexts) while held");
    let mut ns: Vec<i64> = rs.iter().map(|r| json(r).as_i64().unwrap()).collect();
    ns.sort();
    assert_eq!(ns, (0..12).collect::<Vec<_>>());
    assert_eq!(started(), 12);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cpu_bound_loop_is_interrupted_and_the_handler_recovers() {
    let env = Env::new();
    env.write(
        "server/spin.js",
        r#"export default (req) => { if (req.query.ok) return "ok"; for (;;) {} };"#,
    );
    let t0 = Instant::now();
    let r = env.run("server/spin.js", json!({ "query": {} }), 300).await;
    assert_eq!(r, RunResult::Timeout("interrupted".into()));
    let took = t0.elapsed();
    assert!(
        took >= Duration::from_millis(300) && took < Duration::from_millis(1500),
        "{took:?}"
    );
    assert_eq!(
        env.ok("server/spin.js", json!({ "query": { "ok": 1 } }))
            .await,
        "ok"
    );

    // try/catch can't swallow the interrupt, and a loop after an await is stopped
    // too. That loop runs as a promise job, whose interrupt leaves the call
    // pending, so it reports "deadline exceeded".
    env.write("server/spin2.js", "export default async () => { await null; try { for (;;) {} } catch (e) { return 'caught'; } };");
    assert_eq!(
        env.run("server/spin2.js", json!({}), 200).await,
        RunResult::Timeout("deadline exceeded".into())
    );
    env.write(
        "server/spin3.js",
        "export default () => { try { for (;;) {} } catch (e) { return 'caught'; } };",
    );
    assert_eq!(
        env.run("server/spin3.js", json!({}), 200).await,
        RunResult::Timeout("interrupted".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_source_runs_text_in_a_context_of_its_own_and_returns_its_logs() {
    let env = Env::new();
    env.write("server/lib.js", "export const twice = (n) => n * 2;");
    env.write("server/kept.js", "let n = 0; export default () => ++n;");
    let run = |src: &'static str, ms: u64| {
        let sb = env.sb.clone();
        async move {
            sb.run_source(
                SITE,
                "server/eval.js",
                src,
                "{}",
                RunOptions::new(Duration::from_millis(ms)),
            )
            .await
        }
    };
    let (r, logs) = run(
        r#"import { twice } from "./lib.js";
        export default async (input, ctx) => {
          console.log("hi", 1); console.warn("careful");
          await ctx.kv.set("k", 2);
          return { n: twice(ctx.kv.get("k")), user: ctx.user, input };
        };"#,
        2000,
    )
    .await;
    assert_eq!(json(&r), json!({ "n": 4, "user": null, "input": {} }));
    assert_eq!(
        logs,
        [
            ("log".to_owned(), "hi 1".to_owned()),
            ("warn".to_owned(), "careful".to_owned())
        ]
    );
    // Captured, not written to the host's logs.
    assert!(env.host.logs().is_empty());

    // Nothing is pooled: no pool is left, and module state never carries over.
    for _ in 0..2 {
        let (r, _) = run("let n = 0; export default () => ++n;", 2000).await;
        assert_eq!(r, RunResult::Ok("1".into()));
    }
    assert!(
        eventually(|| env.sb.stats().pools == 0 && env.sb.stats().live == 0).await,
        "{:?}",
        env.sb.stats()
    );

    // Errors and timeouts, with the lines logged before them.
    let (r, logs) = run(
        r#"export default () => { console.log("before"); throw new Error("nope"); };"#,
        2000,
    )
    .await;
    assert_eq!(r, err("nope"));
    assert_eq!(logs, [("log".to_owned(), "before".to_owned())]);
    let (r, _) = run("export default () => { for (;;) {} };", 200).await;
    assert!(r.is_timeout(), "{r:?}");
    let (r, _) = run("syntax error here", 2000).await;
    assert!(matches!(r, RunResult::Error(_)), "{r:?}");
    let (r, _) = run("export default 5;", 2000).await;
    assert!(
        matches!(&r, RunResult::Error(m) if m.contains("export default")),
        "{r:?}"
    );

    // A missing site has nothing to run in.
    let (r, _) = env
        .sb
        .run_source(
            "nosuch",
            "server/eval.js",
            "export default () => 1;",
            "{}",
            RunOptions::new(Duration::from_secs(1)),
        )
        .await;
    assert_eq!(r, RunResult::NotFound);
    // Real handlers are unaffected.
    assert_eq!(env.ok("server/kept.js", json!({})).await, json!(1));
    assert_eq!(env.ok("server/kept.js", json!({})).await, json!(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_files_round_trips_through_the_host() {
    let env = Env::new();
    let v = env
        .js(
            "",
            r#"
        const a = ctx.files.put("notes/a.txt", "héllo");
        const b = ctx.files.put("bin/b", new Uint8Array([1, 2, 3, 4]), { contentType: "application/x-b", public: true });
        const c = ctx.files.put("bin/c", new Uint16Array([1]).buffer);
        const got = ctx.files.get("notes/a.txt");
        const part = ctx.files.get("bin/b", { offset: 1, length: 2 });
        return {
          a: { ...a, modified: typeof a.modified },
          b: [b.size, b.contentType, b.public],
          c: c.size,
          text: new TextDecoder().decode(got.bytes),
          gotKey: got.key,
          part: [...part.bytes],
          missing: [ctx.files.get("nope"), ctx.files.head("nope"), ctx.files.delete("nope")],
          head: ctx.files.head("bin/b").public,
          list: ctx.files.list({ delimiter: "/" }),
          deleted: ctx.files.delete("bin/c"),
          after: ctx.files.list({ prefix: "bin/" }).objects.map((o) => o.key),
          url: ctx.files.url("a b/c?d#é"),
        };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "a": {
                "key": "notes/a.txt", "size": 6,
                "sha256": "3c48591d8d098a4538f5e013dfcf406e948eac4d3277b10bf614e295d6068179",
                "contentType": "text/plain; charset=utf-8", "public": false, "modified": "number"
            },
            "b": [4, "application/x-b", true],
            "c": 2,
            "text": "héllo",
            "gotKey": "notes/a.txt",
            "part": [2, 3],
            "missing": [null, null, false],
            "head": true,
            "list": { "objects": [], "prefixes": ["bin/", "notes/"], "next": null },
            "deleted": true,
            "after": ["bin/b"],
            "url": "/__files/a%20b/c%3Fd%23%C3%A9",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_files_checks_its_arguments() {
    let env = Env::new();
    let v = env
        .js(
            "",
            r#"
        ctx.files.put("k", "v");
        const out = [];
        for (const f of [
          () => ctx.files.put(1, "x"),
          () => ctx.files.put("", "x"),
          () => ctx.files.put("a\nb", "x"),
          () => ctx.files.put("x".repeat(1025), "x"),
          () => ctx.files.put("k", { not: "bytes" }),
          () => ctx.files.put("k", "x", { public: "yes" }),
          () => ctx.files.put("k", "x", { contentType: 5 }),
          () => ctx.files.put("k", new Uint8Array(16 * 1024 * 1024 + 1)),
          () => ctx.files.get("k", { length: 16 * 1024 * 1024 + 1 }),
          () => ctx.files.get("k", { offset: -1 }),
          () => ctx.files.get("k", { offset: 5 }),
          () => ctx.files.list({ limit: 0 }),
          () => ctx.files.setPublic("k", "yes"),
          () => ctx.files.setPublic("nope", true),
          () => ctx.files.put("k", "x", { ifNoneMatch: "*" }),
          () => ctx.files.copy("nope", "x"),
          () => ctx.files.response("k", { status: 99 }),
        ]) {
          try { f(); out.push("ok"); } catch (e) { out.push(e.constructor.name + ": " + e.message); }
        }
        return out;"#,
        )
        .await;
    assert_eq!(
        v,
        json!([
            "TypeError: ctx.files: the key must be a string",
            "RangeError: ctx.files: the key must not be empty",
            "RangeError: ctx.files: the key must not contain control characters",
            "RangeError: ctx.files: the key is at most 1024 bytes",
            "TypeError: ctx.files.put: data must be a Uint8Array, an ArrayBuffer or a string",
            "TypeError: ctx.files: public must be a boolean",
            "TypeError: ctx.files: contentType must be a string",
            "RangeError: ctx.files.put: at most 16777216 bytes per call (upload larger files with `singlepage files put`)",
            "RangeError: ctx.files.get: at most 16777216 bytes per call",
            "RangeError: ctx.files: offset must be a non-negative integer",
            "RangeError: offset past the end of the object",
            "RangeError: ctx.files.list: limit is from 1 to 1000",
            "TypeError: ctx.files.setPublic: public must be a boolean",
            "Error: no such object: nope",
            "Error: precondition failed",
            "Error: no such object: nope",
            "RangeError: ctx.files.response: the status must be an integer from 200 to 599",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctx_files_response_is_a_file_reply() {
    let env = Env::new();
    env.write(
        "server/dl.js",
        r#"export default (req, ctx) => ctx.files.response("docs/a.pdf", { download: "a.pdf", headers: { "x-a": "1" } });"#,
    );
    let RunResult::Ok(reply) = env.run("server/dl.js", json!({}), 5000).await else {
        panic!("call failed");
    };
    assert!(reply.file);
    assert_eq!(
        serde_json::from_str::<Value>(&reply.json).unwrap(),
        json!({ "key": "docs/a.pdf", "status": 200, "headers": { "x-a": "1" }, "download": "a.pdf" })
    );
    // A look-alike object is plain JSON.
    env.write(
        "server/fake.js",
        r#"export default () => ({ key: "k", status: 200, headers: null, download: null });"#,
    );
    let RunResult::Ok(reply) = env.run("server/fake.js", json!({}), 5000).await else {
        panic!("call failed");
    };
    assert!(!reply.file);
}
