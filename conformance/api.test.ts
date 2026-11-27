// Management API: site creation, auth scoping, deploy keys, uploads, deletes.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { Database } from "bun:sqlite";
import { startServer, sha256Hex, uniq, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

const JSON_CT = "application/json";

async function expectJson(r: Response, status: number, body: unknown): Promise<void> {
  expect(r.status).toBe(status);
  expect(r.headers.get("content-type")).toBe(JSON_CT);
  expect(r.headers.getSetCookie()).toEqual([]); // the API never mints identities
  expect(await r.json()).toEqual(body);
}

function readMeta(site: string, key: string): string | null {
  const db = new Database(srv.sitePath(site, "data", "site.sqlite"), { readonly: true });
  try {
    const row = db.query("SELECT value FROM meta WHERE key = ?").get(key) as { value: string } | null;
    return row?.value ?? null;
  } finally {
    db.close();
  }
}

describe("POST /api/sites", () => {
  test("requires the admin token", async () => {
    await expectJson(await srv.api("POST", "/api/sites", { json: { name: "x" } }), 401, { error: "unauthorized" });
    await expectJson(await srv.api("POST", "/api/sites", { token: "wrong", json: { name: "x" } }), 401, { error: "unauthorized" });
    await expectJson(
      await srv.api("POST", "/api/sites", { json: { name: "x" }, headers: { authorization: srv.token } }),
      401,
      { error: "unauthorized" },
    );
    await expectJson(
      await srv.api("POST", "/api/sites", { json: { name: "x" }, headers: { authorization: `Basic ${srv.token}` } }),
      401,
      { error: "unauthorized" },
    );
  });

  test("the Bearer scheme is case-insensitive", async () => {
    for (const scheme of ["bearer", "BEARER", "BeArEr"]) {
      const r = await srv.api("POST", "/api/sites", { json: { name: uniq("auth") }, headers: { authorization: `${scheme} ${srv.token}` } });
      expect(r.status).toBe(201);
    }
  });

  test("creates a site: 201 { name, url, deployKey }", async () => {
    const name = uniq("create");
    const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name } });
    expect(r.status).toBe(201);
    expect(r.headers.get("content-type")).toBe(JSON_CT);
    const body = await r.json();
    expect(Object.keys(body)).toEqual(["name", "url", "deployKey"]);
    expect(body.name).toBe(name);
    expect(body.url).toBe(`http://${name}.localhost:${srv.port}/`);
    expect(body.deployKey).toMatch(/^sp_[A-Za-z0-9_-]{43}$/); // 32 random bytes, base64url

    // On disk: starter page, both SQLite databases, and only the key's SHA-256 hash.
    expect(existsSync(srv.sitePath(name, "public", "index.html"))).toBe(true);
    expect(existsSync(srv.sitePath(name, "data", "site.sqlite"))).toBe(true);
    expect(existsSync(srv.sitePath(name, "data", "kv.sqlite"))).toBe(true);
    expect(readMeta(name, "deploy_key_hash")).toBe(sha256Hex(body.deployKey));
    expect(readFileSync(srv.sitePath(name, "public", "index.html"), "utf8")).toContain(`<title>${name}</title>`);
  });

  test("url is on BASE_DOMAIN, with x-forwarded-proto and the port the client used", async () => {
    const r = await srv.api("POST", "/api/sites", {
      token: srv.token,
      json: { name: "proxied-url" },
      headers: { host: "example.com", "x-forwarded-proto": "https" },
    });
    expect((await r.json()).url).toBe("https://proxied-url.localhost/");
    // Reached by IP address: still the site's real host name.
    const ip = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: "by-ip" }, headers: { host: `127.0.0.1:${srv.port}` } });
    expect((await ip.json()).url).toBe(`http://by-ip.localhost:${srv.port}/`);
  });

  test("slugifies names", async () => {
    const cases: Array<[unknown, string]> = [
      ["My Cool Site!", "my-cool-site"],
      ["  --Hello__World--  ", "hello-world"],
      ["  Café__Ünïcode--Site  ", "caf-n-code-site"],
      ["a.b/c", "a-b-c"],
    ];
    for (const [input, slug] of cases) {
      const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: input } });
      expect(r.status).toBe(201);
      expect((await r.json()).name).toBe(slug);
    }
  });

  test("name collisions get -1, -2, ... suffixes", async () => {
    const base = uniq("dup");
    const names: string[] = [];
    for (let i = 0; i < 3; i++) names.push((await srv.createSite(base)).name);
    expect(names).toEqual([base, `${base}-1`, `${base}-2`]);
  });

  test("rejects bad bodies with 400", async () => {
    const bad = (body: string) =>
      srv.api("POST", "/api/sites", { token: srv.token, body, headers: { "content-type": JSON_CT } });
    await expectJson(await bad("not json"), 400, { error: "invalid JSON body" });
    await expectJson(await bad(""), 400, { error: "invalid JSON body" });
    for (const b of ["{}", "null", '["x"]', '{"name":""}', '{"name":"!!!"}', '{"name":"---"}', '{"name":123}', '{"name":["a"]}']) {
      await expectJson(await bad(b), 400, { error: "a valid 'name' is required" });
    }
  });
});

describe("routing of /api", () => {
  test("unknown routes and methods are 404 { error: not found }", async () => {
    const site = await srv.createSite();
    for (const [method, path] of [
      ["GET", "/api/sites"],
      ["PUT", "/api/sites"],
      ["GET", `/api/sites/${site.name}`],
      ["GET", `/api/sites/${site.name}/files?path=public/index.html`],
      ["POST", `/api/sites/${site.name}/files?path=public/x`],
      ["GET", `/api/sites/${site.name}/deploy-key`],
      ["GET", "/api/whatever"],
    ] as const) {
      await expectJson(await srv.api(method, path, { token: srv.token }), 404, { error: "not found" });
    }
  });
});

describe("deploy keys", () => {
  let a: CreatedSite;
  let b: CreatedSite;
  beforeAll(async () => {
    a = await srv.createSite("keys-a");
    b = await srv.createSite("keys-b");
  });

  test("a site's own deploy key can upload", async () => {
    await expectJson(await srv.putFile(a.name, a.deployKey, "public/x.txt", "x"), 200, { ok: true, path: "public/x.txt" });
  });

  test("the admin token cannot write files", async () => {
    await expectJson(await srv.putFile(a.name, srv.token, "public/x.txt", "x"), 401, { error: "unauthorized" });
    await expectJson(await srv.deleteFile(a.name, srv.token, "public/x.txt"), 401, { error: "unauthorized" });
  });

  test("site B's key cannot write site A", async () => {
    await expectJson(await srv.putFile(a.name, b.deployKey, "public/x.txt", "evil"), 401, { error: "unauthorized" });
    await expectJson(await srv.deleteFile(a.name, b.deployKey, "public/x.txt"), 401, { error: "unauthorized" });
    expect(await (await srv.fetch(a.name, "/x.txt")).text()).toBe("x");
  });

  test("missing or malformed auth is 401", async () => {
    const path = `/api/sites/${a.name}/files?path=public/x.txt`;
    await expectJson(await srv.api("PUT", path, { body: "x" }), 401, { error: "unauthorized" });
    await expectJson(await srv.api("PUT", path, { body: "x", headers: { authorization: a.deployKey } }), 401, { error: "unauthorized" });
  });

  test("an unknown site is 404 before the key is checked", async () => {
    // Site names are public (they are subdomains), so answering "unknown site"
    // before checking the key reveals nothing, and never recreates a deleted site.
    await expectJson(await srv.putFile("no-such-site", "", "public/x.txt", "x"), 404, { error: "unknown site" });
    await expectJson(await srv.deleteFile("no-such-site", "", "public/x.txt"), 404, { error: "unknown site" });
    expect(existsSync(srv.sitePath("no-such-site"))).toBe(false);
  });

  test("rotation issues a new key and invalidates the old one", async () => {
    const s = await srv.createSite("rotate-me");
    const r = await srv.api("POST", `/api/sites/${s.name}/deploy-key`, { token: srv.token });
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe(JSON_CT);
    const body = await r.json();
    expect(Object.keys(body)).toEqual(["name", "deployKey"]);
    expect(body.name).toBe(s.name);
    expect(body.deployKey).toMatch(/^sp_[A-Za-z0-9_-]{43}$/);
    expect(body.deployKey).not.toBe(s.deployKey);
    expect(readMeta(s.name, "deploy_key_hash")).toBe(sha256Hex(body.deployKey));

    expect((await srv.putFile(s.name, s.deployKey, "public/a.txt", "a")).status).toBe(401);
    expect((await srv.putFile(s.name, body.deployKey, "public/a.txt", "a")).status).toBe(200);
  });

  test("rotation requires the admin token (not a deploy key)", async () => {
    await expectJson(await srv.api("POST", `/api/sites/${a.name}/deploy-key`, { token: a.deployKey }), 401, { error: "unauthorized" });
    await expectJson(await srv.api("POST", `/api/sites/${a.name}/deploy-key`), 401, { error: "unauthorized" });
  });

  test("rotating an unknown site is 404", async () => {
    await expectJson(await srv.api("POST", "/api/sites/no-such-site/deploy-key", { token: srv.token }), 404, { error: "unknown site" });
  });
});

describe("uploads", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("uploads");
  });

  test("allow-listed roots and files are writable, byte for byte", async () => {
    const bytes = new Uint8Array([0, 1, 2, 250, 255]);
    for (const path of ["public/a/b/c.bin", "server/fn.js", "cron/job.js", "singlepage.json", ".env"]) {
      await expectJson(await srv.putFile(s.name, s.deployKey, path, bytes), 200, { ok: true, path });
      expect(new Uint8Array(readFileSync(srv.sitePath(s.name, path)))).toEqual(bytes);
    }
    // Bytes that aren't a JSON object make the site private (access fails
    // closed); the tests below fetch from it.
    await srv.upload(s.name, s.deployKey, "singlepage.json", "{}");
  });

  test("an empty body writes an empty file", async () => {
    await expectJson(await srv.putFile(s.name, s.deployKey, "public/empty.txt", ""), 200, { ok: true, path: "public/empty.txt" });
    const r = await srv.fetch(s.name, "/empty.txt");
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("");
  });

  test("re-uploading overwrites", async () => {
    await srv.upload(s.name, s.deployKey, "public/v.txt", "one");
    await srv.upload(s.name, s.deployKey, "public/v.txt", "two");
    expect(await (await srv.fetch(s.name, "/v.txt")).text()).toBe("two");
  });

  test("a leading slash is 400 path not allowed", async () => {
    // The path is validated as given, not stripped and resolved. The CLI never
    // sends one.
    const r = await srv.putFile(s.name, s.deployKey, "/public/lead.txt", "lead");
    await expectJson(r, 400, { error: "path not allowed" });
    expect((await srv.fetch(s.name, "/lead.txt")).status).toBe(404);
  });

  test("a missing path is 400", async () => {
    await expectJson(await srv.api("PUT", `/api/sites/${s.name}/files`, { token: s.deployKey, body: "x" }), 400, {
      error: "'path' query param is required",
    });
    await expectJson(await srv.api("PUT", `/api/sites/${s.name}/files?path=`, { token: s.deployKey, body: "x" }), 400, {
      error: "'path' query param is required",
    });
  });

  test("paths outside the allow-list are 400 path not allowed", async () => {
    for (const path of [
      "data/site.sqlite",
      "data/kv.sqlite",
      "index.html",
      "publicx/a.txt",
      "public",
      "server",
      ".env.local",
      "singlepage.json/x",
      "Public/a.txt",
      "../other/public/x",
      "public/../../other/public/x",
      "server/../../../etc/x",
    ]) {
      await expectJson(await srv.putFile(s.name, s.deployKey, path, "x"), 400, { error: "path not allowed" });
    }
  });

  test("dot segments are 400, even ones that stay inside the site", async () => {
    // Every "." / ".." segment is rejected, so public/../server/x.js can't move
    // a file between directories.
    const r = await srv.putFile(s.name, s.deployKey, "public/../server/moved.js", "export default () => 'moved';");
    await expectJson(r, 400, { error: "path not allowed" });
    expect(existsSync(srv.sitePath(s.name, "server", "moved.js"))).toBe(false);
  });

  test("data/ is not writable through a dot segment", async () => {
    // The path is validated before it is used, so "public/../data/x" can't
    // reach data/ (and the databases).
    const r = await srv.putFile(s.name, s.deployKey, "public/../data/evil.txt", "x");
    await expectJson(r, 400, { error: "path not allowed" });
    expect(existsSync(srv.sitePath(s.name, "data", "evil.txt"))).toBe(false);
  });

  test("writing to a directory path is 400", async () => {
    // A trailing slash fails validation; an existing directory is "path is a directory".
    await srv.upload(s.name, s.deployKey, "public/adir/f.txt", "f");
    const slash = await srv.putFile(s.name, s.deployKey, "public/", "x");
    const dir = await srv.putFile(s.name, s.deployKey, "public/adir", "x");
    await expectJson(slash, 400, { error: "path not allowed" });
    await expectJson(dir, 400, { error: "path is a directory" });
    expect(readFileSync(srv.sitePath(s.name, "public", "adir", "f.txt"), "utf8")).toBe("f");
  });

  test("uploads record deployed_at in meta", async () => {
    const before = Date.now();
    await srv.upload(s.name, s.deployKey, "public/t.txt", "t");
    const at = Number(readMeta(s.name, "deployed_at"));
    expect(at).toBeGreaterThanOrEqual(before - 5);
    expect(at).toBeLessThanOrEqual(Date.now() + 5);
  });
});

describe("file deletes", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("deletes");
  });

  test("deletes a file: { ok, path, deleted }", async () => {
    await srv.upload(s.name, s.deployKey, "public/gone.txt", "x");
    await expectJson(await srv.deleteFile(s.name, s.deployKey, "public/gone.txt"), 200, {
      ok: true,
      path: "public/gone.txt",
      deleted: true,
    });
    expect((await srv.fetch(s.name, "/gone.txt")).status).toBe(404);
    expect(existsSync(srv.sitePath(s.name, "public", "gone.txt"))).toBe(false);
  });

  test("deleting a missing file still succeeds", async () => {
    await expectJson(await srv.deleteFile(s.name, s.deployKey, "public/never.txt"), 200, {
      ok: true,
      path: "public/never.txt",
      deleted: true,
    });
  });

  test("applies the same allow-list", async () => {
    await expectJson(await srv.deleteFile(s.name, s.deployKey, "data/site.sqlite"), 400, { error: "path not allowed" });
    await expectJson(await srv.deleteFile(s.name, s.deployKey, "data/kv.sqlite"), 400, { error: "path not allowed" });
    await expectJson(await srv.deleteFile(s.name, s.deployKey, "server"), 400, { error: "path not allowed" });
    expect(existsSync(srv.sitePath(s.name, "data", "site.sqlite"))).toBe(true);
    expect(existsSync(srv.sitePath(s.name, "data", "kv.sqlite"))).toBe(true);
  });

  test("deleting a directory path is 400", async () => {
    await srv.upload(s.name, s.deployKey, "public/keep/f.txt", "f");
    const slash = await srv.deleteFile(s.name, s.deployKey, "public/");
    const dir = await srv.deleteFile(s.name, s.deployKey, "public/keep");
    await expectJson(slash, 400, { error: "path not allowed" });
    await expectJson(dir, 400, { error: "path is a directory" });
    expect(existsSync(srv.sitePath(s.name, "public", "keep", "f.txt"))).toBe(true);
  });

  test("deleting server code makes the function 404", async () => {
    await srv.upload(s.name, s.deployKey, "server/f.js", "export default () => 'here';");
    expect(await (await srv.fn(s.name, "/f")).json()).toBe("here");
    await srv.deleteFile(s.name, s.deployKey, "server/f.js");
    expect((await srv.fn(s.name, "/f")).status).toBe(404);
  });
});

describe("site names in API paths", () => {
  test("deploy-key and files routes refuse ..%2F<dir>, outside the sites dir", async () => {
    // The name is slug-checked on every /api/sites/<name>/... route; a name
    // that isn't a slug is no site (404), so nothing is created next to the
    // sites dir.
    const outside = mkdtempSync(join(dirname(srv.sitesDir), "sp-outside-"));
    try {
      const name = `..%2F${basename(outside)}`;
      const r = await srv.api("POST", `/api/sites/${name}/deploy-key`, { token: srv.token });
      await expectJson(r, 404, { error: "unknown site" });
      expect(existsSync(join(outside, "data"))).toBe(false);
      await expectJson(await srv.putFile(name, "sp_whatever", "public/escaped.txt", "x"), 404, { error: "unknown site" });
      await expectJson(await srv.deleteFile(name, "sp_whatever", "public/escaped.txt"), 404, { error: "unknown site" });
      expect(readdirSync(outside)).toEqual([]);
    } finally {
      rmSync(outside, { recursive: true, force: true });
    }
  });

  test("a non-slug name is no site on every route", async () => {
    const s = await srv.createSite("names");
    // An encoded slash that resolves back to a real site: neither route knows
    // such a site.
    const alias = `x%2F..%2F${s.name}`;
    const rot = await srv.api("POST", `/api/sites/${alias}/deploy-key`, { token: srv.token });
    expect(rot.status).toBe(404);
    const up = await srv.putFile(alias, s.deployKey, "public/alias.txt", "x");
    expect(up.status).toBe(404);
    await expectJson(await srv.deleteSite(alias), 400, { error: "invalid site name" });
    await expectJson(await srv.api("GET", `/api/sites/${alias}/domains`, { token: srv.token }), 400, { error: "invalid site name" });
  });

  test("malformed percent-encoding in a path segment is 400", async () => {
    const s = await srv.createSite("pct");
    const auth = { Authorization: `Bearer ${srv.token}` };
    for (const [method, target, headers] of [
      ["DELETE", "/api/sites/%E0%A4%A", auth],
      ["POST", "/api/sites/%E0%A4%A/deploy-key", auth],
      ["PUT", "/api/sites/%E0%A4%A/files?path=public/x", { Authorization: `Bearer ${s.deployKey}` }],
      ["GET", "/api/sites/%E0%A4%A/domains", auth],
      ["DELETE", `/api/sites/${s.name}/domains/%E0%A4%A`, auth],
    ] as const) {
      const r = await srv.raw(null, method, target, { headers, body: method === "PUT" ? "x" : undefined });
      expect(r.status).toBe(400);
      expect(r.text).toBe('{"error":"malformed percent-encoding in path"}');
    }
  });
});

describe("DELETE /api/sites/<name>", () => {
  test("requires the admin token", async () => {
    const s = await srv.createSite();
    await expectJson(await srv.api("DELETE", `/api/sites/${s.name}`), 401, { error: "unauthorized" });
    await expectJson(await srv.api("DELETE", `/api/sites/${s.name}`, { token: s.deployKey }), 401, { error: "unauthorized" });
    expect(existsSync(srv.sitePath(s.name))).toBe(true);
  });

  test("validates the name and existence", async () => {
    await expectJson(await srv.deleteSite("Bad_Name"), 400, { error: "invalid site name" });
    await expectJson(await srv.deleteSite("no-such-site"), 404, { error: "unknown site" });
  });

  test("tears everything down", async () => {
    const s = await srv.createSite("doomed");
    await srv.upload(s.name, s.deployKey, "public/page.txt", "x");
    await srv.upload(s.name, s.deployKey, "server/f.js", "export default () => 1;");
    expect((await srv.fetch(s.name, "/__kv/k", { method: "PUT", body: "1" })).status).toBe(200);
    expect((await srv.fn(s.name, "/f")).status).toBe(200); // warm a sandbox context
    const ws = await srv.events(s.name);

    await expectJson(await srv.deleteSite(s.name), 200, { ok: true, name: s.name, deleted: true });

    expect(await ws.waitClosed()).toEqual({ code: 4000, reason: "site deleted" });
    expect(existsSync(srv.sitePath(s.name))).toBe(false);
    // Both databases went with the directory, and nothing was left beside it.
    expect(readdirSync(srv.sitesDir).filter((n) => n.includes(s.name))).toEqual([]);
    expect((await srv.fetch(s.name, "/page.txt")).status).toBe(404);
    expect(await (await srv.fetch(s.name, "/__kv/k")).json()).toEqual({ error: "unknown site" });
    expect(await (await srv.fn(s.name, "/f")).json()).toEqual({ error: "unknown site" });
    await expectJson(await srv.putFile(s.name, s.deployKey, "public/x", "x"), 404, { error: "unknown site" });
    expect(existsSync(srv.sitePath(s.name))).toBe(false); // the failed upload didn't recreate it
    expect((await srv.fetch(null, `/internal/allow_domain?domain=${s.name}.localhost`)).status).toBe(404);
    expect(await (await srv.fetch(null, "/")).text()).not.toContain(`${s.name}.localhost`);
    await expectJson(await srv.deleteSite(s.name), 404, { error: "unknown site" });
  });

  test("a recreated site of the same name starts fresh", async () => {
    const s = await srv.createSite("phoenix");
    await srv.fetch(s.name, "/__kv/k", { method: "PUT", body: '"old"' });
    await srv.upload(s.name, s.deployKey, "server/v.js", "export default () => 'old';");
    expect(await (await srv.fn(s.name, "/v")).json()).toBe("old");
    await srv.deleteSite(s.name);

    const again = await srv.createSite("phoenix");
    expect(again.name).toBe(s.name);
    expect(again.deployKey).not.toBe(s.deployKey);
    expect((await srv.fetch(again.name, "/__kv/k")).status).toBe(404);
    expect(await (await srv.fetch(again.name, "/__kv")).json()).toEqual([]);
    expect((await srv.fn(again.name, "/v")).status).toBe(404); // no stale cached context
    expect((await srv.putFile(again.name, s.deployKey, "public/x", "x")).status).toBe(401);
  });
});

describe("singlepage-api version header", () => {
  test("every API response carries the server's version", async () => {
    for (const r of [
      await srv.api("POST", "/api/sites", { json: { name: "x" } }),
      await srv.api("GET", "/api/nowhere"),
      await srv.api("POST", "/api/sites", { token: srv.token, json: { name: uniq("ver") }, headers: { "singlepage-api": "1" } }),
    ]) {
      expect(r.headers.get("singlepage-api")).toMatch(/^[1-9][0-9]*$/);
    }
  });

  test("a request without the header counts as version 1 and is served", async () => {
    const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: uniq("ver") } });
    expect(r.status).toBe(201);
  });

  test("a version below the server's minimum is refused, before auth", async () => {
    const r = await srv.api("POST", "/api/sites", { json: { name: "x" }, headers: { "singlepage-api": "0" } });
    await expectJson(r, 400, { error: "this CLI is too old for this server" });
  });

  test("a newer version is served", async () => {
    const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: uniq("ver") }, headers: { "singlepage-api": "999" } });
    expect(r.status).toBe(201);
  });

  test("a malformed version is a 400", async () => {
    for (const v of ["", "one", "-1", "1.5"]) {
      const r = await srv.api("POST", "/api/sites", { json: { name: "x" }, headers: { "singlepage-api": v } });
      await expectJson(r, 400, { error: "invalid singlepage-api header: expected a version number" });
    }
  });
});
