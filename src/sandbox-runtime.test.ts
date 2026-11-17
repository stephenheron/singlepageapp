import { test, expect, afterAll, beforeAll } from "bun:test";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { createHash, createHmac } from "node:crypto";
import { runModule, __allowFetchHostsForTests, __poolSnapshot } from "./sandbox.ts";
import { SITES_DIR } from "./config.ts";

// The web-platform runtime (sandbox-runtime/) and the standard fetch, exercised inside the
// real QuickJS sandbox.

const SITE = "_sandbox_runtime_test_site";
let server: ReturnType<typeof Bun.serve>;
let origin: string;

beforeAll(() => {
  server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      const url = new URL(req.url);
      switch (url.pathname) {
        case "/json":
          return Response.json({ hello: "world" }, { headers: { "x-test": "yes" } });
        case "/echo": {
          const body = new Uint8Array(await req.arrayBuffer());
          return new Response(body, {
            headers: {
              "x-method": req.method,
              "x-content-type": req.headers.get("content-type") ?? "",
              "x-custom": req.headers.get("x-custom") ?? "",
            },
          });
        }
        case "/binary":
          return new Response(new Uint8Array([0, 255, 128, 7]));
        case "/redirect":
          return new Response(null, { status: 302, headers: { location: "/json" } });
        case "/cookies": {
          const h = new Headers();
          h.append("set-cookie", "a=1; Path=/");
          h.append("set-cookie", "b=2; Path=/");
          return new Response("ok", { headers: h });
        }
        case "/slow":
          await Bun.sleep(2_000);
          return new Response("late");
        case "/gzip":
          return new Response(Bun.gzipSync(new TextEncoder().encode("squashed")), {
            headers: { "content-encoding": "gzip" },
          });
      }
      return new Response("nope", { status: 404 });
    },
  });
  origin = `http://127.0.0.1:${server.port}`;
  __allowFetchHostsForTests([`127.0.0.1:${server.port}`]);
});

afterAll(() => {
  __allowFetchHostsForTests([]);
  server.stop(true);
  rmSync(join(SITES_DIR, SITE), { recursive: true, force: true });
});

let n = 0;
/** Run `body` (the inside of an async handler, returning a JSON-able value) in the sandbox. */
async function run(body: string, deadlineMs = 5000): Promise<any> {
  const rel = `server/t${n++}.js`;
  await Bun.write(join(SITES_DIR, SITE, rel), `export default async (req, ctx) => { ${body} };`);
  const r = await runModule(SITE, rel, { origin }, { deadlineMs });
  if (!r.ok) throw new Error(r.error);
  return r.value;
}

test("URL and URLSearchParams", async () => {
  const v = await run(`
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
    };`);
  expect(v).toEqual({
    // Same as Bun's own URL: touching searchParams re-serialises the query.
    href: (() => {
      const u = new URL("/a/b?x=1&y=two words#frag", "https://user:pw@example.com:8080");
      u.searchParams.append("z", "3&4");
      u.hostname = "other.test";
      return u.href;
    })(),
    origin: "https://other.test:8080",
    host: "other.test:8080",
    pathname: "/a/b",
    hash: "#frag",
    y: "two words",
    params: "e=&q=a%2Bb+c",
    rel: "https://h.test/a/c",
    invalid: "TypeError",
    canParse: [true, false],
    entries: [["a", "1"], ["a", "2"], ["b", " "]],
    json: '{"u":"https://x.test/p"}',
  });
});

test("TextEncoder / TextDecoder / atob / btoa", async () => {
  const v = await run(`
    const s = "héllo 👋 世界";
    const bytes = new TextEncoder().encode(s);
    const d = new TextDecoder();
    // Streamed in 1-byte chunks, split mid-character.
    let streamed = "";
    for (let i = 0; i < bytes.length; i++) streamed += d.decode(bytes.subarray(i, i + 1), { stream: true });
    streamed += d.decode();
    let fatal = null;
    try { new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array([0xff])); } catch (e) { fatal = e.constructor.name; }
    return {
      len: bytes.length, round: new TextDecoder().decode(bytes), streamed,
      lossy: new TextDecoder().decode(new Uint8Array([0x61, 0xff, 0x62])), fatal,
      b64: btoa("hi!\\u00ff"), back: atob("aGkh/w=="),
    };`);
  expect(v).toEqual({
    len: Buffer.byteLength("héllo 👋 世界"),
    round: "héllo 👋 世界",
    streamed: "héllo 👋 世界",
    lossy: "a�b",
    fatal: "TypeError",
    b64: Buffer.from("hi!ÿ", "latin1").toString("base64"),
    back: "hi!ÿ",
  });
});

test("crypto: randomness, digest and HMAC", async () => {
  const v = await run(`
    const hex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
    const enc = new TextEncoder();
    const key = await crypto.subtle.importKey("raw", enc.encode("secret"), { name: "HMAC", hash: "SHA-256" }, false, ["sign", "verify"]);
    const sig = await crypto.subtle.sign("HMAC", key, enc.encode("message"));
    const rnd = crypto.getRandomValues(new Uint8Array(32));
    let unsupported = null;
    try { await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["encrypt"]); } catch (e) { unsupported = e.name; }
    return {
      uuid: /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()),
      rndLen: rnd.length, rndVaries: rnd.some((b) => b !== 0),
      sha256: hex(await crypto.subtle.digest("SHA-256", enc.encode("abc"))),
      hmac: hex(sig),
      verifies: await crypto.subtle.verify("HMAC", key, sig, enc.encode("message")),
      rejects: await crypto.subtle.verify("HMAC", key, sig, enc.encode("tampered")),
      unsupported,
    };`);
  expect(v).toEqual({
    uuid: true,
    rndLen: 32,
    rndVaries: true,
    sha256: createHash("sha256").update("abc").digest("hex"),
    hmac: createHmac("sha256", "secret").update("message").digest("hex"),
    verifies: true,
    rejects: false,
    unsupported: "NotSupportedError",
  });
});

test("structuredClone, queueMicrotask, performance, AbortController", async () => {
  const v = await run(`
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
    };`);
  expect(v).toEqual({ cloned: true, order: ["sync", "micro"], perf: "number", heard: "AbortError", aborted: true });
});

test("timers fire in order; clearTimeout cancels", async () => {
  const v = await run(`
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
    return seen;`);
  expect(v).toEqual(["a", "interval x3", "b"]);
});

test("a forgotten setInterval is cut off at the deadline and the context is reused", async () => {
  const rel = "server/leaky-interval.js";
  await Bun.write(join(SITES_DIR, SITE, rel), `export default () => { setInterval(() => {}, 10); return "started"; };`);
  const r = await runModule(SITE, rel, {}, { deadlineMs: 300 });
  expect(r.ok).toBe(true);
  expect(__poolSnapshot(SITE, rel)?.idle).toBe(0); // parked: the interval holds it
  await Bun.sleep(500); // past the deadline -> interval cancelled
  expect(__poolSnapshot(SITE, rel)).toMatchObject({ idle: 1, idleInflight: 0 });
});

test("fetch: standard Response with headers, json and text", async () => {
  const v = await run(`
    const res = await fetch(req.origin + "/json");
    const clone = res.clone();
    return {
      ok: res.ok, status: res.status, type: res.headers.get("content-type"), x: res.headers.get("X-Test"),
      json: await res.json(), text: await clone.text(), used: res.bodyUsed,
      isResponse: res instanceof Response, isHeaders: res.headers instanceof Headers,
      ctxSame: ctx.fetch === fetch,
    };`);
  expect(v).toEqual({
    ok: true, status: 200, type: "application/json;charset=utf-8", x: "yes",
    json: { hello: "world" }, text: '{"hello":"world"}', used: true,
    isResponse: true, isHeaders: true, ctxSame: true,
  });
});

test("fetch: request bodies (string, URLSearchParams, bytes) and Headers objects", async () => {
  const v = await run(`
    const post = async (body, headers) => {
      const r = await fetch(new Request(req.origin + "/echo", { method: "post", body, headers }));
      return { m: r.headers.get("x-method"), ct: r.headers.get("x-content-type"), c: r.headers.get("x-custom"), bytes: [...new Uint8Array(await r.arrayBuffer())] };
    };
    return {
      str: await post("hi", new Headers({ "X-Custom": "1" })),
      form: await post(new URLSearchParams({ a: "b c" })),
      bin: await post(new Uint8Array([0, 200, 255])),
    };`);
  expect(v).toEqual({
    str: { m: "POST", ct: "text/plain;charset=UTF-8", c: "1", bytes: [104, 105] },
    form: { m: "POST", ct: "application/x-www-form-urlencoded;charset=UTF-8", c: "", bytes: [...Buffer.from("a=b+c")] },
    bin: { m: "POST", ct: "", c: "", bytes: [0, 200, 255] },
  });
});

test("fetch: binary and compressed responses", async () => {
  const v = await run(`
    const bin = await fetch(req.origin + "/binary");
    const gz = await fetch(req.origin + "/gzip");
    return { bytes: [...new Uint8Array(await bin.arrayBuffer())], gz: await gz.text(), enc: gz.headers.get("content-encoding") };`);
  expect(v).toEqual({ bytes: [0, 255, 128, 7], gz: "squashed", enc: null });
});

test("fetch: redirect modes and set-cookie", async () => {
  const v = await run(`
    const followed = await fetch(req.origin + "/redirect");
    const manual = await fetch(req.origin + "/redirect", { redirect: "manual" });
    let error = null;
    try { await fetch(req.origin + "/redirect", { redirect: "error" }); } catch (e) { error = e.message; }
    const cookies = await fetch(req.origin + "/cookies");
    return {
      followed: [followed.status, followed.redirected, new URL(followed.url).pathname],
      manual: [manual.status, manual.headers.get("location")],
      error, cookies: cookies.headers.getSetCookie(),
    };`);
  expect(v.followed).toEqual([200, true, "/json"]);
  expect(v.manual).toEqual([302, "/json"]);
  expect(v.error).toContain("redirect not allowed");
  expect(v.cookies).toEqual(["a=1; Path=/", "b=2; Path=/"]);
});

test("fetch: AbortSignal.timeout aborts a slow request", async () => {
  const v = await run(`
    try { await fetch(req.origin + "/slow", { signal: AbortSignal.timeout(50) }); return "finished"; }
    catch (e) { return e.name; }`);
  expect(v).toBe("TimeoutError");
});

test("fetch: the SSRF guard still applies to other local hosts", async () => {
  const v = await run(`
    const tryIt = async (u) => { try { await fetch(u); return "allowed"; } catch (e) { return e.message; } };
    return [await tryIt("http://127.0.0.1:9/"), await tryIt("http://169.254.169.254/"), await tryIt("file:///etc/passwd")];`);
  expect(v[0]).toContain("host not allowed");
  expect(v[1]).toContain("host not allowed");
  expect(v[2]).toContain("protocol not allowed");
});

test("FormData exists for instanceof checks but isn't a supported fetch body", async () => {
  const v = await run(`
    const f = new FormData();
    f.append("a", "1"); f.append("a", "2"); f.set("b", "x");
    let err = null;
    try { await fetch(req.origin + "/echo", { method: "POST", body: f }); } catch (e) { err = e.message; }
    return { all: f.getAll("a"), b: f.get("b"), isFd: f instanceof FormData, err };`);
  expect(v.all).toEqual(["1", "2"]);
  expect(v.b).toBe("x");
  expect(v.isFd).toBe(true);
  expect(v.err).toContain("FormData bodies aren't supported");
});

test("a handler can return a Response", async () => {
  const v = await run(`return new Response("made", { status: 201, headers: { "x-a": "1" } });`);
  expect(v).toEqual({ status: 201, headers: { "content-type": "text/plain;charset=UTF-8", "x-a": "1" }, body: "made" });
});
