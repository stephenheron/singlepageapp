// ctx.sql: the site's own SQLite database (data/app.sqlite), reached from
// server functions and cron. docs/sql.md describes the API and its limits.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { Database } from "bun:sqlite";
import { existsSync } from "node:fs";
import { startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let s: CreatedSite;
beforeAll(async () => {
  srv = await startServer({ env: { SINGLEPAGE_MAX_SITE_SQL_BYTES: String(256 * 1024) } });
  s = await srv.createSite("sql-site");
});
afterAll(() => srv?.stop());

const up = (path: string, src: string) => srv.upload(s.name, s.deployKey, path, src);

/** Upload `body` as an async handler (req, ctx) and call it. */
let n = 0;
async function run(body: string, site = s): Promise<Response> {
  const path = `server/t${n++}.js`;
  await srv.upload(site.name, site.deployKey, path, `export default async (req, ctx) => { ${body} };`);
  return srv.fn(site.name, `/${path.slice("server/".length, -3)}`);
}
async function ok(body: string): Promise<unknown> {
  const r = await run(body);
  const json = await r.json();
  if (r.status !== 200) throw new Error(`${r.status}: ${JSON.stringify(json)}`);
  return json;
}
async function error(body: string): Promise<{ status: number; error: string }> {
  const r = await run(body);
  return { status: r.status, error: ((await r.json()) as { error: string }).error };
}

describe("queries", () => {
  test("a site that never uses ctx.sql has no database file", async () => {
    const t = await srv.createSite();
    await srv.upload(t.name, t.deployKey, "server/kv.js", `export default (req, ctx) => { ctx.kv.set("a", 1); return 1; };`);
    expect((await srv.fn(t.name, "/kv")).status).toBe(200);
    expect(existsSync(srv.sitePath(t.name, "data", "app.sqlite"))).toBe(false);
  });

  test("exec, run, all and get", async () => {
    expect(
      await ok(`
        ctx.sql.exec("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0)");
        const a = ctx.sql.run("INSERT INTO notes (body) VALUES (?)", "first");
        const b = ctx.sql.run("INSERT INTO notes (body, done) VALUES (:body, :done)", { body: "second", done: true });
        return {
          a, b,
          all: ctx.sql.all("SELECT id, body, done FROM notes ORDER BY id"),
          get: ctx.sql.get("SELECT body FROM notes WHERE id = ?", [2]),
          none: ctx.sql.get("SELECT body FROM notes WHERE id = ?", 99),
          upd: ctx.sql.run("UPDATE notes SET done = 1"),
        };`),
    ).toEqual({
      a: { changes: 1, lastInsertRowid: 1 },
      b: { changes: 1, lastInsertRowid: 2 },
      all: [
        { id: 1, body: "first", done: 0 },
        { id: 2, body: "second", done: 1 },
      ],
      get: { body: "second" },
      none: null,
      upd: { changes: 2, lastInsertRowid: 2 },
    });
  });

  test("data persists between calls and restarts", async () => {
    await ok(`ctx.sql.exec("CREATE TABLE IF NOT EXISTS counter (n INTEGER); INSERT INTO counter VALUES (41)")`);
    await srv.restart();
    expect(await ok(`ctx.sql.run("UPDATE counter SET n = n + 1"); return ctx.sql.get("SELECT n FROM counter");`)).toEqual({ n: 42 });
  });

  test("blobs, big integers and reals", async () => {
    expect(
      await ok(`
        const r = ctx.sql.get("SELECT ? AS b, ? AS big, 9007199254740993 AS bigger, 0.5 AS half, NULL AS nil",
          new Uint8Array([1, 2, 3]), 12n);
        return { b: Array.from(r.b), isBytes: r.b instanceof Uint8Array, big: r.big, bigger: String(r.bigger), type: typeof r.bigger, half: r.half, nil: r.nil };`),
    ).toEqual({ b: [1, 2, 3], isBytes: true, big: 12, bigger: "9007199254740993", type: "bigint", half: 0.5, nil: null });
  });

  test("user_version is the site's, for its own migrations", async () => {
    expect(
      await ok(`
        const v = ctx.sql.get("PRAGMA user_version").user_version;
        if (v < 1) ctx.sql.exec("CREATE TABLE m1 (x); PRAGMA user_version = 1;");
        return ctx.sql.get("PRAGMA user_version");`),
    ).toEqual({ user_version: 1 });
  });

  test("the file is stamped and readable with sqlite3", async () => {
    await ok(`ctx.sql.exec("CREATE TABLE IF NOT EXISTS stamp (x)")`);
    const db = new Database(srv.sitePath(s.name, "data", "app.sqlite"), { readonly: true });
    try {
      expect(db.query("PRAGMA application_id").get()).toEqual({ application_id: 0x53506170 });
      expect(db.query("SELECT name FROM sqlite_schema WHERE name = 'stamp'").get()).toEqual({ name: "stamp" });
    } finally {
      db.close();
    }
  });
});

describe("transactions", () => {
  test("batch runs in one transaction: all or nothing", async () => {
    await ok(`ctx.sql.exec("CREATE TABLE acct (id TEXT PRIMARY KEY, bal INTEGER NOT NULL CHECK (bal >= 0)); INSERT INTO acct VALUES ('a', 10), ('b', 0)")`);
    const move = (amount: number) => `
      return ctx.sql.batch([
        ["UPDATE acct SET bal = bal + ? WHERE id = 'b'", ${amount}],
        ["UPDATE acct SET bal = bal - ? WHERE id = 'a'", ${amount}],
        "SELECT id, bal FROM acct ORDER BY id",
      ]);`;
    expect(await ok(move(4))).toEqual([
      { rows: [], changes: 1, lastInsertRowid: 2 },
      { rows: [], changes: 1, lastInsertRowid: 2 },
      { rows: [{ id: "a", bal: 6 }, { id: "b", bal: 4 }], changes: 0, lastInsertRowid: 2 },
    ]);
    expect(await error(move(100))).toEqual({ status: 500, error: "CHECK constraint failed: bal >= 0" });
    expect(await ok(`return ctx.sql.all("SELECT bal FROM acct ORDER BY id")`)).toEqual([{ bal: 6 }, { bal: 4 }]);
  });

  test("exec runs a script in one transaction", async () => {
    expect(await error(`ctx.sql.exec("CREATE TABLE half (x); INSERT INTO nope VALUES (1);")`)).toEqual({
      status: 500,
      error: "no such table: nope",
    });
    expect(await ok(`return ctx.sql.all("SELECT name FROM sqlite_schema WHERE name = 'half'")`)).toEqual([]);
  });

  test("site SQL can't open transactions of its own", async () => {
    const r = await error(`ctx.sql.run("BEGIN")`);
    expect(r.error).toBe("transaction statements are not allowed: use ctx.sql.batch or ctx.sql.exec, which run in one transaction");
  });
});

describe("errors and limits", () => {
  test("SQL errors are catchable Errors with SQLite's message", async () => {
    expect(
      await ok(`
        try { ctx.sql.all("SELEC 1"); } catch (e) { return [e.constructor.name, e.message]; }`),
    ).toEqual(["Error", 'near "SELEC": syntax error']);
  });

  test("one statement per call, and parameters must match", async () => {
    expect((await error(`ctx.sql.all("SELECT 1; SELECT 2")`)).error).toBe(
      "ctx.sql runs one statement at a time: use ctx.sql.exec for a script or ctx.sql.batch for several statements",
    );
    expect((await error(`ctx.sql.all("SELECT ?, ?", 1)`)).error).toBe("the statement takes 2 parameters, 1 given");
    expect((await error(`ctx.sql.all("SELECT ?", { a: 1 })`)).error).toBe("the statement has no parameter named a");
    expect((await error(`ctx.sql.all("SELECT ?", { nested: true }, 2)`)).error).toMatch(/^sql parameter 1 must be null, a boolean/);
  });

  test("other files, pragmas and extensions are out of reach", async () => {
    for (const [sql, msg] of [
      ["ATTACH 'data/kv.sqlite' AS kv", "ATTACH, DETACH and VACUUM are not allowed"],
      ["PRAGMA application_id = 1", "PRAGMA application_id = ... is not allowed"],
      ["PRAGMA foreign_keys = OFF", "PRAGMA foreign_keys = ... is not allowed"],
      ["CREATE TEMP TABLE t (x)", "temporary objects are not allowed"],
    ]) {
      expect((await error(`ctx.sql.run(${JSON.stringify(sql)})`)).error).toBe(msg);
    }
  });

  test("the size cap answers 500 with the reason, like the KV quota", async () => {
    await ok(`ctx.sql.exec("CREATE TABLE fill (x BLOB)")`);
    expect(await error(`for (let i = 0; i < 10; i++) ctx.sql.run("INSERT INTO fill VALUES (?)", new Uint8Array(64 * 1024));`)).toEqual({
      status: 500,
      error: "site sql storage limit exceeded (262144 bytes)",
    });
    // Deleting rows frees pages for reuse.
    await ok(`ctx.sql.run("DELETE FROM fill")`);
    await ok(`ctx.sql.run("INSERT INTO fill VALUES (?)", new Uint8Array(64 * 1024))`);
  });
  // A runaway statement stopping at the deadline is covered by the storage
  // unit tests: here it would take the whole 60 s call budget.
});

describe("lifecycle", () => {
  test("cron jobs use the same database", async () => {
    const t = await srv.createSite();
    const ws = await srv.events(t.name);
    await ws.subscribe(["ran"]);
    await srv.upload(
      t.name,
      t.deployKey,
      "cron/tick.js",
      `export default (event, ctx) => {
        ctx.sql.exec("CREATE TABLE IF NOT EXISTS ticks (job TEXT)");
        ctx.sql.run("INSERT INTO ticks VALUES (?)", event.job);
        ctx.kv.set("ran", true);
      };`,
    );
    await srv.upload(t.name, t.deployKey, "singlepage.json", JSON.stringify({ cron: { tick: "* * * * * *" } }));
    await ws.next((f) => f.type === "kv" && f.data.key === "ran", 4000);
    ws.close();
    expect(await (await run(`return ctx.sql.get("SELECT job FROM ticks LIMIT 1")`, t)).json()).toEqual({ job: "tick" });
  });

  test("deleting a site removes its database, and a new site of that name starts empty", async () => {
    const t = await srv.createSite();
    await run(`ctx.sql.exec("CREATE TABLE gone (x)")`, t);
    expect((await srv.deleteSite(t.name)).status).toBe(200);
    expect(existsSync(srv.sitePath(t.name))).toBe(false);
    const again = await srv.createSite(t.name);
    expect(await (await run(`return ctx.sql.all("SELECT name FROM sqlite_schema")`, again)).json()).toEqual([]);
  });
});
