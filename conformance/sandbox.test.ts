// Web APIs inside the sandbox, the SSRF-guarded fetch, and the __host_*
// functions the runtime and the bundler's node:crypto shim call (first ported
// from the Bun server's sandbox tests), run through /__fn against a real
// server.
//
// fetch reaches a local target server through SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { createHash, createHmac, createSign, createVerify, generateKeyPairSync } from "node:crypto";
import { startServer, NETWORK, type TestServer, type CreatedSite } from "./harness.ts";

const FIVE_MB = 5 * 1024 * 1024;
// Every byte value, and not valid UTF-8.
const BINARY_5MB = Uint8Array.from({ length: FIVE_MB }, (_, i) => (i * 7) % 256);

let target: ReturnType<typeof Bun.serve>;
let origin: string;
let srv: TestServer;
let s: CreatedSite;

beforeAll(async () => {
  target = Bun.serve({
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
              "x-body-length": String(body.length),
            },
          });
        }
        case "/binary":
          return new Response(new Uint8Array([0, 255, 128, 7]));
        case "/binary-5mb":
          return new Response(BINARY_5MB);
        case "/redirect":
          return new Response(null, { status: 302, headers: { location: "/json" } });
        case "/redirect-307":
          return new Response(null, { status: 307, headers: { location: "/echo" } });
        case "/redirect-303":
          return new Response(null, { status: 303, headers: { location: "/echo" } });
        case "/redirect-abs":
          return new Response(null, { status: 301, headers: { location: `${url.origin}/json` } });
        case "/redirect-metadata":
          return new Response(null, { status: 302, headers: { location: "http://169.254.169.254/latest/meta-data/" } });
        case "/redirect-loop":
          return new Response(null, { status: 302, headers: { location: `/redirect-loop?n=${Number(url.searchParams.get("n") ?? 0) + 1}` } });
        case "/redirect-chain": {
          const n = Number(url.searchParams.get("n") ?? 0);
          if (n >= 5) return new Response("end of chain");
          return new Response(null, { status: 302, headers: { location: `/redirect-chain?n=${n + 1}` } });
        }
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
        case "/status":
          return new Response(url.searchParams.get("body"), { status: Number(url.searchParams.get("code")) });
        case "/exact-5mb":
          return new Response(new Uint8Array(FIVE_MB).fill(97));
        case "/over-5mb":
          return new Response(new Uint8Array(FIVE_MB + 1).fill(97));
        case "/over-5mb-chunked":
          return new Response(
            new ReadableStream({
              start(c) {
                for (let i = 0; i < 6; i++) c.enqueue(new Uint8Array(1024 * 1024).fill(98));
                c.close();
              },
            }),
          );
      }
      return new Response("nope", { status: 404 });
    },
  });
  origin = `http://127.0.0.1:${target.port}`;
  srv = await startServer({ env: { SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS: `127.0.0.1:${target.port}` } });
  s = await srv.createSite("sandbox");
});
afterAll(async () => {
  await srv?.stop();
  target?.stop(true);
});

let n = 0;
/** Run `body` (the inside of an async handler returning a JSON-able value) through /__fn. */
async function run(body: string): Promise<any> {
  const name = `t${n++}`;
  await srv.upload(s.name, s.deployKey, `server/${name}.js`, `export default async (req, ctx) => { const origin = ${JSON.stringify(origin)}; ${body} };`);
  const r = await srv.fn(s.name, `/${name}`);
  const text = await r.text();
  if (r.status !== 200) throw new Error(`handler failed (${r.status}): ${text}`);
  return JSON.parse(text);
}

describe("web APIs", () => {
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
    const expectedHref = (() => {
      const u = new URL("/a/b?x=1&y=two words#frag", "https://user:pw@example.com:8080");
      u.searchParams.append("z", "3&4");
      u.hostname = "other.test";
      return u.href;
    })();
    expect(v).toEqual({
      href: expectedHref,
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
      };`);
    const h = (alg: string) => createHash(alg).update("abc").digest("hex");
    expect(v).toEqual({
      uuid: true,
      rndLen: 32,
      rndVaries: true,
      sha1: h("sha1"),
      sha256: h("sha256"),
      sha384: h("sha384"),
      sha512: h("sha512"),
      hmac: createHmac("sha256", "secret").update("message").digest("hex"),
      verifies: true,
      rejects: false,
      unsupported: "NotSupportedError",
      tooBig: "QuotaExceededError",
    });
  });

  test("crypto.subtle verifies HS256, RS256, ES256 and ES384 JWTs signed by Node, and signs ones Node verifies", async () => {
    const b64url = (b: Buffer | string) => Buffer.from(b).toString("base64url");
    const rsa = generateKeyPairSync("rsa", { modulusLength: 2048 });
    const p256 = generateKeyPairSync("ec", { namedCurve: "P-256" });
    const p384 = generateKeyPairSync("ec", { namedCurve: "P-384" });
    const jwt = (alg: string, sign: (input: string) => Buffer) => {
      const input = `${b64url(JSON.stringify({ alg, typ: "JWT" }))}.${b64url(JSON.stringify({ sub: alg }))}`;
      return `${input}.${b64url(sign(input))}`;
    };
    const tokens = {
      HS256: jwt("HS256", (i) => createHmac("sha256", "s3cret").update(i).digest()),
      RS256: jwt("RS256", (i) => createSign("sha256").update(i).sign(rsa.privateKey)),
      ES256: jwt("ES256", (i) => createSign("sha256").update(i).sign({ key: p256.privateKey, dsaEncoding: "ieee-p1363" })),
      ES384: jwt("ES384", (i) => createSign("sha384").update(i).sign({ key: p384.privateKey, dsaEncoding: "ieee-p1363" })),
    };
    const keys = {
      rsaSpki: rsa.publicKey.export({ type: "spki", format: "der" }).toString("base64"),
      rsaPkcs8: rsa.privateKey.export({ type: "pkcs8", format: "der" }).toString("base64"),
      p256Jwk: p256.publicKey.export({ format: "jwk" }),
      p256Pkcs8: p256.privateKey.export({ type: "pkcs8", format: "der" }).toString("base64"),
      p384Jwk: p384.publicKey.export({ format: "jwk" }),
    };
    const v = await run(`
      const tokens = ${JSON.stringify(tokens)}, keys = ${JSON.stringify(keys)};
      const enc = new TextEncoder(), s = crypto.subtle;
      const bytes = (b64) => Uint8Array.fromBase64(b64);
      const fromUrl = (b64) => Uint8Array.fromBase64(b64, { alphabet: "base64url" });
      const toUrl = (buf) => new Uint8Array(buf).toBase64({ alphabet: "base64url", omitPadding: true });
      const check = async (token, alg, key) => {
        const [h, p, sig] = token.split(".");
        const ok = await s.verify(alg, key, fromUrl(sig), enc.encode(h + "." + p));
        const tampered = await s.verify(alg, key, fromUrl(sig), enc.encode(h + "." + p + "x"));
        return [ok, tampered, JSON.parse(new TextDecoder().decode(fromUrl(p))).sub];
      };
      const rs = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
      const es = { name: "ECDSA", namedCurve: "P-256" };
      const hs = await s.importKey("raw", enc.encode("s3cret"), { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
      const rsPub = await s.importKey("spki", bytes(keys.rsaSpki), rs, false, ["verify"]);
      const esPub = await s.importKey("jwk", keys.p256Jwk, es, false, ["verify"]);
      const es384 = await s.importKey("jwk", keys.p384Jwk, { name: "ECDSA", namedCurve: "P-384" }, false, ["verify"]);
      const mine = async (alg, algorithm, key) => {
        const input = toUrl(enc.encode(JSON.stringify({ alg }))) + "." + toUrl(enc.encode(JSON.stringify({ sub: "sandbox" })));
        return input + "." + toUrl(await s.sign(algorithm, key, enc.encode(input)));
      };
      return {
        verified: {
          HS256: await check(tokens.HS256, "HMAC", hs),
          RS256: await check(tokens.RS256, "RSASSA-PKCS1-v1_5", rsPub),
          ES256: await check(tokens.ES256, { name: "ECDSA", hash: "SHA-256" }, esPub),
          ES384: await check(tokens.ES384, { name: "ECDSA", hash: "SHA-384" }, es384),
        },
        signed: {
          RS256: await mine("RS256", "RSASSA-PKCS1-v1_5", await s.importKey("pkcs8", bytes(keys.rsaPkcs8), rs, false, ["sign"])),
          ES256: await mine("ES256", { name: "ECDSA", hash: "SHA-256" }, await s.importKey("pkcs8", bytes(keys.p256Pkcs8), es, false, ["sign"])),
        },
      };`);
    expect(v.verified).toEqual({
      HS256: [true, false, "HS256"],
      RS256: [true, false, "RS256"],
      ES256: [true, false, "ES256"],
      ES384: [true, false, "ES384"],
    });
    const nodeVerifies = (token: string, verify: (input: string, sig: Buffer) => boolean) => {
      const [h, p, sig] = token.split(".");
      return verify(`${h}.${p}`, Buffer.from(sig, "base64url"));
    };
    expect(nodeVerifies(v.signed.RS256, (i, sig) => createVerify("sha256").update(i).verify(rsa.publicKey, sig))).toBe(true);
    expect(nodeVerifies(v.signed.ES256, (i, sig) => createVerify("sha256").update(i).verify({ key: p256.publicKey, dsaEncoding: "ieee-p1363" }, sig))).toBe(true);
  });

  test("the Fetch classes, URL and AbortSignal follow the web standards", async () => {
    const v = await run(`
      const err = (f) => { try { f(); return "no error"; } catch (e) { return e.name; } };
      const h = new Headers([["B", "2"], ["a", "1"], ["set-cookie", "x=1"], ["b", "3"], ["Set-Cookie", "y=2"]]);
      const r = Response.json({ ok: true }, { status: 201 });
      return {
        headers: [...h], cookies: h.getSetCookie(),
        json: [r.status, r.headers.get("content-type"), await r.json()],
        redirect: [Response.redirect("https://h.test/x", 308).status, Response.redirect("https://h.test/x").headers.get("location")],
        method: new Request("https://h.test", { method: "delete" }).method,
        url: [URL.parse("nope"), URL.parse("/p", "https://h.test").href, new URLSearchParams("a=1&b=2").size],
        abort: [AbortSignal.abort().reason.name, AbortSignal.abort("why").reason],
        errors: [err(() => new Headers({ "bad name": "x" })), err(() => new Request("/relative")), err(() => new Request("https://h.test", { body: "x" })), err(() => new Response("x", { status: 99 })), err(() => atob("*")), err(() => structuredClone(() => 1))],
      };`);
    expect(v).toEqual({
      headers: [["a", "1"], ["b", "2, 3"], ["set-cookie", "x=1"], ["set-cookie", "y=2"]],
      cookies: ["x=1", "y=2"],
      json: [201, "application/json", { ok: true }],
      redirect: [308, "https://h.test/x"],
      method: "DELETE",
      url: [null, "https://h.test/p", 2],
      abort: ["AbortError", "why"],
      errors: ["TypeError", "TypeError", "TypeError", "RangeError", "InvalidCharacterError", "DataCloneError"],
    });
  });

  test("a returned Response.json is sent with its status, type and every cookie", async () => {
    await srv.upload(s.name, s.deployKey, "server/made.js", `export default () => {
      const r = Response.json({ made: 1 }, { status: 201 });
      r.headers.append("set-cookie", "a=1; Path=/");
      r.headers.append("set-cookie", "b=2; Path=/");
      return r;
    };`);
    const r = await srv.fn(s.name, "/made");
    expect(r.status).toBe(201);
    expect(r.headers.get("content-type")).toBe("application/json");
    expect(r.headers.getSetCookie().filter((c) => !c.startsWith("sp_"))).toEqual(["a=1; Path=/", "b=2; Path=/"]);
    expect(await r.json()).toEqual({ made: 1 });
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
        signalStatics: [typeof AbortSignal.timeout, typeof AbortSignal.any, typeof AbortSignal.abort],
        any: (() => { const c = new AbortController(); const s = AbortSignal.any([new AbortController().signal, c.signal]); c.abort("why"); return [s.aborted, s.reason]; })(),
        globals: ["EventTarget", "Event", "DOMException", "FormData", "Headers", "Request", "Response", "fetch", "setInterval", "clearInterval", "self", "global", "process"].map((g) => typeof globalThis[g]),
        nodeEnv: process.env.NODE_ENV === undefined, versions: process.versions.node === undefined,
      };`);
    expect(v).toEqual({
      cloned: true,
      order: ["sync", "micro"],
      perf: "number",
      heard: "AbortError",
      aborted: true,
      signalStatics: ["function", "function", "function"],
      any: [true, "why"],
      globals: ["function", "function", "function", "function", "function", "function", "function", "function", "function", "function", "object", "object", "object"],
      nodeEnv: true,
      versions: true,
    });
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

  test("a handler that leaves a setInterval running still returns", async () => {
    const v = await run(`setInterval(() => {}, 10); return "started";`);
    expect(v).toBe("started");
  });

  test("an error thrown in a timer callback is logged, not fatal", async () => {
    const before = (await srv.logs(s)).length;
    const v = await run(`await new Promise((r) => { setTimeout(() => { throw new Error("in timer"); }, 1); setTimeout(r, 20); }); return "survived";`);
    expect(v).toBe("survived");
    const f = (await srv.waitLogs(s, before + 1))[before];
    expect(f.level).toBe("error");
    expect(f.message).toStartWith("Uncaught error in timer: ");
    expect(f.message).toContain("in timer");
  });

  test("FormData exists but isn't a supported fetch body", async () => {
    const v = await run(`
      const f = new FormData();
      f.append("a", "1"); f.append("a", "2"); f.set("b", "x");
      let err = null;
      try { await fetch(origin + "/echo", { method: "POST", body: f }); } catch (e) { err = e.message; }
      return { all: f.getAll("a"), b: f.get("b"), isFd: f instanceof FormData, err };`);
    expect(v.all).toEqual(["1", "2"]);
    expect(v.b).toBe("x");
    expect(v.isFd).toBe(true);
    expect(v.err).toContain("FormData bodies aren't supported");
  });

  test("Blob and streams aren't provided", async () => {
    const v = await run(`
      const r = new Response("x");
      let blob = null;
      try { await r.blob(); } catch (e) { blob = e.constructor.name + ": " + e.message; }
      return { streamBody: r.body, Blob: typeof Blob, ReadableStream: typeof ReadableStream, blob };`);
    expect(v).toEqual({
      streamBody: null,
      Blob: "undefined",
      ReadableStream: "undefined",
      blob: "TypeError: Blob isn't supported in server code; use arrayBuffer() or text()",
    });
  });
});

describe("__host_* functions (bytes in, bytes out)", () => {
  test("__host_digest, __host_hmac and __host_hmac_verify take and return Uint8Arrays", async () => {
    const v = await run(`
      const hex = (b) => [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
      const enc = new TextEncoder();
      const mac = __host_hmac("SHA-512", enc.encode("k"), enc.encode("msg"));
      let bad = null;
      try { __host_digest("SHA-256", "abc"); } catch (e) { bad = e.constructor.name + ": " + e.message; }
      return {
        digest: hex(__host_digest("SHA-256", enc.encode("abc"))),
        hmac: hex(mac), isU8: mac instanceof Uint8Array,
        verifies: __host_hmac_verify("SHA-512", enc.encode("k"), enc.encode("msg"), mac),
        tampered: __host_hmac_verify("SHA-512", enc.encode("k"), enc.encode("msG"), mac),
        bad,
      };`);
    expect(v).toEqual({
      digest: createHash("sha256").update("abc").digest("hex"),
      hmac: createHmac("sha512", "k").update("msg").digest("hex"),
      isU8: true,
      verifies: true,
      tampered: false,
      bad: "TypeError: data must be a Uint8Array",
    });
  });

  test("__host_random(n) returns n random bytes, n at most 65536", async () => {
    const v = await run(`
      const err = (n) => { try { __host_random(n); return null; } catch (e) { return e.constructor.name; } };
      return {
        lens: [__host_random(16).length, __host_random(0).length, __host_random(65536).length],
        differs: __host_random(32).join() !== __host_random(32).join(),
        errors: [err(-1), err(3.5), err(65537), err("8")],
        uuid: __host_uuid(),
      };`);
    expect(v.lens).toEqual([16, 0, 65536]);
    expect(v.differs).toBe(true);
    expect(v.errors).toEqual(["RangeError", "RangeError", "RangeError", "TypeError"]);
    expect(v.uuid).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  });

  test("the full host function surface is present", async () => {
    const v = await run(`
      return Object.getOwnPropertyNames(globalThis).filter((k) => k.startsWith("__host_")).sort();`);
    expect(v).toEqual([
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
    ]);
  });

  test("__host_fetch: a request object in, a response object with a byte body out", async () => {
    const v = await run(`
      const mk = (url, more) => ({ url, method: "GET", headers: [], body: null, redirect: "follow", ...more });
      const out = await __host_fetch(mk(origin + "/json"));
      const bin = await __host_fetch(mk(origin + "/binary"));
      const posted = await __host_fetch(mk(origin + "/echo", { method: "POST", body: new Uint8Array([0, 255]), headers: [["x-custom", "c"]] }));
      let blocked = null;
      try { await __host_fetch(mk("http://10.0.0.1/")); } catch (e) { blocked = e.message; }
      return { keys: Object.keys(out), out: { ...out, body: new TextDecoder().decode(out.body) }, bin: [...bin.body], posted: [...posted.body], postedHeaders: posted.headers, blocked };`);
    expect(v.keys).toEqual(["status", "statusText", "url", "redirected", "headers", "body"]);
    expect(v.out.status).toBe(200);
    expect(v.out.statusText).toBe("OK");
    expect(v.out.url).toBe(`${origin}/json`);
    expect(v.out.redirected).toBe(false);
    expect(v.out.body).toBe('{"hello":"world"}');
    expect(v.out.headers).toContainEqual(["x-test", "yes"]);
    expect(v.out.headers).toContainEqual(["content-type", "application/json;charset=utf-8"]);
    expect(v.out.headers.some(([k]: [string]) => k === "content-length")).toBe(false);
    expect(v.bin).toEqual([0, 255, 128, 7]);
    expect(v.posted).toEqual([0, 255]);
    expect(v.postedHeaders).toContainEqual(["x-custom", "c"]);
    expect(v.blocked).toBe("host not allowed (10.0.0.1)");
  });
});

describe("fetch", () => {
  test("standard Response with headers, json and text", async () => {
    const v = await run(`
      const res = await fetch(origin + "/json");
      const clone = res.clone();
      return {
        ok: res.ok, status: res.status, statusText: res.statusText, type: res.headers.get("content-type"), x: res.headers.get("X-Test"),
        json: await res.json(), text: await clone.text(), used: res.bodyUsed, url: res.url, redirected: res.redirected,
        isResponse: res instanceof Response, isHeaders: res.headers instanceof Headers,
      };`);
    expect(v).toEqual({
      ok: true,
      status: 200,
      statusText: "OK",
      type: "application/json;charset=utf-8",
      x: "yes",
      json: { hello: "world" },
      text: '{"hello":"world"}',
      used: true,
      url: `${origin}/json`,
      redirected: false,
      isResponse: true,
      isHeaders: true,
    });
  });

  test("request bodies (string, URLSearchParams, bytes) and Headers objects", async () => {
    const v = await run(`
      const post = async (body, headers) => {
        const r = await fetch(new Request(origin + "/echo", { method: "post", body, headers }));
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

  test("5 MB of binary data comes through arrayBuffer() exactly", async () => {
    const v = await run(`
      const t = Date.now();
      const bytes = new Uint8Array(await (await fetch(origin + "/binary-5mb")).arrayBuffer());
      const ms = Date.now() - t;
      const hex = [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))].map((b) => b.toString(16).padStart(2, "0")).join("");
      return { len: bytes.length, hex, fast: ms < 2000 };`);
    expect(v).toEqual({ len: FIVE_MB, hex: createHash("sha256").update(BINARY_5MB).digest("hex"), fast: true });
  });

  test("a fetched binary Response returned by a handler is sent byte for byte", async () => {
    await srv.upload(s.name, s.deployKey, "server/proxy.js", `export default () => fetch(${JSON.stringify(origin)} + "/binary-5mb");`);
    const r = await srv.fn(s.name, "/proxy");
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("application/octet-stream");
    const got = new Uint8Array(await r.arrayBuffer());
    expect(got.length).toBe(FIVE_MB);
    expect(Buffer.from(got).equals(Buffer.from(BINARY_5MB))).toBe(true);
  });

  test("binary and compressed responses", async () => {
    const v = await run(`
      const bin = await fetch(origin + "/binary");
      const gz = await fetch(origin + "/gzip");
      const bytes = await (await fetch(origin + "/binary")).bytes();
      return { bytes: [...new Uint8Array(await bin.arrayBuffer())], viaBytes: [...bytes], gz: await gz.text(), enc: gz.headers.get("content-encoding") };`);
    expect(v).toEqual({ bytes: [0, 255, 128, 7], viaBytes: [0, 255, 128, 7], gz: "squashed", enc: null });
  });

  test("redirect modes", async () => {
    const v = await run(`
      const followed = await fetch(origin + "/redirect");
      const abs = await fetch(origin + "/redirect-abs");
      const manual = await fetch(origin + "/redirect", { redirect: "manual" });
      let error = null;
      try { await fetch(origin + "/redirect", { redirect: "error" }); } catch (e) { error = e.constructor.name + ": " + e.message; }
      return {
        followed: [followed.status, followed.redirected, followed.url, await followed.text()],
        abs: [abs.status, abs.redirected],
        manual: [manual.status, manual.headers.get("location"), manual.redirected, manual.ok],
        error,
      };`);
    expect(v.followed).toEqual([200, true, `${origin}/json`, '{"hello":"world"}']);
    expect(v.abs).toEqual([200, true]);
    expect(v.manual).toEqual([302, "/json", false, false]);
    expect(v.error).toBe('TypeError: fetch failed: redirect not allowed (redirect: "error")');
  });

  test("307 keeps method and body; 303 switches to GET without a body", async () => {
    const v = await run(`
      const a = await fetch(origin + "/redirect-307", { method: "POST", body: "payload", headers: { "content-type": "text/x" } });
      const b = await fetch(origin + "/redirect-303", { method: "POST", body: "payload", headers: { "content-type": "text/x" } });
      const pick = async (r) => [r.headers.get("x-method"), r.headers.get("x-content-type"), await r.text()];
      return { a: await pick(a), b: await pick(b) };`);
    expect(v.a).toEqual(["POST", "text/x", "payload"]);
    expect(v.b).toEqual(["GET", "", ""]);
  });

  test("redirect limits: 5 hops are followed, a 6th fails", async () => {
    const v = await run(`
      const ok = await fetch(origin + "/redirect-chain");
      let loop = null;
      try { await fetch(origin + "/redirect-loop"); } catch (e) { loop = e.message; }
      return { ok: [ok.status, await ok.text()], loop };`);
    expect(v.ok).toEqual([200, "end of chain"]);
    expect(v.loop).toBe("fetch failed: too many redirects");
  });

  test("every redirect hop is re-checked against the SSRF guard", async () => {
    const v = await run(`
      try { await fetch(origin + "/redirect-metadata"); return "followed"; } catch (e) { return e.message; }`);
    expect(v).toBe("fetch failed: host not allowed (169.254.169.254)");
  });

  test("set-cookie headers stay separate", async () => {
    const v = await run(`
      const r = await fetch(origin + "/cookies");
      return { list: r.headers.getSetCookie(), joined: r.headers.get("set-cookie") };`);
    expect(v.list).toEqual(["a=1; Path=/", "b=2; Path=/"]);
    expect(v.joined).toBe("a=1; Path=/, b=2; Path=/");
  });

  test("non-2xx statuses, empty bodies and HEAD", async () => {
    const v = await run(`
      const nf = await fetch(origin + "/status?code=404&body=missing");
      const err = await fetch(origin + "/status?code=503&body=down");
      const none = await fetch(origin + "/status?code=204");
      const head = await fetch(origin + "/json", { method: "HEAD" });
      return {
        nf: [nf.status, nf.ok, await nf.text()], err: [err.status, err.statusText, await err.text()],
        none: [none.status, await none.text()], head: [head.status, await head.text(), head.headers.get("content-type")],
      };`);
    expect(v).toEqual({
      nf: [404, false, "missing"],
      err: [503, "Service Unavailable", "down"],
      none: [204, ""],
      head: [200, "", "application/json;charset=utf-8"],
    });
  });

  test("the 5 MB response cap", async () => {
    const v = await run(`
      const tryIt = async (p) => { try { return (await (await fetch(origin + p)).arrayBuffer()).byteLength; } catch (e) { return e.message; } };
      const text = (await (await fetch(origin + "/exact-5mb")).text()).length;
      return [await tryIt("/exact-5mb"), text, await tryIt("/over-5mb"), await tryIt("/over-5mb-chunked")];`);
    expect(v).toEqual([FIVE_MB, FIVE_MB, "fetch failed: response too large", "fetch failed: response too large"]);
  });

  test("AbortSignal.timeout and AbortController abort a slow request", async () => {
    const v = await run(`
      const out = [];
      try { await fetch(origin + "/slow", { signal: AbortSignal.timeout(50) }); out.push("finished"); } catch (e) { out.push(e.name); }
      const c = new AbortController();
      const p = fetch(origin + "/slow", { signal: c.signal });
      c.abort();
      try { await p; out.push("finished"); } catch (e) { out.push(e.name); }
      const pre = new AbortController(); pre.abort();
      try { await fetch(origin + "/json", { signal: pre.signal }); out.push("finished"); } catch (e) { out.push(e.name); }
      return out;`);
    expect(v).toEqual(["TimeoutError", "AbortError", "AbortError"]);
  });

  test("the SSRF guard blocks loopback, private, link-local and metadata hosts", async () => {
    const hosts = [
      ["http://127.0.0.1:9/", "127.0.0.1"], // loopback on a port that isn't allow-listed
      ["http://127.0.0.1/", "127.0.0.1"],
      ["http://localhost/", "localhost"],
      ["http://app.localhost/", "app.localhost"],
      ["http://127.5.5.5/", "127.5.5.5"],
      ["http://0.0.0.0/", "0.0.0.0"],
      ["http://10.0.0.1/", "10.0.0.1"],
      ["http://192.168.1.1/", "192.168.1.1"],
      ["http://172.16.0.1/", "172.16.0.1"],
      ["http://172.31.255.255/", "172.31.255.255"],
      ["http://169.254.169.254/latest/meta-data/", "169.254.169.254"],
      ["http://[::1]/", "[::1]"],
      ["http://[fe80::1]/", "[fe80::1]"],
      ["http://[fd00::1]/", "[fd00::1]"],
      ["http://0x7f000001/", "127.0.0.1"], // URL parsing canonicalises the encoding
      ["http://2130706433/", "127.0.0.1"],
    ];
    const v = await run(`
      const out = [];
      for (const u of ${JSON.stringify(hosts.map(([u]) => u))}) {
        try { await fetch(u); out.push("allowed"); } catch (e) { out.push(e.message); }
      }
      return out;`);
    expect(v).toEqual(hosts.map(([, h]) => `fetch failed: host not allowed (${h})`));
  });

  test("IPv4-mapped IPv6 loopback is blocked", async () => {
    // URL parsing turns [::ffff:127.0.0.1] into [::ffff:7f00:1]; the guard checks
    // the mapped IPv4 address itself.
    const v = await run(`try { await fetch("http://[::ffff:127.0.0.1]/"); return "allowed"; } catch (e) { return e.message; }`);
    expect(v).toBe("fetch failed: host not allowed ([::ffff:7f00:1])");
  });

  // Needs real DNS: a public name with a loopback A record (DNS rebinding).
  test.skipIf(!NETWORK)("a public name resolving to a blocked address is rejected [CONFORMANCE_NETWORK]", async () => {
    const v = await run(`
      const out = [];
      for (const u of ["http://127.0.0.1.nip.io/", "http://10.0.0.1.nip.io/", "http://does-not-exist.invalid/"]) {
        try { await fetch(u); out.push("allowed"); } catch (e) { out.push(e.message); }
      }
      return out;`);
    expect(v).toEqual([
      "fetch failed: host resolves to a blocked address (127.0.0.1.nip.io)",
      "fetch failed: host resolves to a blocked address (10.0.0.1.nip.io)",
      "fetch failed: host did not resolve (does-not-exist.invalid)",
    ]);
  });

  // Needs real DNS for the names that aren't blocked outright.
  test.skipIf(!NETWORK)("hostnames merely starting with fc/fd are resolved, not blocked [CONFORMANCE_NETWORK]", async () => {
    // The IPv6 unique-local check (fc00::/7) applies to addresses, not to names
    // like fdexample.invalid.
    const v = await run(`try { await fetch("http://fdexample.invalid/"); return "allowed"; } catch (e) { return e.message; }`);
    expect(v).toBe("fetch failed: host did not resolve (fdexample.invalid)");
  });

  test("non-http(s) protocols are rejected; data: URLs are answered in the sandbox", async () => {
    const v = await run(`
      const out = [];
      for (const u of ["file:///etc/passwd", "ftp://example.com/", "ws://example.com/"]) {
        try { await fetch(u); out.push("allowed"); } catch (e) { out.push(e.message); }
      }
      out.push(await (await fetch("data:text/plain,hi")).text());
      return out;`);
    expect(v).toEqual([...Array(3).fill("fetch failed: protocol not allowed"), "hi"]);
  });

  test("an invalid URL fails before reaching the host", async () => {
    const v = await run(`try { await fetch("not a url"); return "ok"; } catch (e) { return e.constructor.name; }`);
    expect(v).toBe("TypeError");
  });
});
