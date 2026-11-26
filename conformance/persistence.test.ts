// The on-disk contract: a server started on an existing sites directory picks
// up its state, refuses database files it doesn't understand, and ignores what
// isn't a site. Seeded sites dirs are written by the test (bun:sqlite), never
// via the server.
import { test, expect, afterAll, describe } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "bun:sqlite";
import { randomUUID } from "node:crypto";
import { startServer, derivedAuthSecret, signUid, sha256Hex, ADMIN_TOKEN, CookieJar } from "./harness.ts";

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
      expect(existsSync(srv.sitePath(s.name, "data", "site.sqlite"))).toBe(true);
      expect(existsSync(srv.sitePath(s.name, "data", "kv.sqlite"))).toBe(true);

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
  test("the old single-file database is not read", async () => {
    // data/db.sqlite was the layout before site.sqlite / kv.sqlite; there is
    // no migration, so its key hash and rows are ignored and left alone.
    const dir = freshDir();
    const site = "legacy";
    const key = "sp_" + "k".repeat(43);
    mkdirSync(join(dir, site, "public"), { recursive: true });
    mkdirSync(join(dir, site, "data"), { recursive: true });
    const db = new Database(join(dir, site, "data", "db.sqlite"), { create: true });
    db.exec("CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);");
    db.exec("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);");
    db.query("INSERT INTO kv VALUES (?, ?, ?)").run("old", '"legacy"', 1);
    db.query("INSERT INTO meta VALUES (?, ?)").run("deploy_key_hash", sha256Hex(key));
    db.close();

    const srv = await startServer({ sitesDir: dir });
    try {
      expect((await srv.fetch(site, "/__kv/old")).status).toBe(404);
      expect((await srv.putFile(site, key, "public/x.txt", "x")).status).toBe(401);
      const check = new Database(join(dir, site, "data", "db.sqlite"), { readonly: true });
      try {
        expect(check.query("SELECT value FROM kv WHERE key = 'old'").get()).toEqual({ value: '"legacy"' });
      } finally {
        check.close();
      }
    } finally {
      await srv.stop();
    }
  });

  test("a database file with an unknown schema version is refused, not read", async () => {
    const dir = freshDir();
    for (const site of ["newer-kv", "newer-site", "fine"]) mkdirSync(join(dir, site, "data"), { recursive: true });
    const seed = (path: string, appId: number, version: number) => {
      const db = new Database(path, { create: true });
      db.exec(`PRAGMA application_id = ${appId}; PRAGMA user_version = ${version}; CREATE TABLE future (x);`);
      db.close();
    };
    const KV_APP_ID = 0x53506b76; // "SPkv"
    const SITE_APP_ID = 0x53507374; // "SPst"
    seed(join(dir, "newer-kv", "data", "kv.sqlite"), KV_APP_ID, 99);
    seed(join(dir, "newer-site", "data", "site.sqlite"), SITE_APP_ID, 99);

    const srv = await startServer({ sitesDir: dir });
    try {
      // KV requests fail loudly instead of starting an empty store.
      const r = await srv.fetch("newer-kv", "/__kv/k");
      expect(r.status).toBe(500);
      expect((await srv.fetch("newer-kv", "/__kv/k", { method: "PUT", body: "1" })).status).toBe(500);
      // The deploy key can't be checked, so uploads fail too.
      expect((await srv.putFile("newer-site", "sp_x", "public/a.txt", "a")).status).toBe(500);
      // Neither file was touched; other sites work.
      for (const [site, file] of [["newer-kv", "kv.sqlite"], ["newer-site", "site.sqlite"]]) {
        const check = new Database(join(dir, site, "data", file), { readonly: true });
        try {
          expect(check.query("PRAGMA user_version").get()).toEqual({ user_version: 99 });
        } finally {
          check.close();
        }
      }
      expect((await srv.fetch("fine", "/__kv/k", { method: "PUT", body: "1" })).status).toBe(200);
    } finally {
      await srv.stop();
    }
  });

  test("an interrupted site deletion is finished at start", async () => {
    const dir = freshDir();
    // A site directory renamed aside by DELETE /api/sites/<name>, not yet removed.
    mkdirSync(join(dir, ".deleting-gone-1-0", "public"), { recursive: true });
    writeFileSync(join(dir, ".deleting-gone-1-0", "public", "index.html"), "<title>Gone</title>");
    mkdirSync(join(dir, "kept", "public"), { recursive: true });
    const srv = await startServer({ sitesDir: dir });
    try {
      expect(existsSync(join(dir, ".deleting-gone-1-0"))).toBe(false);
      const html = await (await srv.fetch(null, "/")).text();
      expect(html).toContain("kept");
      expect(html).not.toContain("Gone");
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

  test("listing sites on the apex page creates no database", async () => {
    // The apex page only reads databases that exist; the mtime fallback still
    // dates the card.
    const dir = freshDir();
    mkdirSync(join(dir, "plain", "public"), { recursive: true });
    writeFileSync(join(dir, "plain", "public", "index.html"), "<title>Plain</title>");
    const srv = await startServer({ sitesDir: dir });
    try {
      const html = await (await srv.fetch(null, "/")).text();
      expect(html).toContain(`<span class="title">Plain</span>`);
      expect(html).toMatch(/Deployed just now/);
      expect(existsSync(join(dir, "plain", "data"))).toBe(false);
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
