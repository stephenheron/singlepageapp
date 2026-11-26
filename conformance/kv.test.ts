// The browser-facing KV store (/__kv): CRUD, value cap, visibility classes, quotas.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { Database } from "bun:sqlite";
import { startServer, type TestServer, type CreatedSite } from "./harness.ts";

const JSON_CT = "application/json";
const MAX = 256 * 1024;

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

const kv = (site: string, key: string | null, init?: RequestInit) =>
  srv.fetch(site, key === null ? "/__kv" : `/__kv/${encodeURIComponent(key)}`, init);
const put = (site: string, key: string, body: BodyInit) => kv(site, key, { method: "PUT", body });

async function expectAbsent(r: Response): Promise<void> {
  expect(r.status).toBe(404);
  expect(r.headers.get("content-type")).toBe(JSON_CT);
  expect(await r.text()).toBe("null");
}

describe("CRUD", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("kv-crud");
  });

  test("a new site lists no keys", async () => {
    const r = await kv(s.name, null);
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe(JSON_CT);
    expect(await r.text()).toBe("[]");
  });

  test("put / get round-trips the exact body text", async () => {
    const r = await put(s.name, "obj", '{ "x": 1,  "y": [true] }');
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe(JSON_CT);
    expect(await r.text()).toBe('{"ok":true}');
    const g = await kv(s.name, "obj");
    expect(g.status).toBe(200);
    expect(g.headers.get("content-type")).toBe(JSON_CT);
    expect(await g.text()).toBe('{ "x": 1,  "y": [true] }'); // stored verbatim, not re-serialised
  });

  test("non-JSON bodies are rejected with 400", async () => {
    for (const body of ["not json at all", "", "{", "1 2", "'x'", "NaN"]) {
      const r = await put(s.name, "raw", body);
      expect([body, r.status, r.headers.get("content-type"), await r.json()]).toEqual([body, 400, JSON_CT, { error: "value must be JSON" }]);
    }
    await expectAbsent(await kv(s.name, "raw"));
  });

  test("a missing key is 404 with body null", async () => {
    await expectAbsent(await kv(s.name, "missing"));
  });

  test("delete removes; deleting a missing key is still ok", async () => {
    await put(s.name, "temp", "1");
    const d = await kv(s.name, "temp", { method: "DELETE" });
    expect(d.status).toBe(200);
    expect(await d.text()).toBe('{"ok":true}');
    await expectAbsent(await kv(s.name, "temp"));
    expect(await (await kv(s.name, "never", { method: "DELETE" })).text()).toBe('{"ok":true}');
  });

  test("the list is sorted", async () => {
    const t = await srv.createSite("kv-list");
    for (const k of ["b", "a", "c:1", "B", "a:z"]) await put(t.name, k, "1");
    expect(await (await kv(t.name, null)).json()).toEqual(["B", "a", "a:z", "b", "c:1"]);
    // A trailing slash is the list too.
    expect(await (await srv.fetch(t.name, "/__kv/")).json()).toEqual(["B", "a", "a:z", "b", "c:1"]);
  });

  test("keys are percent-decoded; unencoded slashes are part of the key", async () => {
    await put(s.name, "a/b c", '"slash"');
    expect(await (await srv.fetch(s.name, "/__kv/a%2Fb%20c")).text()).toBe('"slash"');
    expect(await (await srv.fetch(s.name, "/__kv/a/b%20c")).text()).toBe('"slash"');
    await put(s.name, "ключ✓", '"unicode"');
    expect(await (await kv(s.name, "ключ✓")).text()).toBe('"unicode"');
    expect(await (await kv(s.name, null)).json()).toContain("ключ✓");
  });

  test("overwriting replaces the value", async () => {
    await put(s.name, "v", "1");
    await put(s.name, "v", "2");
    expect(await (await kv(s.name, "v")).text()).toBe("2");
  });

  test("unsupported methods are 405", async () => {
    for (const [key, method] of [
      ["x", "POST"],
      ["x", "PATCH"],
      [null, "PUT"],
      [null, "POST"],
      [null, "DELETE"],
    ] as const) {
      const r = await kv(s.name, key, { method, body: method === "DELETE" ? undefined : "1" });
      expect(r.status).toBe(405);
      expect(r.headers.get("content-type")).toBe(JSON_CT);
      expect(await r.json()).toEqual({ error: "method not allowed" });
    }
  });

  test("malformed percent-encoding in the key is 400", async () => {
    const r = await srv.raw(s.name, "GET", "/__kv/%E0%A4%A");
    expect(r.status).toBe(400);
    expect(r.text).toBe('{"error":"malformed key encoding"}');
  });

  test("the user:* namespace is hidden from /__kv for every method", async () => {
    for (const method of ["GET", "PUT", "DELETE"]) {
      await expectAbsent(await kv(s.name, "user:someone:k", { method, body: method === "PUT" ? '"x"' : undefined }));
    }
    // the PUT above was not stored
    expect(await (await kv(s.name, null)).json()).not.toContain("user:someone:k");
  });

  test("the user: prefix is case-sensitive", async () => {
    expect((await put(s.name, "USER:someone:k", '"shared"')).status).toBe(200);
    expect(await (await kv(s.name, "USER:someone:k")).text()).toBe('"shared"');
    expect(await (await kv(s.name, null)).json()).toContain("USER:someone:k");
  });

  test("values persist in data/kv.sqlite (kv table schema)", async () => {
    await put(s.name, "disk", '{"on":"disk"}');
    const db = new Database(srv.sitePath(s.name, "data", "kv.sqlite"), { readonly: true });
    try {
      const cols = (db.query("PRAGMA table_info(kv)").all() as { name: string }[]).map((c) => c.name);
      expect(cols).toEqual(["key", "value", "class", "updated_at"]);
      const row = db.query("SELECT value, class, updated_at FROM kv WHERE key = ?").get("disk") as any;
      expect(row.value).toBe('{"on":"disk"}');
      expect(row.class).toBe("readwrite");
      expect(Math.abs(row.updated_at - Date.now())).toBeLessThan(60_000);
    } finally {
      db.close();
    }
  });
});

describe("256 KB value cap", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("kv-cap");
  });
  const tooLarge = async (r: { status: number; text: string } | Response) => {
    const status = r.status;
    const text = r instanceof Response ? await r.text() : r.text;
    expect(status).toBe(413);
    expect(JSON.parse(text)).toEqual({ error: "value too large" });
  };

  // A JSON string value of exactly `n` bytes.
  const jsonText = (n: number) => `"${"a".repeat(n - 2)}"`;

  test("exactly 256 KB is accepted", async () => {
    expect((await put(s.name, "max", jsonText(MAX))).status).toBe(200);
    expect((await (await kv(s.name, "max")).text()).length).toBe(MAX);
  });

  test("256 KB + 1 byte is 413", async () => {
    await tooLarge(await put(s.name, "over", jsonText(MAX + 1)));
    await expectAbsent(await kv(s.name, "over"));
  });

  test("the cap counts UTF-8 bytes, not characters", async () => {
    // 87382 × "é" (2 bytes) = 174764 bytes: fine. 131072 × "é" + 2 quotes = 262146 bytes: too large.
    expect((await put(s.name, "utf8-ok", `"${"é".repeat(87382)}"`)).status).toBe(200);
    await tooLarge(await put(s.name, "utf8-over", `"${"é".repeat(MAX / 2)}"`));
  });

  test("a declared Content-Length over the cap is rejected even if the body is small", async () => {
    const r = await srv.raw(s.name, "PUT", "/__kv/liar", { headers: { "Content-Length": String(MAX + 1) }, body: '"x"' });
    await tooLarge(r);
  });

  test("a chunked body over the cap is rejected by its actual size", async () => {
    const big = jsonText(MAX + 10);
    const r = await srv.raw(s.name, "PUT", "/__kv/chunked", {
      headers: { "Transfer-Encoding": "chunked" },
      body: `${big.length.toString(16)}\r\n${big}\r\n0\r\n\r\n`,
    });
    await tooLarge(r);
    const ok = await srv.raw(s.name, "PUT", "/__kv/chunked-ok", {
      headers: { "Transfer-Encoding": "chunked" },
      body: `7\r\n"hello"\r\n0\r\n\r\n`,
    });
    expect(ok.status).toBe(200);
    expect(await (await kv(s.name, "chunked-ok")).text()).toBe('"hello"');
  });
});

describe("visibility classes", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("kv-classes");
    await srv.upload(
      s.name,
      s.deployKey,
      "server/setup.js",
      `export default (req, ctx) => {
        ctx.kv.set("secret", "s3cret", { class: "private" });
        ctx.kv.set("config", { theme: "dark" }, { class: "readonly" });
        ctx.kv.set("open", 1, { class: "readwrite" });
        ctx.kv.set("plain", 1);
        ctx.kv.set("later", 1);
        ctx.kv.setClass("later", "private");
        ctx.kv.setClass("ghost", "private"); // no-op on an absent key
        return "ok";
      };`,
    );
    await srv.upload(s.name, s.deployKey, "server/read.js", `export default (req, ctx) => ctx.kv.get(req.query.k);`);
    await srv.upload(
      s.name,
      s.deployKey,
      "server/reset.js",
      `export default (req, ctx) => { ctx.kv.set("config", { theme: "light" }); return "ok"; };`,
    );
    expect(await (await srv.fn(s.name, "/setup")).json()).toBe("ok");
  });
  const backend = async (k: string) => (await srv.fn(s.name, `/read?k=${encodeURIComponent(k)}`)).json();

  test("private keys look absent for every method", async () => {
    for (const key of ["secret", "later"]) {
      await expectAbsent(await kv(s.name, key));
      await expectAbsent(await put(s.name, key, '"overwritten"'));
      await expectAbsent(await kv(s.name, key, { method: "DELETE" }));
    }
    expect(await backend("secret")).toBe("s3cret"); // untouched by the client PUT/DELETE
    expect(await backend("later")).toBe(1);
  });

  test("private keys are not listed", async () => {
    const keys = await (await kv(s.name, null)).json();
    expect(keys).toEqual(["config", "open", "plain"]);
  });

  test("readonly keys are readable but client writes are 403", async () => {
    expect(await (await kv(s.name, "config")).json()).toEqual({ theme: "dark" });
    for (const method of ["PUT", "DELETE"]) {
      const r = await kv(s.name, "config", { method, body: method === "PUT" ? "{}" : undefined });
      expect(r.status).toBe(403);
      expect(r.headers.get("content-type")).toBe(JSON_CT);
      expect(await r.json()).toEqual({ error: "read-only key" });
    }
    expect(await (await kv(s.name, "config")).json()).toEqual({ theme: "dark" });
  });

  test("a plain backend set preserves an existing class", async () => {
    await srv.fn(s.name, "/reset");
    expect(await (await kv(s.name, "config")).json()).toEqual({ theme: "light" });
    expect((await put(s.name, "config", "{}")).status).toBe(403); // still readonly
  });

  test("readwrite and default keys are client-writable", async () => {
    for (const key of ["open", "plain"]) {
      expect((await put(s.name, key, "2")).status).toBe(200);
      expect(await (await kv(s.name, key)).text()).toBe("2");
    }
  });

  test("setClass on an absent key does nothing", async () => {
    // The key was never created, so a client may now create it as readwrite.
    expect((await put(s.name, "ghost", "1")).status).toBe(200);
    expect(await (await kv(s.name, "ghost")).text()).toBe("1");
  });

  test("a client write never changes a key's class", async () => {
    const r = await srv.fn(s.name, "/read?k=plain");
    expect(await r.json()).toBe(2);
    expect(await (await kv(s.name, "plain")).text()).toBe("2");
  });

  test("an invalid class is rejected in server code", async () => {
    await srv.upload(s.name, s.deployKey, "server/bad.js", `export default (req, ctx) => ctx.kv.set("x", 1, { class: "secret" });`);
    const r = await srv.fn(s.name, "/bad");
    expect(r.status).toBe(500);
    expect(await r.json()).toEqual({ error: "invalid kv class: secret" });
    await srv.upload(s.name, s.deployKey, "server/bad2.js", `export default (req, ctx) => ctx.kv.setClass("open", "nope");`);
    expect(await (await srv.fn(s.name, "/bad2")).json()).toEqual({ error: "invalid kv class: nope" });
  });
});

describe("quotas", () => {
  // A dedicated instance with tiny limits.
  let q: TestServer;
  beforeAll(async () => {
    q = await startServer({
      env: {
        SINGLEPAGE_MAX_SITE_KV_BYTES: "1000",
        SINGLEPAGE_MAX_SITE_KV_ROWS: "4",
        SINGLEPAGE_MAX_USER_KV_KEYS: "2",
        SINGLEPAGE_MAX_USER_KV_BYTES: "200",
        SINGLEPAGE_MAX_USER_POOL_KV_ROWS: "3",
      },
    });
  });
  afterAll(() => q?.stop());

  const qput = (site: string, key: string, body: string, headers: Record<string, string> = {}) =>
    q.fetch(site, `/__kv/${encodeURIComponent(key)}`, { method: "PUT", body, headers });
  async function expectQuota(r: Response): Promise<void> {
    expect(r.status).toBe(507);
    expect(r.headers.get("content-type")).toBe(JSON_CT);
    expect(await r.json()).toEqual({ error: "storage quota exceeded" });
  }

  test("total bytes (key + value, UTF-8) are capped", async () => {
    const s = await q.createSite("q-bytes");
    // A JSON string of `n` bytes.
    const text = (n: number) => `"${"a".repeat(n - 2)}"`;
    // "k1" + 498 bytes = 500; "k2" + 248 × "é" in quotes (498 bytes) = 500 -> exactly 1000.
    expect((await qput(s.name, "k1", text(498))).status).toBe(200);
    expect((await qput(s.name, "k2", `"${"é".repeat(248)}"`)).status).toBe(200);
    await expectQuota(await qput(s.name, "k3", "0"));
    // Overwriting with a smaller value frees bytes (k1 -> 490, total 990).
    expect((await qput(s.name, "k1", text(488))).status).toBe(200);
    expect((await qput(s.name, "k3", text(8))).status).toBe(200);
    await expectQuota(await qput(s.name, "k3", text(9))); // an overwrite that grows
    // Deleting frees bytes (total 500).
    await q.fetch(s.name, "/__kv/k2", { method: "DELETE" });
    expect((await qput(s.name, "k3", text(508))).status).toBe(200);
    await expectQuota(await qput(s.name, "k4", "1"));
  });

  test("total rows are capped; overwrites at the cap are fine", async () => {
    const s = await q.createSite("q-rows");
    for (const k of ["a", "b", "c", "d"]) expect((await qput(s.name, k, "1")).status).toBe(200);
    await expectQuota(await qput(s.name, "e", "1"));
    expect((await qput(s.name, "a", "2")).status).toBe(200);
    await q.fetch(s.name, "/__kv/a", { method: "DELETE" });
    expect((await qput(s.name, "e", "1")).status).toBe(200);
  });

  test("per-user keys under /__me/kv are capped", async () => {
    const s = await q.createSite("q-user");
    const me = await q.fetch(s.name, "/__me");
    const cookie = me.headers.getSetCookie()[0]!.split(";")[0]!;
    const mput = (k: string) => q.fetch(s.name, `/__me/kv/${k}`, { method: "PUT", body: "1", headers: { cookie } });
    expect((await mput("one")).status).toBe(200);
    expect((await mput("two")).status).toBe(200);
    await expectQuota(await mput("three"));
    expect((await mput("one")).status).toBe(200); // overwrite is fine
    // Another visitor has their own allowance.
    const other = await q.fetch(s.name, "/__me/kv/one", { method: "PUT", body: "1" });
    expect(other.status).toBe(200);
  });

  test("per-user bytes under /__me/kv are capped", async () => {
    const s = await q.createSite("q-user-bytes");
    const me = await q.fetch(s.name, "/__me");
    const cookie = me.headers.getSetCookie()[0]!.split(";")[0]!;
    const mput = (k: string, body: string) => q.fetch(s.name, `/__me/kv/${k}`, { method: "PUT", body, headers: { cookie } });
    // Stored as "user:<36-char id>:big" (45 bytes) + a 150-byte value = 195.
    expect((await mput("big", `"${"a".repeat(148)}"`)).status).toBe(200);
    // Another 46 bytes would make 241.
    await expectQuota(await mput("x", "1"));
    expect(await (await q.fetch(s.name, "/__me/kv", { headers: { cookie } })).json()).toEqual(["big"]);
  });

  test("visitors share their own pool, apart from the site's keys", async () => {
    const s = await q.createSite("q-user-pool");
    // Three visitors (cookie-less requests each get a new id) fill the pool of 3 keys.
    for (let i = 0; i < 3; i++) expect((await q.fetch(s.name, "/__me/kv/k", { method: "PUT", body: "1" })).status).toBe(200);
    await expectQuota(await q.fetch(s.name, "/__me/kv/k", { method: "PUT", body: "1" }));
    // The site's own keys are unaffected.
    expect((await qput(s.name, "a", "1")).status).toBe(200);
  });

  test("server code hitting a quota gets an exception -> 500 with the reason", async () => {
    const s = await q.createSite("q-fn");
    await q.upload(s.name, s.deployKey, "server/fill.js", `export default (req, ctx) => { ctx.kv.set("big", "x".repeat(2000)); };`);
    await q.upload(s.name, s.deployKey, "server/rows.js", `export default (req, ctx) => { for (let i = 0; i < 5; i++) ctx.kv.set("r" + i, 1); };`);
    await q.upload(
      s.name,
      s.deployKey,
      "server/user.js",
      `export default (req, ctx) => { for (let i = 0; i < 3; i++) ctx.user.kv.set("u" + i, 1); };`,
    );
    let r = await q.fn(s.name, "/fill");
    expect(r.status).toBe(500);
    expect(await r.json()).toEqual({ error: "site storage limit exceeded (1000 bytes)" });
    r = await q.fn(s.name, "/rows");
    expect(await r.json()).toEqual({ error: "site key limit exceeded (4 keys)" });
    const t = await q.createSite("q-fn-user");
    await q.upload(
      t.name,
      t.deployKey,
      "server/user.js",
      `export default (req, ctx) => { for (let i = 0; i < 3; i++) ctx.user.kv.set("u" + i, 1); };`,
    );
    r = await q.fn(t.name, "/user");
    expect(await r.json()).toEqual({ error: "per-user key limit exceeded (2 keys)" });
  });

  test("quota counters live beside the rows in kv.sqlite", async () => {
    const s = await q.createSite("q-counters");
    await qput(s.name, "ab", "123");
    await qput(s.name, "c", "4");
    await qput(s.name, "c", "45");
    const db = new Database(q.sitePath(s.name, "data", "kv.sqlite"), { readonly: true });
    try {
      expect(db.query("SELECT bytes, keys FROM usage WHERE pool = 'site'").get()).toEqual({ bytes: 8, keys: 2 });
    } finally {
      db.close();
    }
    // site.sqlite holds no KV state.
    const site = new Database(q.sitePath(s.name, "data", "site.sqlite"), { readonly: true });
    try {
      const tables = site.query("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name").all();
      expect(tables).toEqual([{ name: "logs" }, { name: "meta" }, { name: "stats" }]);
    } finally {
      site.close();
    }
  });
});
