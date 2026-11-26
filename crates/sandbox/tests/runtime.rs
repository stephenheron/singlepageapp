//! Port of src/sandbox-runtime.test.ts and the sandbox-level scenarios of
//! conformance/sandbox.test.ts: the web-platform runtime, the raw `__host_*`
//! functions deployed bundles call, and the SSRF-guarded fetch, against a local
//! target server. Where the conformance version of a scenario is a superset of
//! the src/ one, the test asserts both.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::*;
use hmac::{KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Digest;
use singlepage_sandbox::{PoolSnapshot, RunResult};

struct T {
    target: Target,
    env: Env,
}

async fn setup() -> Arc<T> {
    let target = Target::start().await;
    let hp = target.host_port();
    let env = Env::with(|c| c.unsafe_test_fetch_hosts = vec![hp]);
    Arc::new(T { target, env })
}

impl T {
    async fn run(&self, body: &str) -> Value {
        self.env.js(&self.target.origin, body).await
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut m = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(key).unwrap();
    m.update(msg);
    m.finalize().into_bytes().to_vec()
}

fn hmac_sha512(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut m = <hmac::Hmac<sha2::Sha512> as KeyInit>::new_from_slice(key).unwrap();
    m.update(msg);
    m.finalize().into_bytes().to_vec()
}

// --- web APIs ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn url_and_url_search_params() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const u = new URL("/a/b?x=1&y=two words#frag", "https://user:pw@example.com:8080");
    u.searchParams.append("z", "3&4");
    const p = new URLSearchParams({ q: "a+b c", e: "" });
    p.sort();
    const rel = new URL("../c", "https://h.test/a/b/");
    let invalid = null;
    try { new URL("not a url"); } catch (e) { invalid = e.constructor.name; }
    u.hostname = "other.test";
    return {
      href: u.href, origin: u.origin, host: u.host, pathname: u.pathname, hash: u.hash,
      y: u.searchParams.get("y"), params: p.toString(), rel: rel.href, invalid,
      canParse: [URL.canParse("https://x.y"), URL.canParse("nope")],
      entries: [...new URLSearchParams("a=1&a=2&b=%20")],
      json: JSON.stringify({ u: new URL("https://x.test/p") }),
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "href": "https://user:pw@other.test:8080/a/b?x=1&y=two+words&z=3%264#frag",
            "origin": "https://other.test:8080",
            "host": "other.test:8080",
            "pathname": "/a/b",
            "hash": "#frag",
            "y": "two words",
            "params": "e=&q=a%2Bb+c",
            "rel": "https://h.test/a/c",
            "invalid": "TypeError",
            "canParse": [true, false],
            "entries": [["a", "1"], ["a", "2"], ["b", " "]],
            "json": r#"{"u":"https://x.test/p"}"#,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_encoder_decoder_atob_btoa() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const s = "héllo 👋 世界";
    const bytes = new TextEncoder().encode(s);
    const d = new TextDecoder();
    let streamed = "";
    for (let i = 0; i < bytes.length; i++) streamed += d.decode(bytes.subarray(i, i + 1), { stream: true });
    streamed += d.decode();
    let fatal = null;
    try { new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array([0xff])); } catch (e) { fatal = e.constructor.name; }
    return {
      len: bytes.length, round: new TextDecoder().decode(bytes), streamed,
      lossy: new TextDecoder().decode(new Uint8Array([0x61, 0xff, 0x62])), fatal,
      b64: btoa("hi!ÿ"), back: atob("aGkh/w=="),
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "len": "héllo 👋 世界".len(),
            "round": "héllo 👋 世界",
            "streamed": "héllo 👋 世界",
            "lossy": "a\u{fffd}b",
            "fatal": "TypeError",
            "b64": "aGkh/w==",
            "back": "hi!\u{ff}",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn crypto_randomness_digest_and_hmac() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const hex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
    const enc = new TextEncoder();
    const key = await crypto.subtle.importKey("raw", enc.encode("secret"), { name: "HMAC", hash: "SHA-256" }, false, ["sign", "verify"]);
    const sig = await crypto.subtle.sign("HMAC", key, enc.encode("message"));
    const rnd = crypto.getRandomValues(new Uint8Array(32));
    let unsupported = null;
    try { await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["encrypt"]); } catch (e) { unsupported = e.name; }
    let tooBig = null;
    try { crypto.getRandomValues(new Uint8Array(65537)); } catch (e) { tooBig = e.name; }
    return {
      uuid: /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()),
      rndLen: rnd.length, rndVaries: rnd.some((b) => b !== 0),
      sha1: hex(await crypto.subtle.digest("SHA-1", enc.encode("abc"))),
      sha256: hex(await crypto.subtle.digest("SHA-256", enc.encode("abc"))),
      sha384: hex(await crypto.subtle.digest({ name: "SHA-384" }, enc.encode("abc"))),
      sha512: hex(await crypto.subtle.digest("sha-512", enc.encode("abc"))),
      hmac: hex(sig),
      verifies: await crypto.subtle.verify("HMAC", key, sig, enc.encode("message")),
      rejects: await crypto.subtle.verify("HMAC", key, sig, enc.encode("tampered")),
      unsupported, tooBig,
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "uuid": true,
            "rndLen": 32,
            "rndVaries": true,
            "sha1": hex(&sha1::Sha1::digest(b"abc")),
            "sha256": hex(&sha2::Sha256::digest(b"abc")),
            "sha384": hex(&sha2::Sha384::digest(b"abc")),
            "sha512": hex(&sha2::Sha512::digest(b"abc")),
            "hmac": hex(&hmac_sha256(b"secret", b"message")),
            "verifies": true,
            "rejects": false,
            "unsupported": "NotSupportedError",
            "tooBig": "QuotaExceededError",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_clone_queue_microtask_performance_abort_controller() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const a = { d: new Date(0), m: new Map([[1, { x: 1 }]]), s: new Set([1]), u: new Uint8Array([1, 2]) };
    a.self = a;
    const c = structuredClone(a);
    let order = [];
    queueMicrotask(() => order.push("micro"));
    order.push("sync");
    await Promise.resolve();
    const ctrl = new AbortController();
    let heard = null;
    ctrl.signal.addEventListener("abort", () => { heard = ctrl.signal.reason.name; });
    ctrl.abort();
    return {
      cloned: c !== a && c.self === c && c.d.getTime() === 0 && c.m.get(1).x === 1 && c.m.get(1) !== a.m.get(1) && c.s.has(1) && c.u[1] === 2,
      order, perf: typeof performance.now(), heard, aborted: ctrl.signal.aborted,
      signalStatics: [typeof AbortSignal.timeout, typeof AbortSignal.any, typeof AbortSignal.abort],
      any: (() => { const c = new AbortController(); const s = AbortSignal.any([new AbortController().signal, c.signal]); c.abort("why"); return [s.aborted, s.reason]; })(),
      globals: ["EventTarget", "Event", "DOMException", "FormData", "Headers", "Request", "Response", "fetch", "setInterval", "clearInterval", "self", "global", "process"].map((g) => typeof globalThis[g]),
      nodeEnv: process.env.NODE_ENV === undefined, versions: process.versions.node === undefined,
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "cloned": true,
            "order": ["sync", "micro"],
            "perf": "number",
            "heard": "AbortError",
            "aborted": true,
            "signalStatics": ["function", "function", "undefined"],
            "any": [true, "why"],
            "globals": ["function", "function", "function", "function", "function", "function", "function", "function", "function", "function", "object", "object", "object"],
            "nodeEnv": true,
            "versions": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn timers_fire_in_order_and_clear_timeout_cancels() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const seen = [];
    await new Promise((resolve) => {
      setTimeout(() => seen.push("b"), 30);
      setTimeout(() => seen.push("a"), 10);
      const t = setTimeout(() => seen.push("never"), 20);
      clearTimeout(t);
      let ticks = 0;
      const i = setInterval(() => { if (++ticks === 3) { clearInterval(i); seen.push("interval x3"); } }, 5);
      setTimeout(resolve, 60);
    });
    return seen;"#,
        )
        .await;
    assert_eq!(v, json!(["a", "interval x3", "b"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_set_interval_is_cut_off_at_the_deadline_and_the_context_is_reused() {
    let t = setup().await;
    let env = &t.env;
    let rel = "server/leaky-interval.js";
    env.write(
        rel,
        r#"export default () => { setInterval(() => {}, 10); return "started"; };"#,
    );
    let r = env.run(rel, json!({}), 300).await;
    assert_eq!(r, RunResult::Ok(r#""started""#.into()));
    assert_eq!(
        env.sb.pool_snapshot(SITE, rel).unwrap().idle,
        0,
        "parked: the interval holds it"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        env.sb.pool_snapshot(SITE, rel).unwrap(),
        PoolSnapshot {
            idle: 1,
            live: 1,
            idle_inflight: 0
        }
    );
    // and it is reused, not rebuilt
    assert_eq!(
        env.run(rel, json!({}), 300).await,
        RunResult::Ok(r#""started""#.into())
    );
    assert_eq!(env.sb.pool_snapshot(SITE, rel).unwrap().live, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_thrown_in_a_timer_callback_is_logged_not_fatal() {
    let t = setup().await;
    let v = t.run(r#"await new Promise((r) => { setTimeout(() => { throw new Error("in timer"); }, 1); setTimeout(r, 20); }); return "survived";"#).await;
    assert_eq!(v, "survived");
    let logs = t.env.host.logs();
    let line = logs
        .iter()
        .find(|l| l.level == "error")
        .expect("an error log line");
    assert!(
        line.message.starts_with("Uncaught error in timer: "),
        "{line:?}"
    );
    assert!(line.message.contains("in timer"));
}

#[tokio::test(flavor = "multi_thread")]
async fn form_data_exists_but_is_not_a_supported_fetch_body() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const f = new FormData();
    f.append("a", "1"); f.append("a", "2"); f.set("b", "x");
    let err = null;
    try { await fetch(req.origin + "/echo", { method: "POST", body: f }); } catch (e) { err = e.message; }
    return { all: f.getAll("a"), b: f.get("b"), isFd: f instanceof FormData, err };"#,
        )
        .await;
    assert_eq!(v["all"], json!(["1", "2"]));
    assert_eq!(v["b"], "x");
    assert_eq!(v["isFd"], true);
    assert!(
        v["err"]
            .as_str()
            .unwrap()
            .contains("FormData bodies aren't supported")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn blob_and_streams_are_not_provided() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const r = new Response("x");
    let blob = null;
    try { await r.blob(); } catch (e) { blob = e.constructor.name + ": " + e.message; }
    return { streamBody: r.body, Blob: typeof Blob, ReadableStream: typeof ReadableStream, blob };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({ "streamBody": null, "Blob": "undefined", "ReadableStream": "undefined", "blob": "TypeError: Blob isn't supported in server code; use arrayBuffer() or text()" })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handler_can_return_a_response() {
    let t = setup().await;
    let v = t
        .run(r#"return new Response("made", { status: 201, headers: { "x-a": "1" } });"#)
        .await;
    assert_eq!(
        v,
        json!({ "status": 201, "headers": [["x-a", "1"], ["content-type", "text/plain;charset=UTF-8"]], "body": "made" })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_global_object_matches_the_bun_sandbox() {
    let t = setup().await;
    let v = t
        .run("return Object.getOwnPropertyNames(globalThis).sort();")
        .await;
    // The Bun sandbox's list (quickjs-emscripten 0.32 + runtime + prelude), plus
    // the driver's per-call globals (a test module, not a /__fn file, adds none).
    let mut bun: Vec<&str> = "AbortController AbortSignal AggregateError Array ArrayBuffer BigInt BigInt64Array BigUint64Array Boolean CryptoKey DOMException DataView Date Error EvalError Event EventTarget FinalizationRegistry Float16Array Float32Array Float64Array FormData Function Headers Infinity Int16Array Int32Array Int8Array InternalError Iterator JSON Map Math NaN Number Object Promise Proxy RangeError ReferenceError Reflect RegExp Request Response Set SharedArrayBuffer String Symbol SyntaxError TextDecoder TextEncoder TypeError URIError URL URLSearchParams Uint16Array Uint32Array Uint8Array Uint8ClampedArray WeakMap WeakRef WeakSet __core-js_shared__ __ctx __env __handler __host_clear_sleep __host_crypto __host_fetch __host_kv_get __host_kv_keys __host_kv_remove __host_kv_set __host_kv_set_class __host_log __host_random __host_sleep __host_uuid __input __makeUser __user atob btoa clearInterval clearTimeout console crypto decodeURI decodeURIComponent encodeURI encodeURIComponent escape eval fetch global globalThis isFinite isNaN parseFloat parseInt performance process queueMicrotask self setInterval setTimeout structuredClone undefined unescape".split(' ').collect();
    // quickjs-ng additionally has these standard built-ins.
    bun.extend([
        "AsyncDisposableStack",
        "Atomics",
        "DisposableStack",
        "SuppressedError",
    ]);
    bun.sort();
    assert_eq!(v, json!(bun));
}

// --- __host_* functions --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn host_crypto_json_in_json_out() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    return {
      digest: __host_crypto(JSON.stringify({ op: "digest", hash: "sha256", dataB64: btoa("abc") })),
      hmac: __host_crypto(JSON.stringify({ op: "hmac", hash: "sha512", keyB64: btoa("k"), dataB64: btoa("msg") })),
      sha1: __host_crypto(JSON.stringify({ op: "digest", hash: "sha1", dataB64: "" })),
      badHash: __host_crypto(JSON.stringify({ op: "digest", hash: "md5", dataB64: "" })),
      badJson: JSON.parse(__host_crypto("{nope")),
      type: typeof __host_crypto,
    };"#,
        )
        .await;
    assert_eq!(
        v["digest"],
        json!({ "b64": STANDARD.encode(sha2::Sha256::digest(b"abc")) }).to_string()
    );
    assert_eq!(
        v["hmac"],
        json!({ "b64": STANDARD.encode(hmac_sha512(b"k", b"msg")) }).to_string()
    );
    assert_eq!(
        v["sha1"],
        json!({ "b64": STANDARD.encode(sha1::Sha1::digest(b"")) }).to_string()
    );
    assert_eq!(v["badHash"], r#"{"error":"unsupported hash md5"}"#);
    assert!(v["badJson"]["error"].is_string());
    assert_eq!(v["type"], "function");
}

#[tokio::test(flavor = "multi_thread")]
async fn host_random_returns_n_bytes_clamped() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const len = (b64) => atob(b64).length;
    return {
      sixteen: len(__host_random(16)), zero: __host_random(0), neg: __host_random(-5),
      frac: len(__host_random(3.9)), huge: len(__host_random(1e9)),
      differs: __host_random(32) !== __host_random(32), type: typeof __host_random(1),
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({ "sixteen": 16, "zero": "", "neg": "", "frac": 3, "huge": 65536, "differs": true, "type": "string" })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_uuid_returns_a_v4_uuid() {
    let t = setup().await;
    let v = t.run("return __host_uuid();").await;
    let s = v.as_str().unwrap();
    let u = uuid::Uuid::parse_str(s).unwrap();
    assert_eq!(u.get_version_num(), 4);
    assert_eq!(s, s.to_lowercase());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_full_host_function_surface_is_present() {
    let t = setup().await;
    let v = t.run(r#"return Object.getOwnPropertyNames(globalThis).filter((k) => k.startsWith("__host_")).sort();"#).await;
    assert_eq!(
        v,
        json!([
            "__host_clear_sleep",
            "__host_crypto",
            "__host_fetch",
            "__host_kv_get",
            "__host_kv_keys",
            "__host_kv_remove",
            "__host_kv_set",
            "__host_kv_set_class",
            "__host_log",
            "__host_random",
            "__host_sleep",
            "__host_uuid",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_fetch_json_request_in_json_response_out() {
    let t = setup().await;
    let v = t
        .run(
            r#"
      const out = JSON.parse(await __host_fetch(JSON.stringify({ url: origin + "/json" })));
      const bin = JSON.parse(await __host_fetch(JSON.stringify({ url: origin + "/binary" })));
      const blocked = JSON.parse(await __host_fetch(JSON.stringify({ url: "http://10.0.0.1/" })));
      const posted = JSON.parse(await __host_fetch(JSON.stringify({ url: origin + "/echo", method: "POST", bodyB64: btoa("\u0000ÿ"), headers: [["x-custom", "c"]] })));
      return { out, bin, blocked, posted };"#,
        )
        .await;
    let out = &v["out"];
    let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
    // serde_json sorts keys; the order is checked on the raw text below.
    assert_eq!(keys.len(), 6);
    assert_eq!(out["status"], 200);
    assert_eq!(out["statusText"], "OK");
    assert_eq!(out["url"], format!("{}/json", t.target.origin));
    assert_eq!(out["redirected"], false);
    assert_eq!(out["body"], r#"{"hello":"world"}"#);
    let headers = out["headers"].as_array().unwrap();
    assert!(headers.contains(&json!(["x-test", "yes"])));
    assert!(headers.contains(&json!(["content-type", "application/json;charset=utf-8"])));
    assert!(!headers.iter().any(|h| h[0] == "content-length"));
    assert!(v["bin"].get("body").is_none());
    assert_eq!(v["bin"]["bodyB64"], STANDARD.encode([0u8, 255, 128, 7]));
    assert_eq!(
        v["blocked"],
        json!({ "error": "host not allowed (10.0.0.1)" })
    );
    assert!(
        v["posted"]["headers"]
            .as_array()
            .unwrap()
            .contains(&json!(["x-custom", "c"]))
    );
    assert_eq!(v["posted"]["bodyB64"], STANDARD.encode([0u8, 255]));

    // Key order of the response object is part of the contract.
    let raw = t
        .run(r#"return await __host_fetch(JSON.stringify({ url: origin + "/json" }));"#)
        .await;
    let raw = raw.as_str().unwrap();
    let order: Vec<usize> = [
        "\"status\"",
        "\"statusText\"",
        "\"url\"",
        "\"redirected\"",
        "\"headers\"",
        "\"body\"",
    ]
    .iter()
    .map(|k| raw.find(k).unwrap())
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{raw}");
}

// --- fetch ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn fetch_standard_response_with_headers_json_and_text() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const res = await fetch(req.origin + "/json");
    const clone = res.clone();
    return {
      ok: res.ok, status: res.status, statusText: res.statusText, type: res.headers.get("content-type"), x: res.headers.get("X-Test"),
      json: await res.json(), text: await clone.text(), used: res.bodyUsed, url: res.url, redirected: res.redirected,
      isResponse: res instanceof Response, isHeaders: res.headers instanceof Headers,
      ctxSame: ctx.fetch === fetch,
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "ok": true, "status": 200, "statusText": "OK", "type": "application/json;charset=utf-8", "x": "yes",
            "json": { "hello": "world" }, "text": r#"{"hello":"world"}"#, "used": true,
            "url": format!("{}/json", t.target.origin), "redirected": false,
            "isResponse": true, "isHeaders": true, "ctxSame": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_request_bodies_and_headers_objects() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const post = async (body, headers) => {
      const r = await fetch(new Request(req.origin + "/echo", { method: "post", body, headers }));
      return { m: r.headers.get("x-method"), ct: r.headers.get("x-content-type"), c: r.headers.get("x-custom"), bytes: [...new Uint8Array(await r.arrayBuffer())] };
    };
    return {
      str: await post("hi", new Headers({ "X-Custom": "1" })),
      form: await post(new URLSearchParams({ a: "b c" })),
      bin: await post(new Uint8Array([0, 200, 255])),
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "str": { "m": "POST", "ct": "text/plain;charset=UTF-8", "c": "1", "bytes": [104, 105] },
            "form": { "m": "POST", "ct": "application/x-www-form-urlencoded;charset=UTF-8", "c": "", "bytes": b"a=b+c".to_vec() },
            "bin": { "m": "POST", "ct": "", "c": "", "bytes": [0, 200, 255] },
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_binary_and_compressed_responses() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const bin = await fetch(req.origin + "/binary");
    const gz = await fetch(req.origin + "/gzip");
    const bytes = await (await fetch(origin + "/binary")).bytes();
    return { bytes: [...new Uint8Array(await bin.arrayBuffer())], viaBytes: [...bytes], gz: await gz.text(), enc: gz.headers.get("content-encoding") };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({ "bytes": [0, 255, 128, 7], "viaBytes": [0, 255, 128, 7], "gz": "squashed", "enc": null })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_redirect_modes_and_set_cookie() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const followed = await fetch(origin + "/redirect");
    const abs = await fetch(origin + "/redirect-abs");
    const manual = await fetch(origin + "/redirect", { redirect: "manual" });
    let error = null;
    try { await fetch(origin + "/redirect", { redirect: "error" }); } catch (e) { error = e.constructor.name + ": " + e.message; }
    const cookies = await fetch(origin + "/cookies");
    return {
      followed: [followed.status, followed.redirected, followed.url, new URL(followed.url).pathname, await followed.text()],
      abs: [abs.status, abs.redirected],
      manual: [manual.status, manual.headers.get("location"), manual.redirected, manual.ok],
      error, cookies: cookies.headers.getSetCookie(), joined: cookies.headers.get("set-cookie"),
    };"#,
        )
        .await;
    let o = &t.target.origin;
    assert_eq!(
        v["followed"],
        json!([
            200,
            true,
            format!("{o}/json"),
            "/json",
            r#"{"hello":"world"}"#
        ])
    );
    assert_eq!(v["abs"], json!([200, true]));
    assert_eq!(v["manual"], json!([302, "/json", false, false]));
    assert_eq!(
        v["error"],
        r#"TypeError: fetch failed: redirect not allowed (redirect: "error")"#
    );
    assert_eq!(v["cookies"], json!(["a=1; Path=/", "b=2; Path=/"]));
    assert_eq!(v["joined"], "a=1; Path=/, b=2; Path=/");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_307_keeps_method_and_body_303_switches_to_get() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const a = await fetch(origin + "/redirect-307", { method: "POST", body: "payload", headers: { "content-type": "text/x" } });
    const b = await fetch(origin + "/redirect-303", { method: "POST", body: "payload", headers: { "content-type": "text/x" } });
    const pick = async (r) => [r.headers.get("x-method"), r.headers.get("x-content-type"), await r.text()];
    return { a: await pick(a), b: await pick(b) };"#,
        )
        .await;
    assert_eq!(v["a"], json!(["POST", "text/x", "payload"]));
    assert_eq!(v["b"], json!(["GET", "", ""]));
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_redirect_limits() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const ok = await fetch(origin + "/redirect-chain");
    let loop = null;
    try { await fetch(origin + "/redirect-loop"); } catch (e) { loop = e.message; }
    return { ok: [ok.status, await ok.text()], loop };"#,
        )
        .await;
    assert_eq!(v["ok"], json!([200, "end of chain"]));
    assert_eq!(v["loop"], "fetch failed: too many redirects");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_every_redirect_hop_is_rechecked() {
    let t = setup().await;
    let v = t.run(r#"try { await fetch(origin + "/redirect-metadata"); return "followed"; } catch (e) { return e.message; }"#).await;
    assert_eq!(v, "fetch failed: host not allowed (169.254.169.254)");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_non_2xx_statuses_empty_bodies_and_head() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const nf = await fetch(origin + "/status?code=404&body=missing");
    const err = await fetch(origin + "/status?code=503&body=down");
    const none = await fetch(origin + "/status?code=204");
    const head = await fetch(origin + "/json", { method: "HEAD" });
    return {
      nf: [nf.status, nf.ok, await nf.text()], err: [err.status, err.statusText, await err.text()],
      none: [none.status, await none.text()], head: [head.status, await head.text(), head.headers.get("content-type")],
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "nf": [404, false, "missing"],
            "err": [503, "Service Unavailable", "down"],
            "none": [204, ""],
            "head": [200, "", "application/json;charset=utf-8"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_the_5_mb_response_cap() {
    let t = setup().await;
    let v = t
        .env
        .js_deadline(
            &t.target.origin,
            r#"
    const tryIt = async (p) => { try { return (await (await fetch(origin + p)).text()).length; } catch (e) { return e.message; } };
    return [await tryIt("/exact-5mb"), await tryIt("/over-5mb"), await tryIt("/over-5mb-chunked")];"#,
            30_000,
        )
        .await;
    assert_eq!(
        v,
        json!([
            FIVE_MB,
            "fetch failed: response too large",
            "fetch failed: response too large"
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_abort_signal_timeout_and_abort_controller() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const out = [];
    try { await fetch(origin + "/slow", { signal: AbortSignal.timeout(50) }); out.push("finished"); } catch (e) { out.push(e.name); }
    const c = new AbortController();
    const p = fetch(origin + "/slow", { signal: c.signal });
    c.abort();
    try { await p; out.push("finished"); } catch (e) { out.push(e.name); }
    const pre = new AbortController(); pre.abort();
    try { await fetch(origin + "/json", { signal: pre.signal }); out.push("finished"); } catch (e) { out.push(e.name); }
    return out;"#,
        )
        .await;
    assert_eq!(v, json!(["TimeoutError", "AbortError", "AbortError"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_the_ssrf_guard_blocks_loopback_private_link_local_and_metadata_hosts() {
    let t = setup().await;
    let hosts = [
        ("http://127.0.0.1:9/", "127.0.0.1"),
        ("http://127.0.0.1/", "127.0.0.1"),
        ("http://localhost/", "localhost"),
        ("http://app.localhost/", "app.localhost"),
        ("http://127.5.5.5/", "127.5.5.5"),
        ("http://0.0.0.0/", "0.0.0.0"),
        ("http://10.0.0.1/", "10.0.0.1"),
        ("http://192.168.1.1/", "192.168.1.1"),
        ("http://172.16.0.1/", "172.16.0.1"),
        ("http://172.31.255.255/", "172.31.255.255"),
        (
            "http://169.254.169.254/latest/meta-data/",
            "169.254.169.254",
        ),
        ("http://[::1]/", "[::1]"),
        ("http://[fe80::1]/", "[fe80::1]"),
        ("http://[fd00::1]/", "[fd00::1]"),
        ("http://0x7f000001/", "127.0.0.1"),
        ("http://2130706433/", "127.0.0.1"),
        // Was "host did not resolve" by accident on Bun (QUIRK in the conformance
        // suite); now blocked by the address check itself.
        ("http://[::ffff:127.0.0.1]/", "[::ffff:7f00:1]"),
        ("http://[::ffff:a9fe:a9fe]/", "[::ffff:a9fe:a9fe]"),
    ];
    let urls: Vec<&str> = hosts.iter().map(|(u, _)| *u).collect();
    let v = t
        .run(&format!(
            r#"
    const out = [];
    for (const u of {}) {{
      try {{ await fetch(u); out.push("allowed"); }} catch (e) {{ out.push(e.message); }}
    }}
    return out;"#,
            json!(urls)
        ))
        .await;
    let want: Vec<String> = hosts
        .iter()
        .map(|(_, h)| format!("fetch failed: host not allowed ({h})"))
        .collect();
    assert_eq!(v, json!(want));
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_ssrf_guard_still_applies_to_other_local_hosts_and_protocols() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const tryIt = async (u) => { try { await fetch(u); return "allowed"; } catch (e) { return e.message; } };
    const out = [await tryIt("http://127.0.0.1:9/"), await tryIt("http://169.254.169.254/")];
    for (const u of ["file:///etc/passwd", "ftp://example.com/", "data:text/plain,hi", "ws://example.com/"]) out.push(await tryIt(u));
    let invalid = null;
    try { await fetch("not a url"); } catch (e) { invalid = e.constructor.name; }
    out.push(invalid);
    return out;"#,
        )
        .await;
    assert_eq!(
        v,
        json!([
            "fetch failed: host not allowed (127.0.0.1)",
            "fetch failed: host not allowed (169.254.169.254)",
            "fetch failed: protocol not allowed",
            "fetch failed: protocol not allowed",
            "fetch failed: protocol not allowed",
            "fetch failed: protocol not allowed",
            "TypeError",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_details_bom_reason_phrase_and_default_headers() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const bom = JSON.parse(await __host_fetch(JSON.stringify({ url: origin + "/bom" })));
    const reason = await fetch(origin + "/reason");
    const h = await (await fetch(origin + "/headers", { headers: { "x-a": "1" } })).text();
    return { bom: bom.body, reason: reason.statusText, h };"#,
        )
        .await;
    // TextDecoder({ fatal: true }) drops a UTF-8 BOM; the raw reason phrase is kept.
    assert_eq!(v["bom"], "hi");
    assert_eq!(v["reason"], "Totally Fine");
    let h = v["h"].as_str().unwrap();
    assert!(h.contains("x-a: 1"), "{h}");
    assert!(h.contains("user-agent: singlepage-sandbox/"), "{h}");
}
