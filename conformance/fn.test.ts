// Server functions (/__fn/*): path mapping, the req object, return shapes,
// errors, ctx.env / ctx.kv (ctx.sql: sql.test.ts), logging, module imports, reloads, concurrency.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { Database } from "bun:sqlite";
import { createHash } from "node:crypto";
import { startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let s: CreatedSite;
beforeAll(async () => {
  srv = await startServer();
  s = await srv.createSite("fn-site");
});
afterAll(() => srv?.stop());

const up = (path: string, src: string) => srv.upload(s.name, s.deployKey, path, src);
const call = (path: string, init?: RequestInit & { headers?: Record<string, string> }) => srv.fn(s.name, path, init);

async function expectError(r: Response, status: number, error: string | RegExp): Promise<void> {
  expect(r.status).toBe(status);
  expect(r.headers.get("content-type")).toBe("application/json");
  const body = await r.json();
  expect(Object.keys(body)).toEqual(["error"]);
  if (typeof error === "string") expect(body.error).toBe(error);
  else expect(body.error).toMatch(error);
}

describe("path mapping", () => {
  beforeAll(async () => {
    await up("server/index.js", `export default () => "server/index.js";`);
    await up("server/hello.js", `export default () => "server/hello.js";`);
    await up("server/a/b.js", `export default () => "server/a/b.js";`);
    await up("server/a/index.js", `export default () => "server/a/index.js";`);
    await up("server/a/b/c.js", `export default () => "server/a/b/c.js";`);
  });
  const cases: Array<[string, string | null]> = [
    ["", "server/index.js"],
    ["/", "server/index.js"],
    ["/hello", "server/hello.js"],
    ["/a/b", "server/a/b.js"],
    ["/a/", "server/a/index.js"],
    ["/a/b/c", "server/a/b/c.js"],
    ["/a%2Fb", "server/a/b.js"], // decoded before mapping
    ["/hello?x=1", "server/hello.js"],
    ["/hello.js", null], // -> server/hello.js.js
    ["/a", null], // -> server/a.js (no fallback to a/index.js)
    ["/nope", null],
    // (Case sensitivity follows the filesystem: /Hello finds hello.js on macOS
    // APFS but not on Linux, so it is deliberately not pinned here.)
  ];
  for (const [path, file] of cases) {
    test(`/__fn${path} -> ${file ?? "404"}`, async () => {
      const r = await call(path);
      if (file) {
        expect(r.status).toBe(200);
        expect(await r.json()).toBe(file);
      } else {
        expect(r.status).toBe(404);
        expect(r.headers.get("content-type")).toBe("application/json");
        expect(await r.json()).toEqual({ error: "not found" });
      }
    });
  }

  test("/__fnx is not a function route", async () => {
    const r = await srv.fetch(s.name, "/__fnx");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" }); // a static miss
  });

  test("encoded traversal out of the site is 404", async () => {
    // Any /__fn path normalising outside server/ is simply not a function.
    const r = await call("/..%2f..%2fescape");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
  });

  test("encoded traversal to another site directory is 404", async () => {
    // /__fn is confined to server/: cron/job.js is not reachable as a function.
    await up("cron/job.js", `export default () => "cron/job.js via fn";`);
    const r = await call("/..%2fcron%2fjob");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
  });

  test("traversal that stays inside server/ runs the normalised file", async () => {
    // (URL parsing already removes literal and %2e dot segments; this is an encoded slash.)
    const r = await call("/a%2f..%2fhello");
    expect(r.status).toBe(200);
    expect(await r.json()).toBe("server/hello.js");
  });

  test("malformed percent-encoding is 400", async () => {
    // A client error, as on /__kv and /api.
    const r = await srv.raw(s.name, "GET", "/__fn/%E0%A4%A");
    expect(r.status).toBe(400);
    expect(r.text).toBe('{"error":"malformed percent-encoding in path"}');
  });

  test("an encoded NUL is 404", async () => {
    // Never mapped to a file.
    const r = await srv.raw(s.name, "GET", "/__fn/hello%00");
    expect(r.status).toBe(404);
  });

  test("an unknown site is a 404 'unknown site' with no identity cookie", async () => {
    const r = await srv.raw("no-such-fn-site", "GET", "/__fn/hello");
    expect(r.status).toBe(404);
    expect(r.headers["content-type"]).toBe("application/json");
    expect(JSON.parse(r.text)).toEqual({ error: "unknown site" });
    expect(r.setCookies).toEqual([]);
  });
});

describe("the req object", () => {
  beforeAll(async () => {
    // Wrap req so a returned object never looks like a {status, headers, body} descriptor.
    await up("server/echo.js", `export default (req) => ({ req });`);
    await up("server/echo/deep.js", `export default (req) => ({ req });`);
  });

  test("GET: method, path, query, headers, empty body", async () => {
    const r = await call("/echo?a=1&a=2&b=x%20y&empty=", { headers: { "X-Custom": "Value", cookie: "z=1" } });
    const { req } = await r.json();
    expect(Object.keys(req)).toEqual(["method", "path", "query", "headers", "body", "bytes"]);
    expect(req.method).toBe("GET");
    expect(req.path).toBe("/__fn/echo");
    expect(req.query).toEqual({ a: "2", b: "x y", empty: "" }); // last value wins
    expect(req.headers["x-custom"]).toBe("Value"); // names lower-cased
    expect(req.headers.host).toBe(`${s.name}.localhost:${srv.port}`);
    expect(req.headers.cookie).toBe("z=1");
    expect(req.body).toBe("");
    expect(req.bytes).toEqual({}); // an empty Uint8Array, as JSON
  });

  test("POST: body as a string", async () => {
    const body = JSON.stringify({ hello: "wörld" });
    const { req } = await (await call("/echo/deep", { method: "POST", body, headers: { "content-type": "application/json" } })).json();
    expect(req.method).toBe("POST");
    expect(req.path).toBe("/__fn/echo/deep");
    expect(req.body).toBe(body);
    expect(req.headers["content-type"]).toBe("application/json");
  });

  test("other methods pass through; HEAD has an empty body", async () => {
    for (const method of ["PUT", "PATCH", "DELETE", "OPTIONS"]) {
      const { req } = await (await call("/echo", { method, body: method === "DELETE" || method === "OPTIONS" ? undefined : "b" })).json();
      expect(req.method).toBe(method);
    }
    const head = await call("/echo", { method: "HEAD" });
    expect(head.status).toBe(200);
    expect(await head.text()).toBe("");
  });

  test("the path keeps its percent-encoding", async () => {
    await up("server/sp ace.js", `export default (req) => ({ req });`);
    const { req } = await (await call("/sp%20ace")).json();
    expect(req.path).toBe("/__fn/sp%20ace");
  });

  test("a binary body arrives exactly as req.bytes, and decoded as UTF-8 text as req.body", async () => {
    await up(
      "server/bytes.js",
      `export default (req) => ({ r: { body: req.body, bytes: [...req.bytes], isU8: req.bytes instanceof Uint8Array } });`,
    );
    const { r } = await (await call("/bytes", { method: "POST", body: new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0x69, 0xff, 0]) })).json();
    expect(r.body).toBe("hi\ufffd\u0000");
    expect(r.bytes).toEqual([0xef, 0xbb, 0xbf, 0x68, 0x69, 0xff, 0]);
    expect(r.isU8).toBe(true);
  });

  test("a large binary body can be hashed and echoed back exactly", async () => {
    await up(
      "server/hash.js",
      `export default async (req) => new Response(req.bytes, { headers: { "x-sha256": [...new Uint8Array(await crypto.subtle.digest("SHA-256", req.bytes))].map((b) => b.toString(16).padStart(2, "0")).join("") } });`,
    );
    const body = Uint8Array.from({ length: 512 * 1024 }, (_, i) => (i * 31) % 256);
    const r = await call("/hash", { method: "POST", body });
    expect(r.status).toBe(200);
    expect(r.headers.get("x-sha256")).toBe(createHash("sha256").update(body).digest("hex"));
    expect(r.headers.get("content-type")).toBe("application/octet-stream");
    expect(Buffer.from(await r.arrayBuffer()).equals(Buffer.from(body))).toBe(true);
  });

  test("query and header details: repeats and decoding", async () => {
    const r = await srv.raw(s.name, "GET", "/__fn/echo?b=1&a=2&a=3&c&%zz=%e9&+x=a+b", {
      headers: { "X-Dup": "1", "x-dup": "2", Cookie: "a=1", cookie: "b=2", "X-Utf8": "caf\u00e9" },
    });
    const { req } = JSON.parse(r.text);
    // Decoded parameters; a repeated name keeps its last value.
    expect(req.query).toEqual({ b: "1", a: "3", c: "", "%zz": "\ufffd", " x": "a b" });
    // Lower-cased names; repeats joined (cookies with "; "); values read as UTF-8.
    expect(req.headers["x-dup"]).toBe("1, 2");
    expect(req.headers.cookie).toBe("a=1; b=2");
    expect(req.headers["x-utf8"]).toBe("caf\u00e9");
  });

  test("GET bodies are ignored; other bodies are read (BOM dropped, chunked too)", async () => {
    const get = JSON.parse((await srv.raw(s.name, "GET", "/__fn/echo", { body: "ignored" })).text);
    expect(get.req.body).toBe("");
    const del = JSON.parse((await srv.raw(s.name, "DELETE", "/__fn/echo", { body: "\ufeffdel" })).text);
    expect(del.req.body).toBe("del");
    const chunked = await srv.raw(s.name, "POST", "/__fn/echo", {
      headers: { "Transfer-Encoding": "chunked" },
      body: "5\r\nhello\r\n0\r\n\r\n",
    });
    expect(JSON.parse(chunked.text).req.body).toBe("hello");
  });
});

describe("return shapes", () => {
  beforeAll(async () => {
    const files: Record<string, string> = {
      json: `export default (req, ctx) => ctx.json({ a: 1 });`,
      "json-init": `export default (req, ctx) => ctx.json([1], { status: 201, headers: { "x-a": "1" } });`,
      "json-ct": `export default (req, ctx) => ctx.json({ ok: 1 }, { status: 418, headers: { "Content-Type": "application/vnd.x+json" } });`,
      text: `export default (req, ctx) => ctx.text("hi");`,
      "text-obj": `export default (req, ctx) => ctx.text({ not: "a string" });`,
      html: `export default (req, ctx) => ctx.html("<body><p>x</p></body>", { status: 202 });`,
      object: `export default () => ({ a: [1, "two"] });`,
      string: `export default () => "hello";`,
      number: `export default () => 42;`,
      bool: `export default () => false;`,
      nul: `export default () => null;`,
      undef: `export default () => undefined;`,
      async: `export default async () => { await new Promise((r) => setTimeout(r, 5)); return { late: true }; };`,
      descriptor: `export default () => ({ status: 203, headers: { "x-b": "2", "cache-control": "max-age=60" }, body: "raw" });`,
      "descriptor-obj": `export default () => ({ body: { a: 1 } });`,
      "descriptor-num": `export default () => ({ body: 5 });`,
      "descriptor-null": `export default () => ({ status: 200, body: null });`,
      "descriptor-undef": `export default () => ({ status: 202, body: undefined });`,
      "descriptor-cookie": `export default () => ({ headers: { "set-cookie": "x=1; Path=/" }, body: "c" });`,
      response: `export default () => new Response("made", { status: 201, headers: { "x-a": "1" } });`,
      "response-json": `export default () => new Response(JSON.stringify({ r: 1 }), { headers: { "content-type": "application/json" } });`,
      "response-bytes": `export default () => new Response(new Uint8Array([104, 105]));`,
      "response-binary": `export default () => new Response(new Uint8Array([0, 0xff, 0x80, 0xc3, 0x28]), { headers: { "content-type": "image/x-test" } });`,
      "response-utf8": `export default () => new Response("é👋");`,
      "descriptor-bytes": `export default () => ({ status: 201, body: new Uint8Array([0xff, 0xfe, 0]) });`,
      "descriptor-buffer": `export default () => ({ headers: { "content-type": "application/pdf" }, body: new Uint8Array([37, 80, 68, 70]).buffer });`,
      "descriptor-cookies": `export default () => ({ headers: { "set-cookie": ["a=1", "b=2"] }, body: "c" });`,
      "descriptor-cookie-pairs": `export default () => ({ headers: [["Set-Cookie", "a=1"], ["set-cookie", "b=2"]], body: "c" });`,
      "json-cookies": `export default (req, ctx) => { const headers = new Headers(); headers.append("set-cookie", "a=1"); headers.append("set-cookie", "b=2"); return ctx.json(1, { headers }); };`,
      "response-cookies": `export default () => { const h = new Headers(); h.append("set-cookie", "a=1"); h.append("set-cookie", "b=2"); return new Response("c", { headers: h }); };`,
      "response-empty": `export default () => new Response(null, { status: 204 });`,
      "status-999": `export default () => ({ status: 999, body: "x" });`,
    };
    await Promise.all(Object.entries(files).map(([n, src]) => up(`server/ret/${n}.js`, src)));
  });
  const ret = async (name: string) => {
    const r = await call(`/ret/${name}`);
    return { status: r.status, ct: r.headers.get("content-type"), headers: r.headers, body: await r.text() };
  };

  test("ctx.json", async () => {
    expect(await ret("json")).toMatchObject({ status: 200, ct: "application/json", body: '{"a":1}' });
    const init = await ret("json-init");
    expect(init).toMatchObject({ status: 201, ct: "application/json", body: "[1]" });
    expect(init.headers.get("x-a")).toBe("1");
    // Header names are case-insensitive: a given Content-Type replaces the default.
    expect(await ret("json-ct")).toMatchObject({ status: 418, ct: "application/vnd.x+json", body: '{"ok":1}' });
  });

  test("ctx.text and ctx.html", async () => {
    expect(await ret("text")).toMatchObject({ status: 200, ct: "text/plain; charset=utf-8", body: "hi" });
    expect(await ret("text-obj")).toMatchObject({ body: '{"not":"a string"}' });
    // ctx.html output is NOT injected with the client script.
    expect(await ret("html")).toMatchObject({ status: 202, ct: "text/html; charset=utf-8", body: "<body><p>x</p></body>" });
  });

  test("bare values are JSON", async () => {
    for (const [name, body] of [
      ["object", '{"a":[1,"two"]}'],
      ["string", '"hello"'],
      ["number", "42"],
      ["bool", "false"],
      ["nul", "null"],
      ["undef", "null"],
      ["async", '{"late":true}'],
    ]) {
      expect(await ret(name!)).toMatchObject({ status: 200, ct: "application/json", body });
    }
  });

  test("{ status, headers, body } descriptors", async () => {
    const d = await ret("descriptor");
    expect(d).toMatchObject({ status: 203, ct: "text/plain; charset=utf-8", body: "raw" });
    expect(d.headers.get("x-b")).toBe("2");
    expect(d.headers.get("cache-control")).toBe("max-age=60");
    // A non-string body is sent as JSON and labelled so.
    expect(await ret("descriptor-obj")).toMatchObject({ status: 200, ct: "application/json", body: '{"a":1}' });
    expect(await ret("descriptor-num")).toMatchObject({ ct: "application/json", body: "5" });
    // A null or undefined body is an empty one, with no default content-type.
    expect(await ret("descriptor-null")).toMatchObject({ status: 200, ct: null, body: "" });
    expect(await ret("descriptor-undef")).toMatchObject({ status: 202, ct: null, body: "" });
  });

  test("a descriptor's set-cookie is sent alongside the identity cookie", async () => {
    const r = await call("/ret/descriptor-cookie");
    const cookies = r.headers.getSetCookie();
    expect(cookies[0]).toBe("x=1; Path=/");
    expect(cookies[1]).toStartWith("sp_uid=");
  });

  test("a returned Response", async () => {
    const r = await ret("response");
    // whatwg-fetch's default content-type for a string body.
    expect(r).toMatchObject({ status: 201, ct: "text/plain;charset=UTF-8", body: "made" });
    expect(r.headers.get("x-a")).toBe("1");
    expect(await ret("response-json")).toMatchObject({ status: 200, ct: "application/json", body: '{"r":1}' });
    const bytes = await ret("response-bytes");
    expect(bytes.body).toBe("hi");
    expect(bytes.ct).toBe("application/octet-stream"); // a byte body with no content-type
    expect(await ret("response-utf8")).toMatchObject({ ct: "text/plain;charset=UTF-8", body: "é👋" });
    const empty = await call("/ret/response-empty");
    expect(empty.status).toBe(204);
    expect(await empty.text()).toBe("");
  });

  test("binary bodies are sent byte for byte", async () => {
    const raw = async (name: string) => {
      const r = await call(`/ret/${name}`);
      return { status: r.status, ct: r.headers.get("content-type"), bytes: [...new Uint8Array(await r.arrayBuffer())] };
    };
    expect(await raw("response-binary")).toEqual({ status: 200, ct: "image/x-test", bytes: [0, 0xff, 0x80, 0xc3, 0x28] });
    expect(await raw("descriptor-bytes")).toEqual({ status: 201, ct: "application/octet-stream", bytes: [0xff, 0xfe, 0] });
    expect(await raw("descriptor-buffer")).toEqual({ status: 200, ct: "application/pdf", bytes: [37, 80, 68, 70] });
  });

  test("every Set-Cookie is sent separately", async () => {
    const mine = (r: Response) => r.headers.getSetCookie().filter((c) => !c.startsWith("sp_uid="));
    for (const name of ["response-cookies", "descriptor-cookies", "descriptor-cookie-pairs", "json-cookies"]) {
      expect([name, mine(await call(`/ret/${name}`))]).toEqual([name, ["a=1", "b=2"]]);
    }
  });

  test("an invalid status is a 500 that says why, logged for the site", async () => {
    const r = await srv.raw(s.name, "GET", "/__fn/ret/status-999");
    expect(r.status).toBe(500);
    expect(r.headers["content-type"]).toBe("application/json");
    const error = "invalid response status 999: must be an integer from 200 to 599";
    expect(JSON.parse(r.text)).toEqual({ error });
    // A new visitor's cookie is set on error responses too.
    expect(r.setCookies.length).toBe(1);
    const db = new Database(srv.sitePath(s.name, "data", "site.sqlite"), { readonly: true });
    try {
      const rows = db.query("SELECT source, level, message FROM logs WHERE message = ?").all(error);
      expect(rows).toEqual([{ source: "server/ret/status-999.js", level: "error", message: error }]);
    } finally {
      db.close();
    }
  });

  test("descriptor statuses must be integers from 200 to 599", async () => {
    const cases: Array<[unknown, number]> = [
      [201, 201], [599, 599], [null, 200],
      ["201", 500], [201.9, 500], [[404], 500], [0, 500], [100, 500], [199, 500], [600, 500], [-1, 500], [true, 500], [{}, 500],
    ];
    for (const [i, [status]] of cases.entries()) {
      await up(`server/st/${i}.js`, `export default () => ({ status: ${JSON.stringify(status)}, body: "x" });`);
    }
    const got = await Promise.all(cases.map(async (_, i) => (await call(`/st/${i}`)).status));
    expect(got).toEqual(cases.map(([, want]) => want));
  });

  test("null-body statuses drop the body", async () => {
    for (const st of [204, 205, 304]) {
      await up(`server/nb/${st}.js`, `export default () => ({ status: ${st}, body: "dropped" });`);
      const r = await srv.raw(s.name, "GET", `/__fn/nb/${st}`);
      expect(r.status).toBe(st);
      expect(r.text).toBe("");
    }
  });

  test("status 101 is refused with 500", async () => {
    // A 101 that switches nothing is not a valid function response.
    await up("server/st/101.js", `export default () => ({ status: 101, body: "" });`);
    expect((await srv.raw(s.name, "GET", "/__fn/st/101")).status).toBe(500);
  });

  test("descriptor header values are strings or numbers; names and values are validated", async () => {
    await up(
      "server/hv/ok.js",
      `export default () => ({ headers: { "x-n": 1.5, "x-sp": "  pad  ", "x-e": "", "x-l": "é", "X-List": ["1", 2], "Content-Type": "text/x-custom", "content-length": "99" }, body: "body" });`,
    );
    const r = await srv.raw(s.name, "GET", "/__fn/hv/ok");
    expect(r.status).toBe(200);
    expect(r.headers).toMatchObject({ "x-n": "1.5", "x-sp": "pad", "x-e": "", "x-list": "1, 2", "content-type": "text/x-custom" });
    expect(r.rawHeaderNames.filter((n) => n.toLowerCase() === "content-type").length).toBe(1);
    expect(r.body.equals(Buffer.from("body"))).toBe(true);
    expect(r.headers["content-length"]).toBe("4"); // the server's own framing wins
    expect(Buffer.from(r.headers["x-l"]!, "latin1").toString("utf8")).toBe("é"); // sent as UTF-8
    const bad: Array<[string, string]> = [
      [`{ "bad name": "v" }`, `invalid response header name "bad name"`],
      [`{ "": "v" }`, `invalid response header name ""`],
      [`{ "x-v": "a\\nb" }`, `invalid value for response header "x-v": "a\\nb"`],
      [`{ "x-v": true }`, `invalid value for response header "x-v": true (must be a string or number)`],
      [`{ "x-v": { a: 1 } }`, `invalid value for response header "x-v": {"a":1} (must be a string or number)`],
      [`"ab"`, `invalid response headers "ab": must be an object or a list of [name, value] pairs`],
      [`[["x"]]`, `invalid response header ["x"]: must be a [name, value] pair`],
    ];
    for (const [i, [headers, error]] of bad.entries()) {
      await up(`server/hv/bad${i}.js`, `export default () => ({ headers: ${headers}, body: "x" });`);
      const b = await srv.raw(s.name, "GET", `/__fn/hv/bad${i}`);
      expect([i, b.status, JSON.parse(b.text)]).toEqual([i, 500, { error }]);
    }
  });

  test("headers can be a list of [name, value] pairs", async () => {
    await up("server/hv/pairs.js", `export default () => ({ headers: [["X-A", "1"], ["x-a", "2"], ["content-type", "text/csv"]], body: "a,b" });`);
    const r = await srv.raw(s.name, "GET", "/__fn/hv/pairs");
    expect(r.status).toBe(200);
    expect(r.headers).toMatchObject({ "x-a": "1, 2", "content-type": "text/csv" });
  });

  test("HEAD keeps the descriptor's content-type and length", async () => {
    const r = await srv.raw(s.name, "HEAD", "/__fn/ret/descriptor");
    expect(r.status).toBe(203);
    expect(r.headers["content-type"]).toBe("text/plain; charset=utf-8");
    expect(r.headers["content-length"]).toBe("3");
    expect(r.text).toBe("");
  });
});

describe("errors", () => {
  beforeAll(async () => {
    await up("server/err/throw.js", `export default () => { throw new Error("boom"); };`);
    await up("server/err/throw-type.js", `export default () => { throw new TypeError("bad type"); };`);
    await up("server/err/throw-string.js", `export default () => { throw "just a string"; };`);
    await up("server/err/reject.js", `export default async () => { await null; throw new Error("async boom"); };`);
    await up("server/err/syntax.js", `export default () => {`);
    await up("server/err/no-default.js", `export const x = 1;`);
    await up("server/err/not-fn.js", `export default 42;`);
    await up("server/err/top-throw.js", `throw new Error("at load"); export default () => 1;`);
    await up("server/err/stack.js", `function f(n) { return f(n + 1) + 1; } export default () => f(0);`);
  });

  test("thrown errors are 500 { error: message }", async () => {
    await expectError(await call("/err/throw"), 500, "boom");
    await expectError(await call("/err/throw-type"), 500, "bad type");
    await expectError(await call("/err/throw-string"), 500, "just a string");
    await expectError(await call("/err/reject"), 500, "async boom");
    await expectError(await call("/err/top-throw"), 500, "at load");
  });

  test("a syntax error is a 500 with the engine's message and its location", async () => {
    await expectError(await call("/err/syntax"), 500, /^unexpected token in expression: '' at server\/err\/syntax\.js:1:\d+$/);
  });

  test("a missing or non-function default export is a 500", async () => {
    await expectError(await call("/err/no-default"), 500, "server/err/no-default.js must `export default` a function");
    await expectError(await call("/err/not-fn"), 500, "server/err/not-fn.js must `export default` a function");
  });

  test("stack overflow is a 500 and the handler recovers", async () => {
    await expectError(await call("/err/stack"), 500, "stack overflow");
    await expectError(await call("/err/stack"), 500, "stack overflow");
    expect((await call("/err/throw")).status).toBe(500);
  });

  test("a thrown error mentioning 'interrupt' is a 500, not a timeout", async () => {
    // A timeout is reported only when the sandbox actually stopped the handler.
    await up("server/err/fake-interrupt.js", `export default () => { throw new Error("interrupted"); };`);
    await expectError(await call("/err/fake-interrupt"), 500, "interrupted");
  });

  test("an error in one handler doesn't affect another", async () => {
    await up("server/err/fine.js", `export default () => "fine";`);
    await call("/err/throw");
    expect(await (await call("/err/fine")).json()).toBe("fine");
  });
});

describe("ctx", () => {
  test("ctx exposes the documented keys", async () => {
    await up(
      "server/ctx/keys.js",
      `export default (req, ctx) => ({ keys: Object.keys(ctx).sort(), fetchSame: ctx.fetch === fetch, consoleSame: ctx.console === console });`,
    );
    expect(await (await call("/ctx/keys")).json()).toEqual({
      keys: ["console", "env", "fetch", "files", "html", "json", "kv", "redirect", "sql", "text", "user"],
      fetchSame: true,
      consoleSame: true,
    });
  });

  test("ctx.env comes from .env and re-uploading takes effect", async () => {
    await up("server/ctx/env.js", `export default (req, ctx) => ({ env: ctx.env, frozen: Object.isFrozen(ctx.env) });`);
    expect(await (await call("/ctx/env")).json()).toEqual({ env: {}, frozen: true }); // no .env yet

    await up(".env", `API_KEY=first\nQUOTED="a b"\n# comment\nSINGLE='x'\nEMPTY=\nexport EXPORTED=yes\n`);
    const first = (await (await call("/ctx/env")).json()).env;
    expect(first.API_KEY).toBe("first");
    expect(first.QUOTED).toBe("a b");
    expect(first.SINGLE).toBe("x");
    expect(first.EMPTY).toBe("");
    expect(first.EXPORTED).toBe("yes");

    await up(".env", `API_KEY=second\n`);
    expect((await (await call("/ctx/env")).json()).env).toEqual({ API_KEY: "second" });

    await srv.deleteFile(s.name, s.deployKey, ".env");
    expect((await (await call("/ctx/env")).json()).env).toEqual({});
  });

  test("ctx.env takes `$` literally and ignores an invalid .env", async () => {
    await up("server/ctx/env2.js", `export default (req, ctx) => ctx.env;`);
    // Never the server's own environment (its admin token) nor another variable.
    await up(".env", `A=1\nB=$A\nTOKEN=\${SINGLEPAGE_APP_TOKEN}\nHOME_DIR="$HOME"\nP='pa$$'\nM="two\nlines"\n`);
    expect(await (await call("/ctx/env2")).json()).toEqual({
      A: "1", B: "$A", TOKEN: "${SINGLEPAGE_APP_TOKEN}", HOME_DIR: "$HOME", P: "pa$$", M: "two\nlines",
    });
    await up(".env", `A=1\nB="unterminated\n`);
    expect(await (await call("/ctx/env2")).json()).toEqual({});
    await srv.deleteFile(s.name, s.deployKey, ".env");
  });

  test("ctx.env cannot be mutated by a handler", async () => {
    await up(".env", "A=1\n");
    await up("server/ctx/mutate.js", `export default (req, ctx) => { try { ctx.env.A = "x"; ctx.env.B = "y"; } catch (e) {} return ctx.env; };`);
    expect(await (await call("/ctx/mutate")).json()).toEqual({ A: "1" });
    expect(await (await call("/ctx/mutate")).json()).toEqual({ A: "1" });
  });

  test("ctx.kv get/set/remove/keys (keys include private and user:* keys)", async () => {
    const t = await srv.createSite("fn-kv");
    await srv.upload(
      t.name,
      t.deployKey,
      "server/kv.js",
      `export default (req, ctx) => {
        ctx.kv.set("n", 1);
        ctx.kv.set("obj", { a: [1] });
        ctx.kv.set("undef", undefined);
        ctx.kv.set("p", "secret", { class: "private" });
        ctx.user.kv.set("mine", true);
        const before = ctx.kv.keys();
        const got = [ctx.kv.get("n"), ctx.kv.get("obj"), ctx.kv.get("undef"), ctx.kv.get("missing"), ctx.kv.get("p")];
        ctx.kv.remove("n");
        return { before, got, after: ctx.kv.keys().filter((k) => !k.startsWith("user:")), user: ctx.user.kv.keys() };
      };`,
    );
    const r = await (await srv.fn(t.name, "/kv")).json();
    expect(r.before.filter((k: string) => !k.startsWith("user:"))).toEqual(["n", "obj", "p", "undef"]);
    expect(r.before.some((k: string) => /^user:[^:]+:mine$/.test(k))).toBe(true);
    expect(r.got).toEqual([1, { a: [1] }, null, null, "secret"]);
    expect(r.after).toEqual(["obj", "p", "undef"]);
    expect(r.user).toEqual(["mine"]);
    // Values are stored as JSON text, readable over /__kv.
    expect(await (await srv.fetch(t.name, "/__kv/obj")).text()).toBe('{"a":[1]}');
    expect(await (await srv.fetch(t.name, "/__kv/undef")).text()).toBe("null");
  });

  test("ctx.kv reads what a client wrote, and refuses values JSON can't hold", async () => {
    const t = await srv.createSite("fn-kv-client");
    await srv.fetch(t.name, "/__kv/doc", { method: "PUT", body: '{"from":"client"}' });
    await srv.upload(t.name, t.deployKey, "server/get.js", `export default (req, ctx) => ctx.kv.get("doc");`);
    expect(await (await srv.fn(t.name, "/get")).json()).toEqual({ from: "client" });
    await srv.upload(t.name, t.deployKey, "server/fnval.js", `export default (req, ctx) => ctx.kv.set("f", () => 1);`);
    const r = await srv.fn(t.name, "/fnval");
    expect(r.status).toBe(500);
    expect(await r.json()).toEqual({ error: "kv value must be JSON" });
  });
});

describe("console logging", () => {
  test("console output is persisted to the logs table", async () => {
    const t = await srv.createSite("fn-logs");
    await srv.upload(t.name, t.deployKey, "server/log.js", `export default () => { console.log("persist me", 1); console.warn("w"); return 1; };`);
    expect((await srv.fn(t.name, "/log")).status).toBe(200);
    const db = new Database(srv.sitePath(t.name, "data", "site.sqlite"), { readonly: true });
    try {
      const cols = (db.query("PRAGMA table_info(logs)").all() as { name: string }[]).map((c) => c.name);
      expect(cols).toEqual(["id", "ts", "source", "level", "message"]);
      const rows = db.query("SELECT source, level, message FROM logs ORDER BY id").all();
      expect(rows).toEqual([
        { source: "server/log.js", level: "log", message: "persist me 1" },
        { source: "server/log.js", level: "warn", message: "w" },
      ]);
    } finally {
      db.close();
    }
  });

  test("console output does not change the response", async () => {
    await up("server/log2.js", `export default () => { console.log("x"); return "body"; };`);
    const r = await call("/log2");
    expect(await r.text()).toBe('"body"');
  });
});

describe("module imports", () => {
  beforeAll(async () => {
    await up("server/lib/format.js", `export const format = (v) => "hello " + v;`);
    await up("server/lib/nested/deep.js", `import { format } from "../format.js"; export default (v) => format(v) + "!";`);
    await up("public/shared.js", `export const shared = "from public";`);
    await up("cron/helper.js", `export const helper = "from cron";`);
  });

  test("relative imports inside the site work, transitively and across roots", async () => {
    await up(
      "server/imports/ok.js",
      `import deep from "../lib/nested/deep.js";
       import { shared } from "../../public/shared.js";
       import { helper } from "../../cron/helper.js";
       export default (req) => ({ deep: deep(req.query.n), shared, helper });`,
    );
    expect(await (await call("/imports/ok?n=Ada")).json()).toEqual({ deep: "hello Ada!", shared: "from public", helper: "from cron" });
  });

  test("bare, absolute, URL and outside imports are rejected", async () => {
    const cases: Array<[string, string]> = [
      ["lodash", "only relative module imports are allowed: lodash"],
      ["node:fs", "only relative module imports are allowed: node:fs"],
      ["/etc/passwd", "only relative module imports are allowed: /etc/passwd"],
      ["https://example.com/x.js", "only relative module imports are allowed: https://example.com/x.js"],
      ["../../../outside.js", "module path not allowed: ../../../outside.js"],
      ["../../../../../etc/passwd", "module path not allowed: ../../../../../etc/passwd"],
    ];
    for (const [i, [spec, msg]] of cases.entries()) {
      await up(`server/imports/bad${i}.js`, `import x from ${JSON.stringify(spec)}; export default () => x;`);
      await expectError(await call(`/imports/bad${i}`), 500, msg);
    }
  });

  test("dynamic import() follows the same rules", async () => {
    await up("server/imports/dyn-bad.js", `export default async () => { await import("lodash"); return 1; };`);
    await expectError(await call("/imports/dyn-bad"), 500, "only relative module imports are allowed: lodash");
    await up("server/imports/dyn-ok.js", `export default async () => (await import("../lib/format.js")).format("dyn");`);
    expect(await (await call("/imports/dyn-ok")).json()).toBe("hello dyn");
  });

  test("a missing relative module is a 500", async () => {
    await up("server/imports/missing.js", `import x from "./nope.js"; export default () => x;`);
    // Site-relative path only; nothing about the server's filesystem.
    await expectError(await call("/imports/missing"), 500, "could not load module server/imports/nope.js: no such file");
  });
});

describe("reloads", () => {
  test("re-uploading a handler takes effect on the next call", async () => {
    await up("server/reload.js", `export default () => "v1";`);
    expect(await (await call("/reload")).json()).toBe("v1");
    await up("server/reload.js", `export default () => "v2";`);
    expect(await (await call("/reload")).json()).toBe("v2");
  });

  test("module state persists between calls on a warm context", async () => {
    // Not a guarantee to rely on, but observable: a single sequential caller
    // reuses the pooled context, and a re-upload resets it.
    await up("server/counter.js", `let n = 0; export default () => ++n;`);
    expect(await (await call("/counter")).json()).toBe(1);
    expect(await (await call("/counter")).json()).toBe(2);
    await up("server/counter.js", `let n = 100; export default () => ++n;`);
    expect(await (await call("/counter")).json()).toBe(101);
  });

  test("re-uploading an imported module takes effect", async () => {
    await up("server/dep/value.js", `export default "first";`);
    await up("server/dep/main.js", `import v from "./value.js"; export default () => v;`);
    expect(await (await call("/dep/main")).json()).toBe("first");
    await Bun.sleep(5); // dependency reloads are mtime-based
    await up("server/dep/value.js", `export default "second";`);
    expect(await (await call("/dep/main")).json()).toBe("second");
  });

  test("a broken re-upload fails, and a fixed one recovers", async () => {
    await up("server/flaky.js", `export default () => "good";`);
    expect(await (await call("/flaky")).json()).toBe("good");
    await up("server/flaky.js", `export default () => {`);
    expect((await call("/flaky")).status).toBe(500);
    await up("server/flaky.js", `export default () => "good again";`);
    expect(await (await call("/flaky")).json()).toBe("good again");
  });
});

describe("concurrency", () => {
  test("a spinning handler doesn't delay /up or another site's function", async () => {
    // Each context runs on its own thread. Own server, so the spinning context
    // dies with it.
    const own = await startServer();
    try {
      const a = await own.createSite("spin-a");
      const b = await own.createSite("spin-b");
      await own.upload(a.name, a.deployKey, "server/spin.js", `export default () => { for (;;) {} };`);
      await own.upload(b.name, b.deployKey, "server/ok.js", `export default () => "ok";`);
      await own.upload(a.name, a.deployKey, "server/ok.js", `export default () => "a ok";`);
      const spinning = own.fn(a.name, "/spin").catch(() => null);
      await Bun.sleep(200); // let it start spinning
      const t0 = Date.now();
      expect((await fetch(`${own.baseUrl}/up`)).status).toBe(200);
      expect(await (await own.fn(b.name, "/ok")).json()).toBe("ok");
      // Even another handler of the same site.
      expect(await (await own.fn(a.name, "/ok")).json()).toBe("a ok");
      expect(Date.now() - t0).toBeLessThan(2000);
      void spinning;
    } finally {
      await own.stop();
    }
  });

  test("concurrent requests to one handler each get their own result", async () => {
    await up(
      "server/concurrent.js",
      `export default async (req) => {
        await new Promise((r) => setTimeout(r, 20));
        return { n: Number(req.query.n) };
      };`,
    );
    const results = await Promise.all(Array.from({ length: 16 }, (_, i) => call(`/concurrent?n=${i}`)));
    expect(results.every((r) => r.status === 200)).toBe(true);
    const ns = (await Promise.all(results.map((r) => r.json()))).map((b: any) => b.n).sort((a, b) => a - b);
    expect(ns).toEqual(Array.from({ length: 16 }, (_, i) => i));
  });

  test("concurrent calls overlap during awaits (they are not serialised)", async () => {
    await up(
      "server/overlap.js",
      `export default async () => { const t0 = Date.now(); await new Promise((r) => setTimeout(r, 300)); return { t0, t1: Date.now() }; };`,
    );
    const t0 = Date.now();
    const rs = await Promise.all(Array.from({ length: 4 }, () => call("/overlap")));
    expect(rs.every((r) => r.status === 200)).toBe(true);
    // Four 300 ms waits: serialised would be >= 1200 ms.
    expect(Date.now() - t0).toBeLessThan(1100);
  });
});
