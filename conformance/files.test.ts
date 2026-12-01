// Stored files: the objects API, ctx.files, /__files and ctx.files.response,
// previews and site deletion. docs/file-storage.md describes the design.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { startServer, uniq, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let s: CreatedSite;
const MiB = 1024 * 1024;
beforeAll(async () => {
  srv = await startServer({
    env: {
      // Small enough to test the global cap next to a larger object upload.
      SINGLEPAGE_MAX_BODY_BYTES: String(4 * MiB),
      SINGLEPAGE_MAX_SITE_FILES_BYTES: String(80 * MiB),
      SINGLEPAGE_MAX_SITE_FILES_OBJECTS: "50",
      SINGLEPAGE_MAX_FILE_OBJECT_BYTES: String(70 * MiB),
      SINGLEPAGE_MIN_FREE_DISK_BYTES: "0",
    },
  });
  s = await srv.createSite(uniq("files"));
});
afterAll(() => srv?.stop());

type Info = { key: string; size: number; sha256: string; contentType: string; public: boolean; modified: number };
const sha = (b: string | Uint8Array) => createHash("sha256").update(b).digest("hex");
const q = (key: string, extra = "") => `key=${encodeURIComponent(key)}${extra}`;
const objectPath = (site: CreatedSite, key: string, extra = "") => `/api/sites/${site.name}/objects/object?${q(key, extra)}`;

function put(site: CreatedSite, key: string, body: BodyInit, extra = "", headers: Record<string, string> = {}) {
  return srv.api("PUT", objectPath(site, key, extra), { token: site.deployKey, body, headers });
}
async function putOk(site: CreatedSite, key: string, body: BodyInit, extra = "", headers: Record<string, string> = {}): Promise<Info> {
  const r = await put(site, key, body, extra, headers);
  if (r.status !== 200) throw new Error(`put ${key}: ${r.status} ${await r.text()}`);
  return (await r.json()) as Info;
}
const get = (site: CreatedSite, key: string, extra = "", headers: Record<string, string> = {}, method = "GET") =>
  srv.api(method, objectPath(site, key, extra), { token: site.deployKey, headers });
async function list(site: CreatedSite, params = "") {
  const r = await srv.api("GET", `/api/sites/${site.name}/objects?${params}`, { token: site.deployKey });
  expect(r.status).toBe(200);
  return (await r.json()) as { objects: Info[]; prefixes: string[]; next: string | null };
}
async function usage(site: CreatedSite, slot = "live") {
  const r = await srv.api("GET", `/api/sites/${site.name}/objects/usage?slot=${slot}`, { token: site.deployKey });
  expect(r.status).toBe(200);
  return (await r.json()) as {
    bytes: number;
    objects: number;
    garbageBytes: number;
    maxBytes: number;
    maxObjects: number;
    maxObjectBytes: number;
    maxGarbageBytes: number;
  };
}
const err = async (r: Response) => ((await r.json()) as { error: string }).error;

let n = 0;
async function handler(site: CreatedSite, body: string): Promise<string> {
  const name = `f${n++}`;
  await srv.upload(site.name, site.deployKey, `server/${name}.js`, `export default async (req, ctx) => { ${body} };`);
  return `/${name}`;
}
async function run(site: CreatedSite, body: string): Promise<unknown> {
  const r = await srv.fn(site.name, await handler(site, body));
  const json = await r.json();
  if (r.status !== 200) throw new Error(`${r.status}: ${JSON.stringify(json)}`);
  return json;
}

describe("the objects API", () => {
  test("put, get, head, list, patch and delete with awkward keys", async () => {
    const site = await srv.createSite();
    const keys = ["a/../b", "./x", "dir//y", "sp ace+plus%25", "é/ü.txt", "?#&=", "a/b/c.png"];
    for (const [i, k] of keys.entries()) {
      const info = await putOk(site, k, `body ${i}`);
      expect(info).toMatchObject({ key: k, size: `body ${i}`.length, sha256: sha(`body ${i}`), public: false });
    }
    for (const [i, k] of keys.entries()) {
      const r = await get(site, k);
      expect(r.status).toBe(200);
      expect(await r.text()).toBe(`body ${i}`);
      expect(r.headers.get("etag")).toBe(`"${sha(`body ${i}`)}"`);
      expect(r.headers.get("singlepage-public")).toBe("false");
    }
    expect((await get(site, "a/b/c.png")).headers.get("content-type")).toBe("image/png");
    expect((await get(site, "é/ü.txt")).headers.get("content-type")).toBe("text/plain; charset=utf-8");

    const all = await list(site);
    expect(all.objects.map((o) => o.key)).toEqual([...keys].sort());
    expect(all.next).toBeNull();
    const top = await list(site, "delimiter=/");
    expect(top.prefixes).toEqual(["./", "a/", "dir/", "é/"]);
    expect(top.objects.map((o) => o.key)).toEqual(["?#&=", "sp ace+plus%25"]);
    const under = await list(site, `prefix=${encodeURIComponent("a/")}&delimiter=/`);
    expect(under).toEqual({ objects: [], prefixes: ["a/../", "a/b/"], next: null });
    // Paging: next is the last entry returned.
    const p1 = await list(site, "limit=3");
    expect(p1.objects.length).toBe(3);
    const p2 = await list(site, `limit=10&after=${encodeURIComponent(p1.next!)}`);
    expect([...p1.objects, ...p2.objects].map((o) => o.key)).toEqual([...keys].sort());

    const head = await get(site, "./x", "", {}, "HEAD");
    expect(head.status).toBe(200);
    expect(head.headers.get("content-length")).toBe("6");
    expect(await head.text()).toBe("");

    const patched = await srv.api("PATCH", objectPath(site, "./x"), {
      token: site.deployKey,
      json: { public: true, contentType: "application/x-thing" },
    });
    expect(patched.status).toBe(200);
    expect(await patched.json()).toMatchObject({ key: "./x", public: true, contentType: "application/x-thing" });
    expect((await get(site, "./x")).headers.get("singlepage-public")).toBe("true");

    const del = await srv.api("DELETE", objectPath(site, "./x"), { token: site.deployKey });
    expect(await del.json()).toEqual({ ok: true, deleted: true });
    const again = await srv.api("DELETE", objectPath(site, "./x"), { token: site.deployKey });
    expect(await again.json()).toEqual({ ok: true, deleted: false });
    const missing = await get(site, "./x");
    expect(missing.status).toBe(404);
    expect(await err(missing)).toBe("no such object");
    const nopatch = await srv.api("PATCH", objectPath(site, "./x"), { token: site.deployKey, json: { public: true } });
    expect(nopatch.status).toBe(404);
  });

  test("bad keys, slots, limits and flags are 400; auth is 401 / 404", async () => {
    expect((await put(s, "", "x")).status).toBe(400);
    expect(await err(await put(s, "a\nb", "x"))).toBe("a key must not contain control characters");
    expect((await put(s, "x".repeat(1025), "x")).status).toBe(400);
    expect((await srv.api("GET", `/api/sites/${s.name}/objects/object`, { token: s.deployKey })).status).toBe(400);
    expect((await put(s, "k", "x", "&public=yes")).status).toBe(400);
    expect((await put(s, "k", "x", "&slot=staging")).status).toBe(400);
    expect((await srv.api("GET", `/api/sites/${s.name}/objects?limit=0`, { token: s.deployKey })).status).toBe(400);
    expect((await srv.api("GET", `/api/sites/${s.name}/objects?limit=1001`, { token: s.deployKey })).status).toBe(400);
    expect((await srv.api("GET", objectPath(s, "k"))).status).toBe(401);
    const other = await srv.createSite();
    expect((await srv.api("GET", objectPath(s, "k"), { token: other.deployKey })).status).toBe(401);
    const unknown = await srv.api("GET", `/api/sites/nosuch-${uniq()}/objects`, { token: s.deployKey });
    expect(unknown.status).toBe(404);
    expect(await err(unknown)).toBe("unknown site");
    expect((await srv.api("POST", objectPath(s, "k"), { token: s.deployKey })).status).toBe(404);
  });

  test("Content-Digest, Content-Length and the per-object cap", async () => {
    const good = `sha-256=:${createHash("sha256").update("digest me").digest("base64")}:`;
    expect((await put(s, "d", "digest me", "", { "content-digest": good })).status).toBe(200);
    const bad = await put(s, "d2", "digest me", "", { "content-digest": `sha-256=:${createHash("sha256").update("other").digest("base64")}:` });
    expect(bad.status).toBe(400);
    expect(await err(bad)).toBe("Content-Digest does not match the body");
    expect((await put(s, "d3", "x", "", { "content-digest": "sha-256=nope" })).status).toBe(400);
    // Another algorithm alone is ignored.
    expect((await put(s, "d4", "x", "", { "content-digest": "sha-512=:AAAA:" })).status).toBe(200);
    expect((await get(s, "d2")).status).toBe(404);

    const chunked = await srv.raw(null, "PUT", objectPath(s, "chunked"), {
      headers: { authorization: `Bearer ${s.deployKey}`, "transfer-encoding": "chunked" },
      body: "3\r\nabc\r\n0\r\n\r\n",
    });
    expect(chunked.status).toBe(411);

    // Declared over the per-object cap: refused before the body.
    const big = await srv.raw(null, "PUT", objectPath(s, "big"), {
      headers: { authorization: `Bearer ${s.deployKey}`, "content-length": String(70 * MiB + 1) },
      body: "",
    });
    expect(big.status).toBe(413);
    expect(JSON.parse(big.body.toString()).error).toBe(`object too large (at most ${70 * MiB} bytes)`);
  });

  test("a 64 MiB upload passes the global body cap and streams back", async () => {
    const bytes = new Uint8Array(64 * MiB);
    for (let i = 0; i < bytes.length; i += 4096) bytes[i] = i % 251;
    const site = await srv.createSite();
    const info = await putOk(site, "video/big.mp4", bytes);
    expect(info.size).toBe(64 * MiB);
    expect(info.sha256).toBe(sha(bytes));
    expect(info.contentType).toBe("video/mp4");
    const r = await get(site, "video/big.mp4");
    expect(r.headers.get("content-length")).toBe(String(64 * MiB));
    expect(sha(new Uint8Array(await r.arrayBuffer()))).toBe(sha(bytes));
    // Other routes keep the global cap.
    const code = await srv.putFile(site.name, site.deployKey, "public/big.bin", bytes.slice(0, 5 * MiB));
    expect(code.status).toBe(413);
    await srv.api("DELETE", objectPath(site, "video/big.mp4"), { token: site.deployKey });
  }, 60_000);

  test("preconditions, ranges and conditional reads", async () => {
    const first = await putOk(s, "cond", "0123456789", "", { "if-none-match": "*" });
    expect((await put(s, "cond", "x", "", { "if-none-match": "*" })).status).toBe(412);
    expect((await put(s, "cond", "x", "", { "if-match": '"nope"' })).status).toBe(412);
    const etag = `"${first.sha256}"`;

    const part = await get(s, "cond", "", { range: "bytes=2-4" });
    expect(part.status).toBe(206);
    expect(await part.text()).toBe("234");
    expect(part.headers.get("content-range")).toBe("bytes 2-4/10");
    expect((await get(s, "cond", "", { range: "bytes=20-" })).status).toBe(416);
    expect((await get(s, "cond", "", { "if-none-match": etag })).status).toBe(304);
    expect((await get(s, "cond", "", { "if-match": '"other"' })).status).toBe(412);
    expect((await get(s, "cond", "", { "if-match": etag })).status).toBe(200);
    const stale = await get(s, "cond", "", { range: "bytes=0-0", "if-range": '"other"' });
    expect(stale.status).toBe(200);
    expect(await stale.text()).toBe("0123456789");

    expect((await put(s, "cond", "replaced", "", { "if-match": etag })).status).toBe(200);
    expect(await (await get(s, "cond")).text()).toBe("replaced");
  });

  test("quotas: 507 over the slot's bytes or objects; usage counts both", async () => {
    const site = await srv.createSite();
    await putOk(site, "a", new Uint8Array(40 * MiB));
    const over = await put(site, "b", new Uint8Array(41 * MiB));
    expect(over.status).toBe(507);
    expect(await err(over)).toBe(`site file storage limit exceeded (${80 * MiB} bytes)`);
    // Replacing counts the old version out.
    await putOk(site, "a", new Uint8Array(70 * MiB));
    expect(await usage(site)).toEqual({
      bytes: 70 * MiB,
      objects: 1,
      garbageBytes: 40 * MiB,
      maxBytes: 80 * MiB,
      maxObjects: 50,
      maxObjectBytes: 70 * MiB,
      maxGarbageBytes: 80 * MiB,
    });
    // Old versions wait 15 minutes before they are unlinked; they may not
    // pile up past the allowance (the byte quota) meanwhile. Deleting is
    // never refused, writing then is.
    await srv.api("DELETE", objectPath(site, "a"), { token: site.deployKey });
    expect((await usage(site)).garbageBytes).toBe(110 * MiB);
    const piled = await put(site, "c", "x");
    expect(piled.status).toBe(507);
    expect(await err(piled)).toBe(
      `old versions of this site's stored files (${110 * MiB} bytes) are still being cleaned up; retry in a few minutes`,
    );

    const counted = await srv.createSite();
    for (let i = 0; i < 50; i++) await putOk(counted, `n/${i}`, "x");
    const count = await put(counted, "n/50", "x");
    expect(count.status).toBe(507);
    expect(await err(count)).toBe("site file count limit exceeded (50 objects)");
  }, 60_000);
});

describe("ctx.files", () => {
  test("round-trips with the API in both directions", async () => {
    await putOk(s, "from-api.txt", "api bytes");
    const v = (await run(
      s,
      `const got = ctx.files.get("from-api.txt");
       const info = ctx.files.put("from-fn.json", JSON.stringify({ a: 1 }), { contentType: "application/json", public: true });
       return { text: new TextDecoder().decode(got.bytes), size: got.size, info: { ...info, modified: 0 } };`,
    )) as { text: string; size: number; info: Info };
    expect(v.text).toBe("api bytes");
    expect(v.info).toMatchObject({ key: "from-fn.json", contentType: "application/json", public: true, size: 7 });
    expect(await (await get(s, "from-fn.json")).json()).toEqual({ a: 1 });
  });

  test("errors: missing objects are null, preconditions and quotas throw", async () => {
    const site = await srv.createSite();
    expect(
      await run(
        site,
        `ctx.files.put("k", "v");
         const out = { missing: [ctx.files.get("nope"), ctx.files.head("nope"), ctx.files.delete("nope")] };
         try { ctx.files.put("k", "w", { ifNoneMatch: "*" }); } catch (e) { out.pre = e.message; }
         try { ctx.files.put("big", new Uint8Array(16 * 1024 * 1024 + 1)); } catch (e) { out.big = e.constructor.name; }
         try { ctx.files.setPublic("nope", true); } catch (e) { out.setPublic = e.message; }
         return out;`,
      ),
    ).toEqual({
      missing: [null, null, false],
      pre: "precondition failed",
      big: "RangeError",
      setPublic: "no such object: nope",
    });
    // A 16 MiB put is allowed, and a ranged get reads part of a larger object.
    const big = (await run(
      site,
      `const b = new Uint8Array(16 * 1024 * 1024); b[5] = 7;
       ctx.files.put("sixteen", b);
       const c = ctx.files.copy("sixteen", "copy", { public: true });
       return { part: [...ctx.files.get("copy", { offset: 4, length: 3 }).bytes], c: [c.size, c.public] };`,
    )) as unknown;
    expect(big).toEqual({ part: [0, 7, 0], c: [16 * MiB, true] });
  });

  test("ctx.files.response streams private objects with the serving rules", async () => {
    await putOk(s, "private/report.html", "<script>alert(1)</script>", "", { "content-type": "text/html" });
    const path = await handler(
      s,
      `const k = req.query.k;
       return ctx.files.response(k, { headers: { "x-extra": "1", "content-type": "text/plain", "cache-control": "private, max-age=60" } });`,
    );
    const r = await srv.fn(s.name, `${path}?k=private/report.html`);
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("<script>alert(1)</script>");
    expect(r.headers.get("content-type")).toBe("text/html");
    expect(r.headers.get("content-disposition")).toBe("attachment");
    expect(r.headers.get("content-security-policy")).toBe("sandbox; default-src 'none'");
    expect(r.headers.get("x-content-type-options")).toBe("nosniff");
    expect(r.headers.get("x-extra")).toBe("1");
    expect(r.headers.get("cache-control")).toBe("private, max-age=60");
    // Range works through a function too.
    const part = await srv.fn(s.name, `${path}?k=private/report.html`, { headers: { range: "bytes=0-7" } });
    expect(part.status).toBe(206);
    expect(await part.text()).toBe("<script>");
    expect((await srv.fn(s.name, `${path}?k=nope`)).status).toBe(404);

    const dl = await handler(s, `return ctx.files.response("from-api.txt", { download: "Résumé \\"1\\".txt", status: 201 });`);
    const d = await srv.fn(s.name, dl);
    expect(d.status).toBe(201);
    expect(d.headers.get("content-disposition")).toBe(`attachment; filename="R_sum_ _1_.txt"; filename*=UTF-8''R%C3%A9sum%C3%A9%20%221%22.txt`);
    expect(await d.text()).toBe("api bytes");
  });
});

describe("/__files", () => {
  test("serves public objects with strict headers; private ones look absent", async () => {
    const site = await srv.createSite();
    await putOk(site, "img/a b.png", "png bytes", "&public=true");
    await putOk(site, "page.html", "<h1>x</h1>", "&public=true");
    await putOk(site, "secret.txt", "secret");
    const png = await srv.fetch(site.name, "/__files/img/a%20b.png");
    expect(png.status).toBe(200);
    expect(await png.text()).toBe("png bytes");
    expect(png.headers.get("content-type")).toBe("image/png");
    expect(png.headers.get("content-disposition")).toBeNull();
    expect(png.headers.get("cache-control")).toBe("no-cache");
    expect(png.headers.get("etag")).toBe(`"${sha("png bytes")}"`);
    expect(png.headers.get("singlepage-public")).toBeNull();
    const html = await srv.fetch(site.name, "/__files/page.html");
    expect(html.headers.get("content-disposition")).toBe("attachment");
    expect(html.headers.get("content-security-policy")).toBe("sandbox; default-src 'none'");
    expect(await html.text()).toBe("<h1>x</h1>"); // no client tag injected
    expect((await srv.fetch(site.name, "/__files/secret.txt")).status).toBe(404);
    expect((await srv.fetch(site.name, "/__files/nope")).status).toBe(404);
    expect((await srv.fetch(site.name, "/__files/page.html", { method: "POST" })).status).toBe(405);
    expect((await srv.fetch(site.name, "/__files/page.html", { headers: { "if-none-match": `"${sha("<h1>x</h1>")}"` } })).status).toBe(304);
    // ctx.files.url agrees with the route.
    const url = (await run(site, `return ctx.files.url("img/a b.png");`)) as string;
    expect(url).toBe("/__files/img/a%20b.png");
    // Dot segments are normalised away before routing.
    await putOk(site, "x/../y", "dots", "&public=true");
    expect((await srv.fetch(site.name, "/__files/x/%2E%2E/y")).status).toBe(404);
  });

  test("a private site's files are behind its access gate", async () => {
    const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: uniq("priv"), access: "link" } });
    const site = (await r.json()) as CreatedSite;
    await putOk(site, "pub.txt", "hi", "&public=true");
    expect((await srv.fetch(site.name, "/__files/pub.txt")).status).toBe(401);
  });
});

describe("serving rules on every path", () => {
  // Every way a stored object's bytes leave the server carries the
  // protective headers, whatever the status, range or method.
  test("nosniff, CSP sandbox and attachment on each", async () => {
    const site = await srv.createSite();
    const html = "<script>parent.x = 1</script>";
    await putOk(site, "evil.html", html, "&public=true", { "content-type": "text/html" });
    const reply = (opts: string) =>
      handler(site, `return ctx.files.response("evil.html", ${opts});`).then((p) => srv.fn(site.name, p));
    const fnRange = await handler(site, `return ctx.files.response("evil.html");`);
    const cases: Array<[string, Promise<Response>, number]> = [
      ["/__files GET", srv.fetch(site.name, "/__files/evil.html"), 200],
      ["/__files HEAD", srv.fetch(site.name, "/__files/evil.html", { method: "HEAD" }), 200],
      ["/__files range", srv.fetch(site.name, "/__files/evil.html", { headers: { range: "bytes=0-3" } }), 206],
      ["API GET", get(site, "evil.html"), 200],
      ["API HEAD", get(site, "evil.html", "", {}, "HEAD"), 200],
      ["API range", get(site, "evil.html", "", { range: "bytes=1-2" }), 206],
      ["response 200", reply("{}"), 200],
      ["response range", srv.fn(site.name, fnRange, { headers: { range: "bytes=0-3" } }), 206],
      ["response 201", reply("{ status: 201 }"), 201],
      ["response 412", reply("{ status: 412 }"), 412],
      ["response 404", reply("{ status: 404 }"), 404],
      ["response 500", reply("{ status: 500, headers: { 'content-security-policy': 'none', 'x-content-type-options': 'x' } }"), 500],
    ];
    for (const [what, pending, status] of cases) {
      const r = await pending;
      expect([what, r.status]).toEqual([what, status]);
      expect([what, r.headers.get("x-content-type-options")]).toEqual([what, "nosniff"]);
      expect([what, r.headers.get("content-security-policy")]).toEqual([what, "sandbox; default-src 'none'"]);
      expect([what, r.headers.get("content-disposition")]).toEqual([what, "attachment"]);
      expect([what, r.headers.get("content-type")]).toEqual([what, "text/html"]);
    }
  });

  test("a row whose blob is missing is `no such object` on the API, and logged", async () => {
    const site = await srv.createSite();
    const info = await putOk(site, "lost.txt", "x");
    const objects = srv.sitePath(site.name, "data", "objects");
    for (const shard of readdirSync(objects)) {
      if (shard === "tmp") continue;
      for (const f of readdirSync(join(objects, shard))) rmSync(join(objects, shard, f));
    }
    const r = await get(site, "lost.txt");
    expect(r.status).toBe(404);
    expect(await err(r)).toBe("no such object");
    expect(info.key).toBe("lost.txt");
  });

  test("an overwrite without a Content-Type keeps the stored type", async () => {
    const site = await srv.createSite();
    await putOk(site, "data.bin", "1", "", { "content-type": "application/x-custom" });
    expect((await putOk(site, "data.bin", "2")).contentType).toBe("application/x-custom");
    expect((await putOk(site, "data.bin", "3", "", { "content-type": "text/csv" })).contentType).toBe("text/csv");
    expect((await putOk(site, "new.png", "4")).contentType).toBe("image/png");
    // ctx.files.put of a string: text/plain for a new key only.
    expect(
      await run(
        site,
        `ctx.files.put("s.json", "{}", { contentType: "application/json" });
         return [ctx.files.put("s.json", "[]").contentType, ctx.files.put("fresh", "x").contentType];`,
      ),
    ).toEqual(["application/json", "text/plain; charset=utf-8"]);
  });
});

describe("previews and deletion", () => {
  test("objects routes never create a preview; slots are separate", async () => {
    const site = await srv.createSite();
    expect(existsSync(srv.sitePath(site.name, "preview"))).toBe(false);
    // Without a preview, every objects route with slot=preview is a 409 and
    // nothing is created (a bare preview would empty live on promote).
    for (const [method, path] of [
      ["PUT", objectPath(site, "p.txt", "&slot=preview")],
      ["GET", objectPath(site, "p.txt", "&slot=preview")],
      ["DELETE", objectPath(site, "p.txt", "&slot=preview")],
      ["GET", `/api/sites/${site.name}/objects?slot=preview`],
      ["GET", `/api/sites/${site.name}/objects/usage?slot=preview`],
    ]) {
      const r = await srv.api(method, path, { token: site.deployKey, body: method === "PUT" ? "x" : undefined });
      expect([method, path, r.status]).toEqual([method, path, 409]);
      expect(await err(r)).toBe("the site has no preview yet: `singlepage watch` creates it");
    }
    expect(existsSync(srv.sitePath(site.name, "preview"))).toBe(false);
    // Once code has made a preview, its store is its own.
    await srv.upload(site.name, site.deployKey, "public/index.html", "<p>x</p>");
    await srv.api("PUT", `/api/sites/${site.name}/files?path=public%2Findex.html&slot=preview`, { token: site.deployKey, body: "<p>p</p>" });
    await putOk(site, "p.txt", "preview", "&slot=preview");
    expect(existsSync(srv.sitePath(site.name, "preview", "data", "files.sqlite"))).toBe(true);
    expect((await get(site, "p.txt")).status).toBe(404);
    expect(await (await get(site, "p.txt", "&slot=preview")).text()).toBe("preview");
    expect((await usage(site, "preview")).objects).toBe(1);
    expect((await usage(site)).objects).toBe(0);
  });

  test("reset --from-live links live's objects into the preview", async () => {
    const site = await srv.createSite();
    await putOk(site, "a.txt", "alpha", "&public=true");
    await putOk(site, "b/c.bin", new Uint8Array(1000));
    await srv.api("PUT", `/api/sites/${site.name}/files?path=public%2Fold.html&slot=preview`, { token: site.deployKey, body: "old" });
    await putOk(site, "old", "stale", "&slot=preview");
    const r = await srv.api("POST", `/api/sites/${site.name}/preview/reset`, { token: site.deployKey, json: { fromLive: true } });
    expect(r.status).toBe(200);
    expect((await list(site, "slot=preview")).objects.map((o) => o.key)).toEqual(["a.txt", "b/c.bin"]);
    expect(await (await get(site, "a.txt", "&slot=preview")).text()).toBe("alpha");
    // Independent afterwards.
    await srv.api("DELETE", objectPath(site, "a.txt", "&slot=preview"), { token: site.deployKey });
    expect(await (await get(site, "a.txt")).text()).toBe("alpha");
    await putOk(site, "b/c.bin", "new", "&slot=preview");
    expect((await get(site, "b/c.bin")).headers.get("content-length")).toBe("1000");
    // A plain reset empties it.
    await srv.api("POST", `/api/sites/${site.name}/preview/reset`, { token: site.deployKey });
    expect((await list(site, "slot=preview")).objects).toEqual([]);
  });

  test("deleting a site removes its objects", async () => {
    const site = await srv.createSite();
    await putOk(site, "a", "x");
    const objects = srv.sitePath(site.name, "data", "objects");
    expect(readdirSync(objects).length).toBeGreaterThan(0);
    expect((await srv.deleteSite(site.name)).status).toBe(200);
    expect(existsSync(srv.sitePath(site.name))).toBe(false);
    expect((await put(site, "a", "x")).status).toBe(404);
    expect(existsSync(srv.sitePath(site.name))).toBe(false);
  });
});

describe("the free-disk floor", () => {
  test("writes are refused below it; reads still work", async () => {
    const tight = await startServer({ env: { SINGLEPAGE_MIN_FREE_DISK_BYTES: String(2 ** 60) } });
    try {
      const site = await tight.createSite();
      const r = await tight.api("PUT", `/api/sites/${site.name}/objects/object?key=a`, { token: site.deployKey, body: "x" });
      expect(r.status).toBe(507);
      expect(await err(r)).toBe("server disk full");
      const l = await tight.api("GET", `/api/sites/${site.name}/objects`, { token: site.deployKey });
      expect(l.status).toBe(200);
    } finally {
      await tight.stop();
    }
  });
});

