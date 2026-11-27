//! The runtime's own web APIs against their standards: URL and
//! URLSearchParams (the URL Standard, with vectors from the web-platform-tests
//! `url/resources/urltestdata.json` and `setters_tests.json`), and the
//! classes that replaced npm polyfills.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use serde_json::{Value, json};

/// `[input, base, parts]`: `parts` is null for a parse failure, else
/// `[href, origin, protocol, username, password, host, hostname, port,
/// pathname, search, hash]` (or just `[href]`).
const URL_VECTORS: &str = r##"[
    ["http://example\t.\norg", "http://example.org/foo/bar", ["http://example.org/", "http://example.org", "http:", "", "", "example.org", "example.org", "", "/", "", ""]],
    ["http://f:21/ b ? d # e ", "http://example.org/foo/bar", ["http://f:21/%20b%20?%20d%20#%20e", "http://f:21", "http:", "", "", "f:21", "f", "21", "/%20b%20", "?%20d%20", "#%20e"]],
    ["http://f:999999/c", "http://example.org/foo/bar", null],
    ["http://[1:0::]", "http://example.net/", ["http://[1::]/", "http://[1::]", "http:", "", "", "[1::]", "[1::]", "", "/", "", ""]],
    ["http://user:pass@foo:21/bar;par?b#c", "http://example.org/foo/bar", ["http://user:pass@foo:21/bar;par?b#c", "http://foo:21", "http:", "user", "pass", "foo:21", "foo", "21", "/bar;par", "?b", "#c"]],
    ["http://example.com/foo/%2e%2", null, ["http://example.com/foo/%2e%2", "http://example.com", "http:", "", "", "example.com", "example.com", "", "/foo/%2e%2", "", ""]],
    ["http://example.com////../..", null, ["http://example.com//", "http://example.com", "http:", "", "", "example.com", "example.com", "", "//", "", ""]],
    ["http://www.google.com/foo?bar=baz# \u00bb", null, ["http://www.google.com/foo?bar=baz#%20%C2%BB", "http://www.google.com", "http:", "", "", "www.google.com", "www.google.com", "", "/foo", "?bar=baz", "#%20%C2%BB"]],
    ["http://192.0x00A80001", null, ["http://192.168.0.1/", "http://192.168.0.1", "http:", "", "", "192.168.0.1", "192.168.0.1", "", "/", "", ""]],
    ["http://www/foo%2Ehtml", null, ["http://www/foo%2Ehtml", "http://www", "http:", "", "", "www", "www", "", "/foo%2Ehtml", "", ""]],
    ["https://fa\u00df.ExAmPlE/", null, ["https://xn--fa-hia.example/", "https://xn--fa-hia.example", "https:", "", "", "xn--fa-hia.example", "xn--fa-hia.example", "", "/", "", ""]],
    ["http://\uff05\uff14\uff11.com", "http://other.com/", null],
    ["http://[::127.0.0.1]", "http://example.org/foo/bar", ["http://[::7f00:1]/", "http://[::7f00:1]", "http:", "", "", "[::7f00:1]", "[::7f00:1]", "", "/", "", ""]],
    ["sc://\u00f1.test/", null, ["sc://%C3%B1.test/", "null", "sc:", "", "", "%C3%B1.test", "%C3%B1.test", "", "/", "", ""]],
    ["mailto:example.com/", null, ["mailto:example.com/", "null", "mailto:", "", "", "", "", "", "example.com/", "", ""]],
    ["javascript:/../", null, ["javascript:/", "null", "javascript:", "", "", "", "", "", "/", "", ""]],
    ["blob:https://example.com:443/", null, ["blob:https://example.com:443/", "https://example.com", "blob:", "", "", "", "", "", "https://example.com:443/", "", ""]],
    ["http://a:b@c\\", null, ["http://a:b@c/", "http://c", "http:", "a", "b", "c", "c", "", "/", "", ""]],
    ["http://example.com/foo/../../..", null, ["http://example.com/", "http://example.com", "http:", "", "", "example.com", "example.com", "", "/", "", ""]],
    ["http://1.2.3.4.5", "http://other.com/", null],
    ["https://x/\u0000y", null, ["https://x/%00y"]],
    ["non-special://test:@test/x", null, ["non-special://test@test/x", "null", "non-special:", "test", "", "test", "test", "", "/x", "", ""]],
    ["http://[www.google.com]/", null, null],
    ["http://a b/", null, null]
]"##;
const SETTER_VECTORS: &str = r##"[
    ["protocol", "a://example.net", "", "a://example.net"],
    ["protocol", "a://example.net", "B", "b://example.net"],
    ["host", "sc://x/", "\u0000", "sc://x/"],
    ["host", "sc://x/", "#", "sc:///"],
    ["hostname", "sc://x/", "\t", "sc:///"],
    ["port", "http://example.net", "8080", "http://example.net:8080/"],
    ["port", "https://example.net:4433", "443", "https://example.net/"],
    ["pathname", "mailto:me@example.net", "/foo", "mailto:me@example.net"],
    ["pathname", "foo:/some/path", "", "foo:/"],
    ["search", "https://example.net#nav", "lang=fr", "https://example.net/?lang=fr#nav"],
    ["search", "https://example.net?lang=en-US#nav", "?lang=fr", "https://example.net/?lang=fr#nav"],
    ["hash", "https://example.net", "main", "https://example.net/#main"],
    ["hash", "https://example.net?lang=en-US#nav", "#main", "https://example.net/?lang=en-US#main"],
    ["username", "file:///home/you/index.html", "me", "file:///home/you/index.html"],
    ["password", "file:///home/me/index.html", "secret", "file:///home/me/index.html"]
]"##;

async fn run(env: &Env, body: &str) -> Value {
    env.js("http://unused.test", body).await
}

#[tokio::test(flavor = "multi_thread")]
async fn url_parses_the_wpt_vectors() {
    let env = Env::new();
    let v = run(
        &env,
        &format!(
            r#"
    const KEYS = ["href", "origin", "protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "hash"];
    const bad = [];
    for (const [input, base, parts] of {URL_VECTORS}) {{
      const b = base === null ? undefined : base;
      let u = null;
      try {{ u = new URL(input, b); }} catch (e) {{ if (!(e instanceof TypeError)) bad.push([input, "threw " + e]); }}
      if (URL.canParse(input, b) !== (parts !== null)) bad.push([input, "canParse"]);
      if ((URL.parse(input, b) === null) !== (parts === null)) bad.push([input, "parse"]);
      if (parts === null) {{ if (u) bad.push([input, "parsed as " + u.href]); continue; }}
      if (!u) {{ bad.push([input, "failed"]); continue; }}
      parts.forEach((want, i) => {{ if (u[KEYS[i]] !== want) bad.push([input, KEYS[i], u[KEYS[i]], want]); }});
    }}
    for (const [setter, href, value, want] of {SETTER_VECTORS}) {{
      const u = new URL(href);
      u[setter] = value;
      if (u.href !== want) bad.push([setter, href, value, u.href, want]);
    }}
    return bad;"#
        ),
    )
    .await;
    assert_eq!(v, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn url_follows_web_idl() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { return f(); } catch (e) { return e.constructor.name; } };
    const u = new URL("https://h.test/a?b=1#c");
    return {
      noArgs: err(() => new URL()), symbol: err(() => new URL(Symbol())), bareCall: err(() => URL("https://x")),
      brand: err(() => Object.getOwnPropertyDescriptor(URL.prototype, "href").get.call({})),
      tag: Object.prototype.toString.call(u), keys: Object.keys(u),
      enumerable: Object.getOwnPropertyDescriptor(URL.prototype, "pathname").enumerable,
      string: [String(u), JSON.stringify(u), u.toJSON()],
      lone: new URL("https://h.test/\ud800").pathname,
      baseObject: new URL("x", new URL("https://h.test/a/")).href,
      undefinedBase: new URL("https://h.test", undefined).href,
      invalidBase: err(() => new URL("x", "nope")),
      badHref: err(() => { u.href = "nope"; }), afterBadHref: u.href,
      parse: [URL.parse("https://h.test/x") instanceof URL, URL.parse("nope"), URL.parse("x", "https://h.test/").href],
      sub: (() => { class Mine extends URL {} const m = new Mine("https://h.test/"); return [m instanceof Mine, m.host]; })(),
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "noArgs": "TypeError", "symbol": "TypeError", "bareCall": "TypeError", "brand": "TypeError",
            "tag": "[object URL]", "keys": [], "enumerable": true,
            "string": ["https://h.test/a?b=1#c", r#""https://h.test/a?b=1#c""#, "https://h.test/a?b=1#c"],
            "lone": "/%EF%BF%BD",
            "baseObject": "https://h.test/a/x",
            "undefinedBase": "https://h.test/",
            "invalidBase": "TypeError",
            "badHref": "TypeError", "afterBadHref": "https://h.test/a?b=1#c",
            "parse": [true, null, "https://h.test/x"],
            "sub": [true, "h.test"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn url_search_params_parse_serialize_and_mutate() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { return f(); } catch (e) { return e.constructor.name; } };
    const list = (p) => [...p];
    const p = new URLSearchParams("?a=1&b=2&a=3&c");
    p.delete("a", "3");
    const s = new URLSearchParams("z=1&a=2&z=0&b=3");
    s.sort();
    const live = new URLSearchParams("a=1&b=2");
    const seen = [];
    for (const [k] of live) { seen.push(k); if (k === "a") live.append("c", "3"); }
    const set = new URLSearchParams("a=1&b=2&a=3&a=4");
    set.set("a", "x");
    return {
      parsed: list(new URLSearchParams("a=b+c&%zz=%e2%82%ac&&=&x&a=%ff")),
      encoded: new URLSearchParams([["a b", "&=+?#/~!*'()é😀"], ["\ud800", "x"]]).toString(),
      record: list(new URLSearchParams({ b: "1", a: 2 })),
      copy: list(new URLSearchParams(new URLSearchParams("x=1&x=2"))),
      fromMap: list(new URLSearchParams(new Map([["m", "1"]]))),
      badPair: err(() => new URLSearchParams([["a"]])), notPair: err(() => new URLSearchParams([1])),
      symbolKey: err(() => new URLSearchParams({ [Symbol()]: "x" })),
      deleted: list(p), has: [p.has("a"), p.has("a", "3"), p.has("c", ""), p.has("nope")],
      get: [p.get("a"), p.get("nope"), p.getAll("a")], size: p.size,
      sorted: s.toString(), seen, set: set.toString(),
      missing: [err(() => p.append("a")), err(() => p.get())],
      empty: [new URLSearchParams().toString(), new URLSearchParams("").size, new URLSearchParams(undefined).size, new URLSearchParams(null).toString()],
      tag: Object.prototype.toString.call(p), iter: URLSearchParams.prototype[Symbol.iterator] === URLSearchParams.prototype.entries,
      forEach: (() => { const out = []; new URLSearchParams("a=1&b=2").forEach((v, k, o) => out.push(k + v + (o instanceof URLSearchParams))); return out; })(),
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "parsed": [["a", "b c"], ["%zz", "€"], ["", ""], ["x", ""], ["a", "\u{fffd}"]],
            "encoded": "a+b=%26%3D%2B%3F%23%2F%7E%21*%27%28%29%C3%A9%F0%9F%98%80&%EF%BF%BD=x",
            "record": [["b", "1"], ["a", "2"]],
            "copy": [["x", "1"], ["x", "2"]],
            "fromMap": [["m", "1"]],
            "badPair": "TypeError", "notPair": "TypeError", "symbolKey": "TypeError",
            "deleted": [["a", "1"], ["b", "2"], ["c", ""]],
            "has": [true, false, true, false],
            "get": ["1", null, ["1"]], "size": 3,
            "sorted": "a=2&b=3&z=1&z=0",
            "seen": ["a", "b", "c"],
            "set": "a=x&b=2",
            "missing": ["TypeError", "TypeError"],
            "empty": ["", 0, 0, "null="],
            "tag": "[object URLSearchParams]", "iter": true,
            "forEach": ["a1true", "b2true"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn url_and_its_search_params_stay_in_step() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const u = new URL("https://h.test/p?a=1#f");
    const sp = u.searchParams;
    sp.append("b", "x y");
    const afterAppend = u.href;
    u.search = "?c=3";
    const afterSearch = [...sp];
    u.href = "https://other.test/?d=4";
    const afterHref = [...sp];
    sp.delete("d");
    const emptied = u.href;
    u.hash = "";
    return { afterAppend, afterSearch, afterHref, emptied, same: u.searchParams === sp, final: u.href, pathSet: (() => { u.pathname = "/a b"; return u.search; })() };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "afterAppend": "https://h.test/p?a=1&b=x+y#f",
            "afterSearch": [["c", "3"]],
            "afterHref": [["d", "4"]],
            "emptied": "https://other.test/",
            "same": true,
            "final": "https://other.test/",
            "pathSet": "",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn event_target_dispatches_as_the_dom_standard_says() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { return f(); } catch (e) { return e.name; } };
    const t = new EventTarget();
    const log = [];
    const a = (e) => log.push(["a", e.eventPhase, e.target === t, e.currentTarget === t, this === undefined]);
    t.addEventListener("x", a);
    t.addEventListener("x", a); // a duplicate is ignored
    t.addEventListener("x", function (e) { log.push(["capture", this === t]); }, { capture: true });
    t.addEventListener("x", { handleEvent(e) { log.push(["object", this !== t]); } });
    t.addEventListener("x", () => log.push(["once"]), { once: true });
    t.addEventListener("x", null);
    const e = new Event("x", { cancelable: true });
    const first = t.dispatchEvent(e);
    t.dispatchEvent(new Event("x"));
    t.removeEventListener("x", a);
    const after = [];
    t.addEventListener("y", (e) => { after.push(1); e.stopImmediatePropagation(); });
    t.addEventListener("y", () => after.push(2));
    t.dispatchEvent(new Event("y"));
    t.addEventListener("z", (e) => e.preventDefault());
    t.addEventListener("z", (e) => { e.preventDefault(); after.push(e.defaultPrevented); }, { passive: true });
    const canceled = t.dispatchEvent(new Event("z", { cancelable: true }));
    t.addEventListener("boom", () => { throw new Error("listener failed"); });
    t.addEventListener("boom", () => after.push("still runs"));
    t.dispatchEvent(new Event("boom"));
    const nested = new Event("n");
    let reentry = null;
    t.addEventListener("n", () => { reentry = err(() => t.dispatchEvent(nested)); });
    t.dispatchEvent(nested);
    const ctl = new AbortController();
    t.addEventListener("s", () => after.push("signal"), { signal: ctl.signal });
    ctl.abort();
    t.dispatchEvent(new Event("s"));
    class Ping extends Event { constructor() { super("ping"); this.extra = 1; } }
    let ping = null;
    t.addEventListener("ping", (e) => { ping = [e instanceof Ping, e.extra, e.type]; });
    t.dispatchEvent(new Ping());
    return {
      log, first, after, canceled, reentry, ping,
      state: [e.eventPhase, e.currentTarget, e.target === t, e.defaultPrevented, e.composedPath().length],
      fresh: (() => { const f = new Event("f"); return [f.type, f.bubbles, f.cancelable, f.composed, f.isTrusted, f.target, f.eventPhase, typeof f.timeStamp, f.returnValue]; })(),
      consts: [Event.NONE, Event.AT_TARGET, Event.prototype.BUBBLING_PHASE],
      unforgeable: Object.getOwnPropertyDescriptor(new Event("u"), "isTrusted").configurable,
      errors: [err(() => new Event()), err(() => Event("x")), err(() => t.dispatchEvent({ type: "x" })), err(() => t.addEventListener("x", 5)), err(() => t.addEventListener("x", a, { signal: {} }))],
      tags: [Object.prototype.toString.call(t), Object.prototype.toString.call(e)],
      logged: ctx.console !== undefined,
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "log": [["capture", true], ["a", 2, true, true, true], ["object", true], ["once"], ["capture", true], ["a", 2, true, true, true], ["object", true]],
            "first": true,
            "after": [1, true, "still runs"],
            "canceled": false,
            "reentry": "InvalidStateError",
            "ping": [true, 1, "ping"],
            "state": [0, null, true, false, 0],
            "fresh": ["f", false, false, false, false, null, 0, "number", true],
            "consts": [0, 2, 3],
            "unforgeable": false,
            "errors": ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
            "tags": ["[object EventTarget]", "[object Event]"],
            "logged": true,
        })
    );
    let logs = env.host.logs();
    assert!(
        logs.iter()
            .any(|l| l.level == "error" && l.message.contains("listener failed")),
        "{logs:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn abort_signals_follow_the_dom_standard() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { return f(); } catch (e) { return e.name; } };
    const order = [];
    const c = new AbortController();
    const s = c.signal;
    s.onabort = (e) => order.push(["onabort", e.type, this === undefined]);
    s.addEventListener("abort", (e) => order.push(["listener", e.target === s, s.aborted]));
    const dep = AbortSignal.any([s]);
    const dep2 = AbortSignal.any([dep, new AbortController().signal]);
    dep.addEventListener("abort", () => order.push(["dep", dep.reason]));
    dep2.addEventListener("abort", () => order.push(["dep2", dep2.reason]));
    c.abort("why");
    c.abort("again");
    const t = AbortSignal.timeout(10);
    const timedOut = await new Promise((r) => t.addEventListener("abort", () => r([t.reason.name, t.reason instanceof DOMException])));
    const pre = AbortSignal.abort();
    const custom = AbortSignal.abort(42);
    return {
      order, reason: s.reason, aborted: s.aborted,
      defaultReason: [pre.reason.name, pre.reason.message, pre.reason.code, pre.aborted],
      custom: custom.reason,
      anyAborted: [AbortSignal.any([custom]).aborted, AbortSignal.any([custom]).reason],
      timedOut,
      throwIf: [err(() => pre.throwIfAborted()), err(() => new AbortController().signal.throwIfAborted()) ?? "none"],
      throwCustom: (() => { try { custom.throwIfAborted(); } catch (e) { return e; } })(),
      errors: [err(() => new AbortSignal()), err(() => AbortSignal.timeout(-1)), err(() => AbortSignal.timeout(Infinity)), err(() => AbortSignal.any([{}])), err(() => AbortSignal.timeout())],
      kinds: [s instanceof EventTarget, Object.prototype.toString.call(s), Object.prototype.toString.call(c), new AbortController().signal.onabort],
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "order": [["onabort", "abort", true], ["listener", true, true], ["dep", "why"], ["dep2", "why"]],
            "reason": "why",
            "aborted": true,
            "defaultReason": ["AbortError", "This operation was aborted", 20, true],
            "custom": 42,
            "anyAborted": [true, 42],
            "timedOut": ["TimeoutError", true],
            "throwIf": ["AbortError", "none"],
            "throwCustom": 42,
            "errors": ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
            "kinds": [true, "[object AbortSignal]", "[object AbortController]", null],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_clone_follows_the_html_standard() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return [e.name, e instanceof DOMException]; } };
    const shared = { n: 1 };
    const buf = new ArrayBuffer(8);
    const src = {
      prims: [undefined, null, true, 1.5, -0, NaN, 10n, "s"],
      wrappers: [new Boolean(false), new Number(2), new String("w"), Object(3n)],
      date: new Date(5), re: /a+/gi, holes: [1, , 3], extra: Object.assign([1], { k: "v" }),
      map: new Map([[shared, shared]]), set: new Set([shared]), a: shared, b: shared,
      views: [new Uint8Array(buf, 1, 2), new DataView(buf, 4), new Float64Array([1.5])],
      err: new RangeError("bad"), dom: new DOMException("gone", "AbortError"),
      inst: new (class Point { constructor() { this.x = 1; } })(),
    };
    src.self = src;
    Object.defineProperty(src, "hidden", { value: 1, enumerable: false });
    const c = structuredClone(src);
    const t = new ArrayBuffer(4);
    new Uint8Array(t)[0] = 9;
    const moved = structuredClone({ t }, { transfer: [t] });
    const kept = new ArrayBuffer(2);
    const failedTransfer = err(() => structuredClone({ kept, f() {} }, { transfer: [kept] }));
    return {
      prims: c.prims.map((x) => (typeof x === "bigint" ? x.toString() + "n" : Object.is(x, -0) ? "-0" : Number.isNaN(x) ? "NaN" : x)),
      wrappers: c.wrappers.map((w) => [typeof w, String(w.valueOf())]),
      date: [c.date instanceof Date, c.date.getTime(), c.date !== src.date],
      re: [c.re.source, c.re.flags, c.re !== src.re],
      holes: [c.holes.length, 1 in c.holes, c.extra.k],
      identity: [c.self === c, c.a === c.b, c.a !== shared, c.map.keys().next().value === c.a, c.set.has(c.a)],
      views: [c.views[0].buffer === c.views[1].buffer, c.views[0].byteOffset, c.views[0].length, c.views[1].byteOffset, c.views[2][0], c.views[0].buffer !== buf],
      err: [c.err instanceof RangeError, c.err.message, c.err !== src.err],
      dom: [c.dom instanceof DOMException, c.dom.name, c.dom.message],
      inst: [Object.getPrototypeOf(c.inst) === Object.prototype, c.inst.x],
      hidden: "hidden" in c,
      subclass: (() => { class Bytes extends Uint8Array {} const b = structuredClone(new Bytes([7])); return [b instanceof Uint8Array, b instanceof Bytes, b[0]]; })(),
      transfer: [t.byteLength, t.detached, moved.t.byteLength, new Uint8Array(moved.t)[0]],
      failedTransfer, keptAfterFailure: kept.detached,
      errors: {
        fn: err(() => structuredClone(() => 1)), sym: err(() => structuredClone(Symbol())),
        weak: err(() => structuredClone(new WeakMap())), promise: err(() => structuredClone(Promise.resolve())),
        url: err(() => structuredClone(new URL("https://h.test"))), nested: err(() => structuredClone({ deep: [{ f: Math.max }] })),
        twice: err(() => structuredClone(null, { transfer: [t, t] })), notBuffer: err(() => structuredClone(null, { transfer: [new Uint8Array(1)] })),
        none: (() => { try { structuredClone(); } catch (e) { return e.name; } })(),
      },
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "prims": [null, null, true, 1.5, "-0", "NaN", "10n", "s"],
            "wrappers": [["object", "false"], ["object", "2"], ["object", "w"], ["object", "3"]],
            "date": [true, 5, true],
            "re": ["a+", "gi", true],
            "holes": [3, false, "v"],
            "identity": [true, true, true, true, true],
            "views": [true, 1, 2, 4, 1.5, true],
            "err": [true, "bad", true],
            "dom": [true, "AbortError", "gone"],
            "inst": [true, 1],
            "hidden": false,
            "subclass": [true, false, 7],
            "transfer": [0, true, 4, 9],
            "failedTransfer": ["DataCloneError", true],
            "keptAfterFailure": false,
            "errors": {
                "fn": ["DataCloneError", true], "sym": ["DataCloneError", true],
                "weak": ["DataCloneError", true], "promise": ["DataCloneError", true],
                "url": ["DataCloneError", true], "nested": ["DataCloneError", true],
                "twice": ["DataCloneError", true], "notBuffer": ["DataCloneError", true],
                "none": "TypeError",
            },
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn headers_follow_the_fetch_standard() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name; } };
    const h = new Headers([["B", " 2 "], ["a", "1"], ["Set-Cookie", "x=1"], ["b", "3"], ["set-cookie", "y=2"]]);
    const seen = [];
    const live = new Headers({ a: "1", c: "3" });
    for (const [k] of live) { seen.push(k); if (k === "a") live.set("b", "2"); }
    const set = new Headers([["a", "1"], ["b", "2"], ["a", "3"]]);
    set.set("A", "x");
    return {
      list: [...h], get: [h.get("b"), h.get("SET-COOKIE"), h.get("nope")], cookies: h.getSetCookie(),
      has: [h.has("A"), h.has("z")], keys: [...h.keys()], values: [...h.values()],
      record: [...new Headers({ "X-B": "1", "x-a": 2 })], copy: [...new Headers(h)].length,
      seen, set: [...set],
      forEach: (() => { const out = []; new Headers({ a: "1" }).forEach((v, k, o) => out.push([k, v, o instanceof Headers])); return out; })(),
      deleted: (() => { const d = new Headers(h); d.delete("set-cookie"); return d.getSetCookie(); })(),
      invalid: [err(() => new Headers({ "bad name": "x" })), err(() => new Headers({ a: "x\ny" })), err(() => new Headers({ a: "Ā" })), err(() => new Headers([["a"]])), err(() => new Headers("a")), err(() => h.get()), err(() => h.append("a"))],
      latin1: new Headers({ a: "é" }).get("a"),
      tag: Object.prototype.toString.call(h), iter: Headers.prototype[Symbol.iterator] === Headers.prototype.entries,
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "list": [["a", "1"], ["b", "2, 3"], ["set-cookie", "x=1"], ["set-cookie", "y=2"]],
            "get": ["2, 3", "x=1, y=2", null], "cookies": ["x=1", "y=2"],
            "has": [true, false], "keys": ["a", "b", "set-cookie", "set-cookie"], "values": ["1", "2, 3", "x=1", "y=2"],
            "record": [["x-a", "2"], ["x-b", "1"]], "copy": 4,
            "seen": ["a", "b", "c"], "set": [["a", "x"], ["b", "2"]],
            "forEach": [["a", "1", true]],
            "deleted": [],
            "invalid": ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
            "latin1": "\u{e9}",
            "tag": "[object Headers]", "iter": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn responses_follow_the_fetch_standard() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = async (f) => { try { await f(); return "no error"; } catch (e) { return e.constructor.name; } };
    const r = new Response("﻿hé", { status: 201, statusText: "Made", headers: { "x-a": "1" } });
    const c = r.clone();
    const text = await r.text();
    const used = [r.bodyUsed, await err(() => r.text()), await err(() => r.clone()), c.bodyUsed];
    const bytes = [...await c.bytes()];
    const empty = new Response();
    const j = Response.json({ a: 1 }, { status: 202, headers: { "x-j": "1" } });
    const redirect = Response.redirect("https://h.test/next", 307);
    const e = Response.error();
    const ab = new Response(new Uint8Array([1, 2, 3]).subarray(1));
    const src = new Uint8Array([5]);
    const copied = new Response(src);
    src[0] = 6;
    return {
      r: [r.status, r.statusText, r.ok, r.type, r.url, r.redirected, r.headers.get("content-type"), r.body],
      text, used, bytes,
      empty: [empty.status, await empty.text(), empty.bodyUsed, [...empty.headers].length],
      json: [j.status, j.headers.get("content-type"), j.headers.get("x-j"), await j.json()],
      jsonType: Response.json(1, { headers: { "content-type": "text/x" } }).headers.get("content-type"),
      redirect: [redirect.status, redirect.headers.get("location"), await err(() => redirect.headers.set("x", "1"))],
      error: [e.type, e.status, e.ok, await err(() => e.headers.append("x", "1"))],
      ab: [...new Uint8Array(await ab.arrayBuffer())], copied: [...await copied.bytes()],
      form: (await new Response(new URLSearchParams("a=b c"))).headers.get("content-type"),
      badJson: await err(() => new Response("{").json()),
      invalid: [
        await err(() => new Response("x", { status: 199 })), await err(() => new Response("x", { status: 600 })),
        await err(() => new Response("x", { status: 204 })), await err(() => new Response(null, { statusText: "a\nb" })),
        await err(() => Response.redirect("https://h.test", 200)), await err(() => Response.redirect("/relative")),
        await err(() => Response.json(undefined)), await err(() => new Response("x").blob()),
        await err(() => new Response("x").formData()), await err(() => new Response(new FormData())),
        await err(() => Response.prototype.text.call({})),
      ],
      nullBody: [new Response(null, { status: 204 }).status, await new Response(undefined, { status: 304 }).text()],
      proto: Object.getPrototypeOf(Response.prototype) === Object.prototype,
      tag: Object.prototype.toString.call(r),
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "r": [201, "Made", true, "default", "", false, "text/plain;charset=UTF-8", null],
            "text": "hé",
            "used": [true, "TypeError", "TypeError", false],
            "bytes": [0xef, 0xbb, 0xbf, b'h', 0xc3, 0xa9],
            "empty": [200, "", false, 0],
            "json": [202, "application/json", "1", { "a": 1 }],
            "jsonType": "text/x",
            "redirect": [307, "https://h.test/next", "TypeError"],
            "error": ["error", 0, false, "TypeError"],
            "ab": [2, 3], "copied": [5],
            "form": "application/x-www-form-urlencoded;charset=UTF-8",
            "badJson": "SyntaxError",
            "invalid": ["RangeError", "RangeError", "TypeError", "TypeError", "RangeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
            "nullBody": [204, ""],
            "proto": true,
            "tag": "[object Response]",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_follow_the_fetch_standard() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name; } };
    const ctl = new AbortController();
    const r = new Request(new URL("https://h.test/p?q#frag"), { method: "post", body: "hi", headers: { "x-a": "1" }, signal: ctl.signal, redirect: "manual" });
    const c = r.clone();
    const copy = new Request(r, { headers: { "x-b": "2" } });
    ctl.abort("stop");
    return {
      r: [r.url, r.method, r.headers.get("content-type"), r.headers.get("x-a"), r.redirect, r.mode, r.credentials, r.cache, r.referrer, r.destination, r.keepalive, r.duplex, r.body],
      methods: ["get", "Delete", "patch", "options", "MiXeD"].map((m) => new Request("https://h.test", { method: m }).method),
      clone: [await c.text(), c.signal !== r.signal, c.signal.aborted, c.signal.reason],
      copy: [copy.headers.get("x-b"), copy.headers.get("x-a"), r.bodyUsed, await copy.text(), copy.signal.aborted],
      reuse: err(() => new Request(r)),
      defaults: (() => { const d = new Request("https://h.test"); return [d.method, d.signal instanceof AbortSignal, d.signal.aborted, d.bodyUsed]; })(),
      invalid: [
        err(() => new Request("/relative")), err(() => new Request("https://u:p@h.test/")),
        err(() => new Request("https://h.test", { method: "CONNECT" })), err(() => new Request("https://h.test", { method: "bad method" })),
        err(() => new Request("https://h.test", { body: "x" })), err(() => new Request("https://h.test", { method: "HEAD", body: "x" })),
        err(() => new Request("https://h.test", { redirect: "nope" })), err(() => new Request("https://h.test", { signal: {} })),
        err(() => new Request()),
      ],
      proto: Object.getPrototypeOf(Request.prototype) === Object.prototype,
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "r": ["https://h.test/p?q#frag", "POST", "text/plain;charset=UTF-8", "1", "manual", "cors", "same-origin", "default", "about:client", "", false, "half", null],
            "methods": ["GET", "DELETE", "patch", "OPTIONS", "MiXeD"],
            "clone": ["hi", true, true, "stop"],
            "copy": ["2", null, true, "hi", true],
            "reuse": "TypeError",
            "defaults": ["GET", true, false, false],
            "invalid": ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
            "proto": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_and_its_classes_compile_on_first_use() {
    let env = Env::new();
    // The driver handles a plain return value, a descriptor and structuredClone
    // without compiling them.
    env.write(
        "server/untouched.js",
        r#"export default () => { structuredClone({ a: [1] }); return { headers: { a: "1" }, body: ["fetch", "Headers", "Request", "Response"].map((n) => typeof Object.getOwnPropertyDescriptor(globalThis, n).get) }; };"#,
    );
    assert_eq!(
        env.ok("server/untouched.js", json!({})).await,
        json!({ "headers": { "a": "1" }, "body": ["function", "function", "function", "function"] })
    );
    let v = run(
        &env,
        r#"
    const before = Object.getOwnPropertyDescriptor(globalThis, "Response");
    const h = new Headers({ a: "1" });
    const after = ["fetch", "Headers", "Request", "Response"].map((n) => "value" in Object.getOwnPropertyDescriptor(globalThis, n));
    const same = [ctx.fetch === fetch, new Response("x") instanceof Response, h instanceof Headers];
    globalThis.Request = 1;
    return { lazy: [typeof before.get, before.enumerable], after, same, replaced: Request === 1, keys: Object.keys(globalThis).includes("Headers") };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({ "lazy": ["function", false], "after": [false, true, false, false], "same": [true, true, true], "replaced": true, "keys": false })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_takes_its_body_only_once_nothing_can_throw() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const err = async (f) => { try { await f(); return "no error"; } catch (e) { return e.constructor.name; } };
    const post = () => new Request("https://h.test/", { method: "POST", body: "payload" });
    // A constructor that throws leaves its input usable.
    const a = post();
    const failed = [
      await err(() => new Request(a, { method: "GET" })),
      await err(() => new Request(a, { method: "HEAD", body: null })),
      await err(() => new Request(a, { redirect: "nope" })),
    ];
    const aAfter = [a.bodyUsed, await a.text()];
    // A Request as init hands over its body, as its body stream would.
    const b = post();
    const viaInit = new Request("https://other.test/", b);
    const viaInitOut = [viaInit.url, viaInit.method, b.bodyUsed, await viaInit.text()];
    const usedInit = await err(() => new Request("https://other.test/", b));
    // An init body wins over the input's, which is left alone.
    const c = post();
    const replaced = new Request(c, { body: "other" });
    // The documented way to pass a response through without body streams.
    const upstream = new Response("up", { status: 201, statusText: "Made", headers: { "x-u": "1" } });
    const passed = new Response(await upstream.arrayBuffer(), upstream);
    const passedOut = [passed.status, passed.statusText, passed.headers.get("x-u"), await passed.text()];
    return { failed, aAfter, viaInitOut, usedInit, replaced: [await replaced.text(), c.bodyUsed], passedOut };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "failed": ["TypeError", "TypeError", "TypeError"],
            "aAfter": [false, "payload"],
            "viaInitOut": ["https://other.test/", "POST", true, "payload"],
            "usedInit": "TypeError",
            "replaced": ["other", false],
            "passedOut": [201, "Made", "1", "up"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_answers_data_urls_itself() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const get = async (u) => {
      try {
        const r = await fetch(u);
        return [r.status, r.statusText, r.headers.get("content-type"), await r.text()];
      } catch (e) { return e.constructor.name; }
    };
    const bytes = await (await fetch("data:application/octet-stream;base64,AP+A")).bytes();
    return {
      plain: await get("data:,Hello%2C%20World!"),
      typed: await get("data:text/html;charset=utf-8,<b>hi</b>#ignored"),
      base64: await get("data:text/plain;base64,aGk="),
      base64Loose: await get("data:;BASE64, aG k"),
      badMime: await get("data:nonsense,x"),
      utf8: await get("data:text/plain;charset=utf-8,caf%C3%A9"),
      bytes: [...bytes],
      badBase64: await get("data:;base64,a"),
      noComma: await get("data:text/plain"),
      url: (await fetch("data:,x")).url,
      post: await get(new Request("data:,posted", { method: "POST", body: "ignored" })),
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "plain": [200, "OK", "text/plain;charset=US-ASCII", "Hello, World!"],
            "typed": [200, "OK", "text/html;charset=utf-8", "<b>hi</b>"],
            "base64": [200, "OK", "text/plain", "hi"],
            // The type is empty once ";BASE64" is removed, so it falls back.
            "base64Loose": [200, "OK", "text/plain;charset=US-ASCII", "hi"],
            "badMime": [200, "OK", "text/plain;charset=US-ASCII", "x"],
            "utf8": [200, "OK", "text/plain;charset=utf-8", "caf\u{e9}"],
            "bytes": [0, 255, 128],
            "badBase64": "TypeError",
            "noComma": "TypeError",
            "url": "data:,x",
            "post": [200, "OK", "text/plain;charset=US-ASCII", "posted"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_events_carry_detail_and_errors_clone_their_cause() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const t = new EventTarget();
    let seen;
    t.addEventListener("ping", (e) => { seen = [e.type, e.detail, e instanceof Event, e.cancelable]; });
    t.dispatchEvent(new CustomEvent("ping", { detail: { n: 1 }, cancelable: true }));
    const bare = new CustomEvent("x");
    bare.initCustomEvent("y", true, false, 42);

    const inner = new RangeError("inner");
    const outer = new TypeError("outer", { cause: inner });
    const c = structuredClone(outer);
    const loop = new Error("loop");
    loop.cause = loop;
    const lc = structuredClone(loop);
    return {
      seen,
      bare: [bare.type, bare.bubbles, bare.detail, String(bare), Object.prototype.toString.call(bare)],
      cause: [c.cause instanceof RangeError, c.cause.message, c.cause !== inner, Object.hasOwn(structuredClone(new Error("x")), "cause")],
      loop: lc.cause === lc,
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "seen": ["ping", { "n": 1 }, true, true],
            "bare": ["y", true, 42, "[object CustomEvent]", "[object CustomEvent]"],
            "cause": [true, "inner", true, false],
            "loop": true,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn intl_segmenter_splits_graphemes_words_and_sentences() {
    let env = Env::new();
    let v = run(
        &env,
        r#"
    const list = (granularity, text) => [...new Intl.Segmenter("en", { granularity }).segment(text)];
    const family = "\u{1F468}‍\u{1F469}‍\u{1F467}";
    const words = list("word", "Hi, there 42!");
    const segments = new Intl.Segmenter(undefined, { granularity: "word" }).segment("Hi, there");
    const lone = list("grapheme", "a\uD83Db");
    const thrown = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name; } };
    return {
      globals: [typeof __host_segment, Object.keys(globalThis).includes("Intl"), String(Intl), String(new Intl.Segmenter())],
      graphemes: list("grapheme", "é" + family + "a").map((s) => [s.segment.length, s.index, "isWordLike" in s]),
      words: words.map((s) => [s.segment, s.index, s.isWordLike]),
      input: words[0].input,
      sentences: list("sentence", "One. Two? Three").map((s) => s.segment),
      empty: list("word", "").length,
      containing: [segments.containing(0).segment, segments.containing(5).segment, segments.containing(5).index, segments.containing(8.9).segment, segments.containing().segment, segments.containing(9), segments.containing(-1)].map((x) => (x === undefined ? null : x)),
      lone: lone.map((s) => s.segment.length),
      loneKept: lone[1].segment === "\uD83D",
      iterator: [Object.prototype.toString.call(segments[Symbol.iterator]()), typeof segments[Symbol.iterator]().map],
      resolved: [new Intl.Segmenter().resolvedOptions(), new Intl.Segmenter(["en-gb", "fr"], { granularity: "sentence" }).resolvedOptions(), new Intl.Segmenter("zh-hant-tw").resolvedOptions().locale],
      supported: Intl.Segmenter.supportedLocalesOf(["EN-us", "en-US", "de"]),
      errors: [
        thrown(() => Intl.Segmenter()),
        thrown(() => new Intl.Segmenter("en", { granularity: "line" })),
        thrown(() => new Intl.Segmenter("not a locale")),
        thrown(() => new Intl.Segmenter(null)),
        thrown(() => new Intl.Segmenter("en", null)),
        thrown(() => Intl.Segmenter.prototype.segment.call({}, "x")),
      ],
    };"#,
    )
    .await;
    assert_eq!(
        v,
        json!({
            "globals": ["undefined", false, "[object Intl]", "[object Intl.Segmenter]"],
            "graphemes": [[2, 0, false], [8, 2, false], [1, 10, false]],
            "words": [["Hi", 0, true], [",", 2, false], [" ", 3, false], ["there", 4, true], [" ", 9, false], ["42", 10, true], ["!", 12, false]],
            "input": "Hi, there 42!",
            "sentences": ["One. ", "Two? ", "Three"],
            "empty": 0,
            "containing": ["Hi", "there", 4, "there", "Hi", null, null],
            "lone": [1, 1, 1],
            "loneKept": true,
            "iterator": ["[object Segmenter String Iterator]", "function"],
            "resolved": [
                { "locale": "en", "granularity": "grapheme" },
                { "locale": "en-GB", "granularity": "sentence" },
                "zh-Hant-TW",
            ],
            "supported": ["en-US", "de"],
            "errors": ["TypeError", "RangeError", "RangeError", "TypeError", "TypeError", "TypeError"],
        })
    );
}
