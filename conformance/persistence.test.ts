// The on-disk compatibility contract: a server started on an existing sites
// directory (including one written by an older version) must pick up its state.
// Sites dirs are pre-seeded by the test with bun:sqlite, never via src/.
import { test, expect, afterAll, describe } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "bun:sqlite";
import { randomUUID } from "node:crypto";
import { startServer, derivedAuthSecret, signUid, sha256Hex, ADMIN_TOKEN, CookieJar, TARGET } from "./harness.ts";

const dirs: string[] = [];
afterAll(() => {
  for (const d of dirs) rmSync(d, { recursive: true, force: true });
});
function freshDir(): string {
  const d = realpathSync(mkdtempSync(join(tmpdir(), "sp-conformance-seed-")));
  dirs.push(d);
  return d;
}

describe("restart", () => {
  test("files, KV, deploy keys and identities survive a restart", async () => {
    const srv = await startServer();
    try {
      const s = await srv.createSite("persist");
      await srv.upload(s.name, s.deployKey, "public/a.txt", "a");
      await srv.upload(s.name, s.deployKey, "server/f.js", "export default (req, ctx) => ctx.kv.get('k');");
      await srv.fetch(s.name, "/__kv/k", { method: "PUT", body: '{"v":1}' });
      const jar = new CookieJar();
      const id = (await (await srv.fetch(s.name, "/__me", { jar })).json()).id;
      await srv.fetch(s.name, "/__me/kv/mine", { method: "PUT", body: "7", jar });

      await srv.restart();

      expect(await (await srv.fetch(s.name, "/a.txt")).text()).toBe("a");
      expect(await (await srv.fetch(s.name, "/__kv/k")).text()).toBe('{"v":1}');
      expect(await (await srv.fn(s.name, "/f")).json()).toEqual({ v: 1 });
      expect((await srv.putFile(s.name, s.deployKey, "public/b.txt", "b")).status).toBe(200);
      const me = await srv.fetch(s.name, "/__me", { jar });
      expect(me.headers.getSetCookie()).toEqual([]);
      expect(await me.json()).toEqual({ id });
      expect(await (await srv.fetch(s.name, "/__me/kv/mine", { jar })).text()).toBe("7");
    } finally {
      await srv.stop();
    }
  });
});

describe("pre-existing sites directories", () => {
  test("a hand-made site with a stored key hash and no counters", async () => {
    const dir = freshDir();
    const site = "seeded";
    const key = "sp_" + "k".repeat(43);
    mkdirSync(join(dir, site, "public"), { recursive: true });
    mkdirSync(join(dir, site, "data"), { recursive: true });
    writeFileSync(join(dir, site, "public", "index.html"), "<p>seeded</p>");
    const db = new Database(join(dir, site, "data", "db.sqlite"), { create: true });
    // A kv table from before visibility classes existed (no `class` column), and
    // a meta table with only the deploy-key hash (no kv_bytes / kv_rows counters).
    db.exec("CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);");
    db.exec("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);");
    db.query("INSERT INTO kv VALUES (?, ?, ?)").run("old", '"legacy"', 1);
    db.query("INSERT INTO kv VALUES (?, ?, ?)").run("old2", "1234567890", 2);
    db.query("INSERT INTO meta VALUES (?, ?)").run("deploy_key_hash", sha256Hex(key));
    db.close();

    const srv = await startServer({
      sitesDir: dir,
      env: { SINGLEPAGE_MAX_SITE_KV_ROWS: "3", SINGLEPAGE_MAX_SITE_KV_BYTES: "1000" },
    });
    try {
      // Static + inject work on a site the server didn't create.
      expect(await (await srv.fetch(site, "/")).text()).toBe(`<p>seeded</p><script type="module" src="/__inject.js"></script>`);
      // Legacy rows read as readwrite.
      expect(await (await srv.fetch(site, "/__kv/old")).text()).toBe('"legacy"');
      expect(await (await srv.fetch(site, "/__kv")).json()).toEqual(["old", "old2"]);
      expect((await srv.fetch(site, "/__kv/old", { method: "PUT", body: '"new"' })).status).toBe(200);
      // The stored SHA-256 key hash authorises uploads.
      expect((await srv.putFile(site, key, "public/x.txt", "x")).status).toBe(200);
      expect((await srv.putFile(site, "sp_wrong", "public/x.txt", "x")).status).toBe(401);
      // Counters were seeded from existing rows: 2 rows exist, the cap is 3.
      expect((await srv.fetch(site, "/__kv/third", { method: "PUT", body: "1" })).status).toBe(200);
      expect((await srv.fetch(site, "/__kv/fourth", { method: "PUT", body: "1" })).status).toBe(507);

      const check = new Database(join(dir, site, "data", "db.sqlite"), { readonly: true });
      try {
        const cols = (check.query("PRAGMA table_info(kv)").all() as { name: string }[]).map((c) => c.name);
        expect(cols).toEqual(["key", "value", "updated_at", "class"]);
        const classes = check.query("SELECT key, class FROM kv ORDER BY key").all();
        expect(classes).toEqual([
          { key: "old", class: "readwrite" },
          { key: "old2", class: "readwrite" },
          { key: "third", class: "readwrite" },
        ]);
        const meta = Object.fromEntries(
          (check.query("SELECT key, value FROM meta").all() as { key: string; value: string }[]).map((r) => [r.key, r.value]),
        );
        // old(3)+"new"(5) + old2(4)+10 + third(5)+1 = 28 bytes, 3 rows.
        expect(meta.kv_bytes).toBe("28");
        expect(meta.kv_rows).toBe("3");
        const tables = (check.query("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").all() as { name: string }[]).map(
          (r) => r.name,
        );
        expect(tables).toEqual(expect.arrayContaining(["kv", "logs", "meta"]));
      } finally {
        check.close();
      }
    } finally {
      await srv.stop();
    }
  });

  test("a site with no database can't be deployed to until a key is rotated in", async () => {
    const dir = freshDir();
    mkdirSync(join(dir, "nodb", "public"), { recursive: true });
    writeFileSync(join(dir, "nodb", "public", "index.html"), "x");
    const srv = await startServer({ sitesDir: dir });
    try {
      expect((await srv.putFile("nodb", "sp_anything", "public/a.txt", "a")).status).toBe(401);
      const r = await srv.api("POST", "/api/sites/nodb/deploy-key", { token: srv.token });
      const { deployKey } = await r.json();
      expect((await srv.putFile("nodb", deployKey, "public/a.txt", "a")).status).toBe(200);
    } finally {
      await srv.stop();
    }
  });

  test("identity cookies signed with the admin-token-derived key stay valid across servers", async () => {
    const dir = freshDir();
    mkdirSync(join(dir, "ids", "public"), { recursive: true });
    const srv = await startServer({ sitesDir: dir, token: ADMIN_TOKEN });
    try {
      const uuid = randomUUID();
      const cookie = `sp_uid=${signUid(derivedAuthSecret(ADMIN_TOKEN), "ids", uuid)}`;
      const r = await srv.fetch("ids", "/__me", { headers: { cookie } });
      expect(r.headers.getSetCookie()).toEqual([]);
      expect(await r.json()).toEqual({ id: uuid });
    } finally {
      await srv.stop();
    }
  });

  test("listing sites on the apex page: Bun creates each site's database", async () => {
    // QUIRK: Bun's apex page reads deployed_at through ensureDb, which creates
    // data/db.sqlite in every directory it lists. The Rust server only reads
    // databases that exist (deliberate fix); the mtime fallback still dates the card.
    const dir = freshDir();
    mkdirSync(join(dir, "plain", "public"), { recursive: true });
    writeFileSync(join(dir, "plain", "public", "index.html"), "<title>Plain</title>");
    const srv = await startServer({ sitesDir: dir });
    try {
      const html = await (await srv.fetch(null, "/")).text();
      expect(html).toContain(`<span class="title">Plain</span>`);
      expect(html).toMatch(/Deployed just now/);
      expect(existsSync(join(dir, "plain", "data", "db.sqlite"))).toBe(TARGET === "bun");
    } finally {
      await srv.stop();
    }
  });

  test("a stray file in the sites dir is ignored", async () => {
    const dir = freshDir();
    writeFileSync(join(dir, "README.txt"), "not a site");
    mkdirSync(join(dir, "real", "public"), { recursive: true });
    const srv = await startServer({ sitesDir: dir });
    try {
      const html = await (await srv.fetch(null, "/")).text();
      expect(html).toContain(`href="http://real.localhost:${srv.port}/"`);
      expect(html).not.toContain("README");
      // Creating "real" again collides with the existing directory.
      expect((await srv.createSite("real")).name).toBe("real-1");
    } finally {
      await srv.stop();
    }
  });
});
