//! The sandbox-level scenarios of conformance/sandbox.test.ts: the
//! web-platform runtime, the `__host_*` functions the runtime and the
//! bundler's `node:crypto` shim call (including malformed arguments), and the
//! SSRF-guarded fetch, against a local target server.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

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
            "signalStatics": ["function", "function", "function"],
            "any": [true, "why"],
            "globals": ["function", "function", "function", "function", "function", "function", "function", "function", "function", "function", "object", "object", "object"],
            "nodeEnv": true,
            "versions": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dom_exception_follows_web_idl() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const e = new DOMException("gone", "AbortError");
    class Mine extends DOMException { constructor() { super("m", "DataError"); } }
    const m = new Mine();
    let bare = null;
    try { DOMException("x"); } catch (err) { bare = err.constructor.name; }
    return {
      e: [e.name, e.message, e.code, String(e), e instanceof Error, Object.prototype.toString.call(e), typeof e.stack],
      defaults: [new DOMException().name, new DOMException().message, new DOMException().code],
      unknown: new DOMException("x", "NoSuchName").code,
      constants: [DOMException.ABORT_ERR, DOMException.prototype.TIMEOUT_ERR, DOMException.DATA_CLONE_ERR],
      own: Object.keys(e), proto: Object.getPrototypeOf(DOMException.prototype) === Error.prototype,
      sub: [m instanceof Mine, m instanceof DOMException, m.name, m.code],
      bare,
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "e": ["AbortError", "gone", 20, "AbortError: gone", true, "[object DOMException]", "string"],
            "defaults": ["Error", "", 0],
            "unknown": 0,
            "constants": [20, 23, 25],
            "own": [],
            "proto": true,
            "sub": [true, true, "DataError", 0],
            "bare": "TypeError",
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
    let reply = |src: &str| {
        let src = src.to_owned();
        let t = t.clone();
        async move {
            let rel = format!("server/resp{}.js", src.len());
            t.env.write(
                &rel,
                &format!("export default async (req) => {{ const origin = req.origin; {src} }};"),
            );
            match t
                .env
                .run(&rel, json!({ "origin": t.target.origin }), 5000)
                .await
            {
                RunResult::Ok(r) => (serde_json::from_str::<Value>(&r.json).unwrap(), r.body),
                other => panic!("{src}: {other:?}"),
            }
        }
    };
    let (v, body) =
        reply(r#"return new Response("made", { status: 201, headers: { "x-a": "1" } });"#).await;
    assert_eq!(
        v,
        json!({ "status": 201, "headers": [["content-type", "text/plain;charset=UTF-8"], ["x-a", "1"]], "body": null })
    );
    assert_eq!(body.as_deref(), Some(&b"made"[..]));
    // A fetched binary response passes through byte for byte.
    let (v, body) = reply(r#"return await fetch(origin + "/binary");"#).await;
    assert_eq!((&v["status"], &v["body"]), (&json!(200), &Value::Null));
    assert_eq!(body.as_deref(), Some(&[0u8, 255, 128, 7][..]));
    let (_, body) = reply(r#"return await fetch(origin + "/binary-5mb");"#).await;
    let want: Vec<u8> = (0..FIVE_MB).map(|i| (i % 251) as u8).collect();
    assert!(body.as_deref() == Some(&want[..]), "5 MB body differs");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_global_object_is_as_documented() {
    let t = setup().await;
    let v = t
        .run("return Object.getOwnPropertyNames(globalThis).sort();")
        .await;
    // The engine's built-ins, the runtime and the prelude, plus the driver's
    // per-call globals (a test module, not a /__fn file, adds none).
    let mut globals: Vec<&str> = "AbortController AbortSignal AggregateError Array ArrayBuffer AsyncDisposableStack Atomics BigInt BigInt64Array BigUint64Array Boolean CryptoKey CustomEvent DOMException DataView Date DisposableStack Error EvalError Event EventTarget FinalizationRegistry Float16Array Float32Array Float64Array FormData Function Headers Infinity Int16Array Int32Array Int8Array InternalError Intl Iterator JSON Map Math NaN Number Object Promise Proxy RangeError ReferenceError Reflect RegExp Request Response Set SharedArrayBuffer String SuppressedError Symbol SyntaxError TextDecoder TextEncoder TypeError URIError URL URLSearchParams Uint16Array Uint32Array Uint8Array Uint8ClampedArray WeakMap WeakRef WeakSet WebAssembly __body __ctx __env __fileReply __handler __input __makeUser __reply __user atob btoa clearInterval clearTimeout console crypto decodeURI decodeURIComponent encodeURI encodeURIComponent escape eval fetch global globalThis isFinite isNaN parseFloat parseInt performance process queueMicrotask self setInterval setTimeout structuredClone undefined unescape".split(' ').collect();
    globals.extend(HOST_FUNCTIONS);
    globals.sort();
    assert_eq!(v, json!(globals));
}

// --- __host_* functions --------------------------------------------------------------

/// The host functions site code can see (the text natives are deleted by the
/// runtime). The runtime, the prelude and the node:crypto shim call them.
const HOST_FUNCTIONS: [&str; 26] = [
    "__host_clear_sleep",
    "__host_digest",
    "__host_fetch",
    "__host_files_copy",
    "__host_files_delete",
    "__host_files_get",
    "__host_files_head",
    "__host_files_list",
    "__host_files_put",
    "__host_files_set_public",
    "__host_hmac",
    "__host_hmac_verify",
    "__host_key_import",
    "__host_kv_get",
    "__host_kv_keys",
    "__host_kv_remove",
    "__host_kv_set",
    "__host_kv_set_class",
    "__host_log",
    "__host_random",
    "__host_sign",
    "__host_sleep",
    "__host_sql",
    "__host_sql_exec",
    "__host_uuid",
    "__host_verify",
];

#[tokio::test(flavor = "multi_thread")]
async fn host_digest_and_hmac_take_and_return_bytes() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const hex = (b) => [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
    const enc = new TextEncoder();
    const mac = __host_hmac("SHA-512", enc.encode("k"), enc.encode("msg"));
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name + ": " + e.message; } };
    const detached = new Uint8Array(4); detached.buffer.transfer();
    return {
      digest: hex(__host_digest("SHA-256", enc.encode("abc"))),
      sha1: hex(__host_digest("SHA-1", new Uint8Array(0))),
      isU8: __host_digest("SHA-384", new Uint8Array(1)) instanceof Uint8Array,
      offset: hex(__host_digest("SHA-256", new Uint8Array([0, 97, 98, 99, 0]).subarray(1, 4))),
      hmac: hex(mac),
      verifies: __host_hmac_verify("SHA-512", enc.encode("k"), enc.encode("msg"), mac),
      tampered: __host_hmac_verify("SHA-512", enc.encode("k"), enc.encode("msG"), mac),
      short: __host_hmac_verify("SHA-512", enc.encode("k"), enc.encode("msg"), mac.subarray(1)),
      errors: [
        err(() => __host_digest("md5", new Uint8Array(0))),
        err(() => __host_digest("sha-256", new Uint8Array(0))),
        err(() => __host_digest(256, new Uint8Array(0))),
        err(() => __host_digest("SHA-256")),
        err(() => __host_digest("SHA-256", "abc")),
        err(() => __host_digest("SHA-256", [1, 2])),
        err(() => __host_digest("SHA-256", new Uint16Array(2))),
        err(() => __host_digest("SHA-256", new ArrayBuffer(2))),
        err(() => __host_hmac("SHA-256", null, new Uint8Array(0))),
        err(() => __host_hmac_verify("SHA-256", new Uint8Array(0), new Uint8Array(0), {})),
        err(() => __host_digest("SHA-256", detached)),
      ],
    };"#,
        )
        .await;
    assert_eq!(v["digest"], hex(&sha2::Sha256::digest(b"abc")));
    assert_eq!(v["sha1"], hex(&sha1::Sha1::digest(b"")));
    assert_eq!(v["isU8"], true);
    assert_eq!(v["offset"], hex(&sha2::Sha256::digest(b"abc")));
    assert_eq!(v["hmac"], hex(&hmac_sha512(b"k", b"msg")));
    assert_eq!(v["verifies"], true);
    assert_eq!(v["tampered"], false);
    assert_eq!(v["short"], false);
    let unsupported =
        |h: &str| format!("Error: unsupported hash \"{h}\" (SHA-1, SHA-256, SHA-384 or SHA-512)");
    assert_eq!(
        v["errors"],
        json!([
            unsupported("md5"),
            unsupported("sha-256"),
            "TypeError: hash must be a string",
            "TypeError: data must be a Uint8Array",
            "TypeError: data must be a Uint8Array",
            "TypeError: data must be a Uint8Array",
            "TypeError: data must be a Uint8Array",
            "TypeError: data must be a Uint8Array",
            "TypeError: key must be a Uint8Array",
            "TypeError: signature must be a Uint8Array",
            "TypeError: data is detached",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_random_returns_n_bytes_up_to_64_kb() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name + ": " + e.message; } };
    return {
      lens: [__host_random(16).length, __host_random(0).length, __host_random(65536).length],
      isU8: __host_random(1) instanceof Uint8Array,
      differs: __host_random(32).join() !== __host_random(32).join(),
      errors: [-5, 3.9, 65537, 1e9, NaN, Infinity, "16", undefined].map((n) => err(() => __host_random(n))),
      uuid: __host_uuid(),
    };"#,
        )
        .await;
    assert_eq!(v["lens"], json!([16, 0, 65536]));
    assert_eq!(v["isU8"], true);
    assert_eq!(v["differs"], true);
    let range = "RangeError: byte count must be an integer from 0 to 65536";
    let ty = "TypeError: byte count must be a number";
    assert_eq!(
        v["errors"],
        json!([range, range, range, range, range, range, ty, ty])
    );
    let s = v["uuid"].as_str().unwrap();
    let u = uuid::Uuid::parse_str(s).unwrap();
    assert_eq!(u.get_version_num(), 4);
    assert_eq!(s, s.to_lowercase());
}

/// Test keys (tests/fixtures/keys), as JS string constants.
fn key_constants() -> String {
    let consts = [
        (
            "RSA_PRIVATE",
            include_str!("fixtures/keys/rsa2048.pkcs8.pem"),
        ),
        ("RSA_PUBLIC", include_str!("fixtures/keys/rsa2048.spki.pem")),
        (
            "RSA_JWK",
            include_str!("fixtures/keys/rsa2048.public.jwk.json"),
        ),
        ("EC_PRIVATE", include_str!("fixtures/keys/p256.pkcs8.pem")),
        ("EC_JWK", include_str!("fixtures/keys/p256.public.jwk.json")),
        (
            "EC_JWK_PRIVATE",
            include_str!("fixtures/keys/p256.private.jwk.json"),
        ),
        ("P384_PRIVATE", include_str!("fixtures/keys/p384.pkcs8.pem")),
    ];
    let mut js = String::from(
        "const der = (pem) => Uint8Array.fromBase64(pem.replace(/-----[^-]+-----/g, '').replace(/\\s/g, ''));\n",
    );
    for (name, text) in consts {
        js.push_str(&format!("const {name} = {};\n", Value::from(text)));
    }
    js
}

#[tokio::test(flavor = "multi_thread")]
async fn subtle_rsa_and_ecdsa_sign_and_verify() {
    let t = setup().await;
    let v = t
        .run(&format!(
            r#"{}
    const enc = new TextEncoder();
    const msg = enc.encode("hello sandbox");
    const rs = {{ name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }};
    const rsPriv = await crypto.subtle.importKey("pkcs8", der(RSA_PRIVATE), rs, false, ["sign"]);
    const rsPub = await crypto.subtle.importKey("spki", der(RSA_PUBLIC), rs, true, ["verify"]);
    const rsJwk = await crypto.subtle.importKey("jwk", JSON.parse(RSA_JWK), {{ name: "rsassa-pkcs1-v1_5", hash: {{ name: "SHA-256" }} }}, false, ["verify"]);
    const rsSig = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", rsPriv, msg);
    const es = {{ name: "ECDSA", namedCurve: "P-256" }};
    const esPriv = await crypto.subtle.importKey("pkcs8", der(EC_PRIVATE), es, false, ["sign"]);
    const esJwk = await crypto.subtle.importKey("jwk", JSON.parse(EC_JWK), es, true, ["verify"]);
    const esJwkPriv = await crypto.subtle.importKey("jwk", JSON.parse(EC_JWK_PRIVATE), es, false, ["sign"]);
    const raw = enc.encode("");
    const esSig = await crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-256" }}, esPriv, msg);
    const esSig2 = await crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-256" }}, esJwkPriv, msg);
    const p384 = await crypto.subtle.importKey("pkcs8", der(P384_PRIVATE), {{ name: "ECDSA", namedCurve: "P-384" }}, false, ["sign"]);
    const sig384 = await crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-384" }}, p384, msg);
    const err = async (f) => {{ try {{ await f(); return "ok"; }} catch (e) {{ return e.name + ": " + e.message; }} }};
    const spki = new Uint8Array(await crypto.subtle.exportKey("spki", rsPub));
    return {{
      rsAlg: rsPub.algorithm, rsType: [rsPriv.type, rsPub.type, rsJwk.type], tag: Object.prototype.toString.call(rsPub),
      rsLen: rsSig.byteLength,
      rsOk: [await crypto.subtle.verify("RSASSA-PKCS1-v1_5", rsPub, rsSig, msg), await crypto.subtle.verify(rs, rsJwk, rsSig, msg)],
      rsBad: await crypto.subtle.verify("RSASSA-PKCS1-v1_5", rsPub, rsSig, enc.encode("x")),
      esAlg: esJwk.algorithm, esLen: esSig.byteLength,
      esOk: [
        await crypto.subtle.verify({{ name: "ECDSA", hash: "SHA-256" }}, esJwk, esSig, msg),
        await crypto.subtle.verify({{ name: "ECDSA", hash: "SHA-256" }}, esJwk, esSig2, msg),
      ],
      esBad: await crypto.subtle.verify({{ name: "ECDSA", hash: "SHA-256" }}, esJwk, new Uint8Array(64), msg),
      p384Len: sig384.byteLength,
      spkiRoundTrip: spki.length === der(RSA_PUBLIC).length && spki.every((b, i) => b === der(RSA_PUBLIC)[i]),
      errors: [
        await err(() => crypto.subtle.importKey("spki", der(RSA_PRIVATE), rs, false, ["verify"])),
        await err(() => crypto.subtle.importKey("pkcs8", der(RSA_PUBLIC), rs, false, ["sign"])),
        await err(() => crypto.subtle.importKey("spki", der(RSA_PUBLIC), rs, false, ["sign"])),
        await err(() => crypto.subtle.importKey("spki", der(RSA_PUBLIC), es, false, ["verify"])),
        await err(() => crypto.subtle.importKey("spki", raw, rs, false, ["verify"])),
        await err(() => crypto.subtle.importKey("jwk", {{ ...JSON.parse(RSA_JWK), alg: "RS384" }}, rs, false, ["verify"])),
        await err(() => crypto.subtle.importKey("spki", der(RSA_PUBLIC), {{ name: "ECDSA", namedCurve: "P-521" }}, false, ["verify"])),
        await err(() => crypto.subtle.importKey("spki", der(RSA_PUBLIC), {{ name: "RSA-PSS", hash: "SHA-256" }}, false, ["verify"])),
        await err(() => crypto.subtle.sign("RSASSA-PKCS1-v1_5", rsPub, msg)),
        await err(() => crypto.subtle.sign({{ name: "ECDSA", hash: "SHA-256" }}, rsPriv, msg)),
        await err(() => crypto.subtle.exportKey("pkcs8", rsPriv)),
        await err(() => crypto.subtle.exportKey("jwk", rsPub)),
        await err(() => crypto.subtle.generateKey({{ name: "ECDSA", namedCurve: "P-256" }}, true, ["sign"])),
      ],
    }};"#,
            key_constants()
        ))
        .await;
    assert_eq!(
        v["rsAlg"],
        json!({ "name": "RSASSA-PKCS1-v1_5", "hash": { "name": "SHA-256" }, "modulusLength": 2048, "publicExponent": { "0": 1, "1": 0, "2": 1 } })
    );
    assert_eq!(v["rsType"], json!(["private", "public", "public"]));
    assert_eq!(v["tag"], "[object CryptoKey]");
    assert_eq!(v["rsLen"], 256);
    assert_eq!(v["rsOk"], json!([true, true]));
    assert_eq!(v["rsBad"], false);
    assert_eq!(
        v["esAlg"],
        json!({ "name": "ECDSA", "namedCurve": "P-256" })
    );
    assert_eq!(v["esLen"], 64);
    assert_eq!(v["esOk"], json!([true, true]));
    assert_eq!(v["esBad"], false);
    assert_eq!(v["p384Len"], 96);
    assert_eq!(v["spkiRoundTrip"], true);
    assert_eq!(
        v["errors"],
        json!([
            "DataError: invalid or unsupported SPKI public key (RSA, P-256 or P-384)",
            "DataError: invalid or unsupported PKCS#8 private key (RSA, P-256 or P-384; encrypted keys aren't supported)",
            "SyntaxError: Invalid key usage: sign",
            "DataError: the key is not a P-256 key",
            "DataError: invalid or unsupported SPKI public key (RSA, P-256 or P-384)",
            "DataError: JWK alg RS384 doesn't match SHA-256",
            "NotSupportedError: Unsupported namedCurve: P-521 (P-256 or P-384)",
            "NotSupportedError: crypto.subtle.importKey(spki, RSA-PSS) isn't supported in server code (digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA only)",
            "InvalidAccessError: The key does not allow sign",
            "InvalidAccessError: The key is for RSASSA-PKCS1-v1_5, not ECDSA",
            "InvalidAccessError: key is not extractable",
            "NotSupportedError: crypto.subtle.exportKey(jwk) of a public RSASSA-PKCS1-v1_5 key isn't supported in server code (digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA only)",
            "NotSupportedError: crypto.subtle.generateKey(ECDSA) isn't supported in server code (digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA only)",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn crypto_subtle_and_crypto_key_load_on_first_use() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const before = Object.getOwnPropertyDescriptor(globalThis, "CryptoKey");
    const same = crypto.subtle === crypto.subtle;
    const k = await crypto.subtle.importKey("raw", new Uint8Array(8), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
    const isKey = k instanceof CryptoKey;
    globalThis.CryptoKey = 1;
    return { lazy: typeof before.get, enumerable: before.enumerable, same, isKey, name: CryptoKey === 1, keys: Object.keys(globalThis).includes("CryptoKey") };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({ "lazy": "function", "enumerable": false, "same": true, "isKey": true, "name": true, "keys": false })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn subtle_hmac_keys_import_export_and_generate() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const hs = { name: "HMAC", hash: "SHA-256" };
    const k = await crypto.subtle.generateKey(hs, true, ["sign", "verify"]);
    const jwk = await crypto.subtle.exportKey("jwk", k);
    const back = await crypto.subtle.importKey("jwk", jwk, hs, false, ["verify"]);
    const msg = new TextEncoder().encode("m");
    const sig = await crypto.subtle.sign("HMAC", k, msg);
    const err = async (f) => { try { await f(); return "ok"; } catch (e) { return e.name + ": " + e.message; } };
    return {
      alg: k.algorithm, jwkKeys: Object.keys(jwk).sort(), alg2: jwk.alg, kLen: Uint8Array.fromBase64(jwk.k, { alphabet: "base64url" }).length,
      verifies: await crypto.subtle.verify("HMAC", back, sig, msg),
      big: (await crypto.subtle.generateKey({ name: "HMAC", hash: "SHA-512" }, false, ["sign"])).algorithm.length,
      errors: [
        await err(() => crypto.subtle.sign("HMAC", back, msg)),
        await err(() => crypto.subtle.importKey("jwk", { ...jwk, alg: "HS512" }, hs, false, ["sign"])),
        await err(() => crypto.subtle.importKey("raw", new Uint8Array(4), { ...hs, length: 8 }, false, ["sign"])),
        await err(() => crypto.subtle.importKey("raw", new Uint8Array(4), hs, false, ["encrypt"])),
      ],
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "alg": { "name": "HMAC", "hash": { "name": "SHA-256" }, "length": 512 },
            "jwkKeys": ["alg", "ext", "k", "key_ops", "kty"], "alg2": "HS256", "kLen": 64,
            "verifies": true, "big": 1024,
            "errors": [
                "InvalidAccessError: The key does not allow sign",
                "DataError: JWK alg HS512 doesn't match SHA-256",
                "DataError: HMAC length doesn't match the key",
                "SyntaxError: Invalid key usage: encrypt",
            ],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_key_import_sign_and_verify_check_their_arguments() {
    let t = setup().await;
    let v = t
        .run(&format!(
            r#"{}
    const err = (f) => {{ try {{ f(); return "no error"; }} catch (e) {{ return e.constructor.name + ": " + e.message; }} }};
    const k = __host_key_import("pem", new TextEncoder().encode(EC_PRIVATE));
    const msg = new Uint8Array([1, 2, 3]);
    const sig = __host_sign("ECDSA", "SHA-256", k.der, msg, "der");
    return {{
      keys: Object.keys(k), type: k.type, kty: k.kty, curve: k.namedCurve,
      verifies: __host_verify("ECDSA", "SHA-256", k.spki, sig, msg, "der"),
      junkSig: __host_verify("ECDSA", "SHA-256", k.spki, new Uint8Array([48, 1]), msg, "der"),
      errors: [
        err(() => __host_key_import("pem", "text")),
        err(() => __host_key_import(1, new Uint8Array(0))),
        err(() => __host_key_import("xml", new Uint8Array(0))),
        err(() => __host_key_import("pem", new Uint8Array(0))),
        err(() => __host_key_import("raw", new Uint8Array(65), "P-256")),
        err(() => __host_key_import("raw", new Uint8Array(65), 256)),
        err(() => __host_sign("RSA-PSS", "SHA-256", k.der, msg, "der")),
        err(() => __host_sign("ECDSA", "SHA-256", k.der, msg, "raw")),
        err(() => __host_sign("ECDSA", "SHA-256", k.spki, msg, "der")),
        err(() => __host_sign("ECDSA", "SHA-256", k.der, "msg", "der")),
        err(() => __host_verify("ECDSA", "SHA-256", k.spki, sig, msg)),
        err(() => __host_verify("RSASSA-PKCS1-v1_5", "SHA-256", k.spki, sig, msg, "der")),
        err(() => __host_verify("ECDSA", "MD5", k.spki, sig, msg, "der")),
      ],
    }};"#,
            key_constants()
        ))
        .await;
    assert_eq!(
        v["keys"],
        json!(["type", "kty", "namedCurve", "der", "spki"])
    );
    assert_eq!(
        (&v["type"], &v["kty"], &v["curve"]),
        (&json!("private"), &json!("EC"), &json!("P-256"))
    );
    assert_eq!(v["verifies"], true);
    assert_eq!(v["junkSig"], false);
    assert_eq!(
        v["errors"],
        json!([
            "TypeError: key data must be a Uint8Array",
            "TypeError: key format must be a string",
            "Error: unsupported key format \"xml\" (pem, spki, pkcs8, pkcs1, sec1, jwk or raw)",
            "Error: invalid PEM key",
            "Error: invalid P-256 point",
            "TypeError: curve must be a string",
            "Error: unsupported signature algorithm \"RSA-PSS\" (RSASSA-PKCS1-v1_5 or ECDSA)",
            "Error: unsupported signature encoding \"raw\" (ieee-p1363 or der)",
            "Error: invalid or unsupported PKCS#8 private key (RSA, P-256 or P-384; encrypted keys aren't supported)",
            "TypeError: data must be a Uint8Array",
            "TypeError: signature encoding must be a string",
            "Error: RSASSA-PKCS1-v1_5 needs an RSA key",
            "Error: unsupported hash \"MD5\" (SHA-1, SHA-256, SHA-384 or SHA-512)",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn host_sleep_and_kv_keys_take_plain_values() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name + ": " + e.message; } };
    ctx.kv.set("b", 1); ctx.kv.set("a", 2);
    const keys = __host_kv_keys();
    const fired = await __host_sleep(1e9, 1);
    return {
      keys, isArray: Array.isArray(keys), fired,
      errors: [err(() => __host_sleep("1", 1)), err(() => __host_sleep(1)), err(() => __host_clear_sleep({}))],
    };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({
            "keys": ["a", "b"], "isArray": true, "fired": "fired",
            "errors": ["TypeError: sleep id must be a number", "TypeError: sleep ms must be a number", "TypeError: sleep id must be a number"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_full_host_function_surface_is_present() {
    let t = setup().await;
    let v = t.run(r#"return Object.getOwnPropertyNames(globalThis).filter((k) => k.startsWith("__host_")).sort();"#).await;
    assert_eq!(v, json!(HOST_FUNCTIONS));
}

#[tokio::test(flavor = "multi_thread")]
async fn host_fetch_takes_and_returns_objects_with_byte_bodies() {
    let t = setup().await;
    let v = t
        .run(
            r#"
      const mk = (url, more) => ({ url, method: "GET", headers: [], body: null, redirect: "follow", ...more });
      const out = await __host_fetch(mk(origin + "/json"));
      const bin = await __host_fetch(mk(origin + "/binary"));
      const none = await __host_fetch(mk(origin + "/status?code=204"));
      const posted = await __host_fetch(mk(origin + "/echo", { method: "POST", body: new Uint8Array([0, 255]), headers: [["x-custom", "c"]] }));
      const rejected = async (r) => { try { await __host_fetch(r); return "resolved"; } catch (e) { return e.constructor.name + ": " + e.message; } };
      return {
        keys: Object.keys(out), out: { ...out, body: [...out.body] },
        bin: [...bin.body], none: none.body, posted: [...posted.body], postedHeaders: posted.headers,
        isU8: out.body instanceof Uint8Array,
        failures: [
          await rejected(mk("http://10.0.0.1/")),
          await rejected(mk(origin + "/json", { redirect: "sideways" })),
          await rejected(undefined),
          await rejected(mk(5)),
          await rejected(mk(origin, { method: null })),
          await rejected(mk(origin, { headers: "x" })),
          await rejected(mk(origin, { headers: [["a"]] })),
          await rejected(mk(origin, { headers: [["a", 1]] })),
          await rejected(mk(origin, { headers: [["bad name", "v"]] })),
          await rejected(mk(origin, { headers: { length: 1e9 } })),
          await rejected(mk(origin, { body: "text" })),
          await rejected(mk(origin, { redirect: undefined })),
        ],
      };"#,
        )
        .await;
    assert_eq!(
        v["keys"],
        json!([
            "status",
            "statusText",
            "url",
            "redirected",
            "headers",
            "body"
        ])
    );
    let out = &v["out"];
    assert_eq!(out["status"], 200);
    assert_eq!(out["statusText"], "OK");
    assert_eq!(out["url"], format!("{}/json", t.target.origin));
    assert_eq!(out["redirected"], false);
    assert_eq!(out["body"], json!(br#"{"hello":"world"}"#.to_vec()));
    let headers = out["headers"].as_array().unwrap();
    assert!(headers.contains(&json!(["x-test", "yes"])));
    assert!(headers.contains(&json!(["content-type", "application/json;charset=utf-8"])));
    assert!(!headers.iter().any(|h| h[0] == "content-length"));
    assert_eq!(v["isU8"], true);
    assert_eq!(v["bin"], json!([0, 255, 128, 7]));
    assert_eq!(v["none"], Value::Null);
    assert_eq!(v["posted"], json!([0, 255]));
    assert!(
        v["postedHeaders"]
            .as_array()
            .unwrap()
            .contains(&json!(["x-custom", "c"]))
    );
    assert_eq!(
        v["failures"],
        json!([
            "Error: host not allowed (10.0.0.1)",
            "Error: invalid redirect mode \"sideways\"",
            "TypeError: fetch request must be an object",
            "TypeError: fetch url must be a string",
            "TypeError: fetch method must be a string",
            "TypeError: fetch headers must be an array of [name, value] pairs",
            "TypeError: header value must be a string",
            "TypeError: header value must be a string",
            "Error: invalid header name: bad name",
            "TypeError: fetch headers must be an array of [name, value] pairs",
            "TypeError: fetch body must be a Uint8Array",
            "TypeError: fetch redirect must be a string",
        ])
    );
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
        // IPv4-mapped IPv6: blocked by the address check itself.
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
            // Answered by the runtime itself; it never reaches the host.
            "allowed",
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
    const bom = await fetch(origin + "/bom");
    const reason = await fetch(origin + "/reason");
    const h = await (await fetch(origin + "/headers", { headers: { "x-a": "1" } })).text();
    return { bom: [...new Uint8Array(await bom.clone().arrayBuffer())], text: await bom.text(), reason: reason.statusText, h };"#,
        )
        .await;
    // The bytes are the server's; text() drops a UTF-8 BOM; the raw reason
    // phrase is kept.
    assert_eq!(v["bom"], json!([0xef, 0xbb, 0xbf, b'h', b'i']));
    assert_eq!(v["text"], "hi");
    assert_eq!(v["reason"], "Totally Fine");
    let h = v["h"].as_str().unwrap();
    assert!(h.contains("x-a: 1"), "{h}");
    assert!(h.contains("user-agent: singlepage-sandbox/"), "{h}");
}
