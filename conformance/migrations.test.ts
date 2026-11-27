// Migrations: migrations/<n>_<name>.sql in a site's code, run on its
// app.sqlite by POST …/migrations (what `watch` calls) and by promote.
// docs/sql.md ("Migrations") has the rules.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, CookieJar, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

const previewOf = (name: string) => `preview--${name}`;
type Slot = "live" | "preview";
type Status = { name: string; state: string; appliedAt?: number };

function put(site: CreatedSite, relpath: string, body: string, slot: Slot = "preview"): Promise<Response> {
  return srv.api("PUT", `/api/sites/${site.name}/files?path=${encodeURIComponent(relpath)}&slot=${slot}`, {
    token: site.deployKey,
    body,
  });
}
async function upload(site: CreatedSite, relpath: string, body: string, slot: Slot = "preview"): Promise<void> {
  const r = await put(site, relpath, body, slot);
  if (r.status !== 200) throw new Error(`upload ${relpath}: ${r.status} ${await r.text()}`);
}
function del(site: CreatedSite, relpath: string, slot: Slot = "preview"): Promise<Response> {
  return srv.api("DELETE", `/api/sites/${site.name}/files?path=${encodeURIComponent(relpath)}&slot=${slot}`, {
    token: site.deployKey,
  });
}
const migrate = (site: CreatedSite, slot: Slot = "preview") =>
  srv.api("POST", `/api/sites/${site.name}/migrations?slot=${slot}`, { token: site.deployKey });
async function status(site: CreatedSite, slot: Slot = "preview"): Promise<Array<[string, string]>> {
  const r = await srv.api("GET", `/api/sites/${site.name}/migrations?slot=${slot}`, { token: site.deployKey });
  expect(r.status).toBe(200);
  const { migrations } = (await r.json()) as { migrations: Status[] };
  return migrations.map((m) => [m.name, m.state]);
}
const promote = (site: CreatedSite, json: unknown = {}) =>
  srv.api("POST", `/api/sites/${site.name}/promote`, { token: site.deployKey, json });

async function signIn(site: CreatedSite): Promise<CookieJar> {
  const r = await srv.api("POST", `/api/sites/${site.name}/preview/link`, { token: site.deployKey });
  const url = new URL(((await r.json()) as { url: string }).url);
  const jar = new CookieJar();
  expect((await srv.fetch(previewOf(site.name), `${url.pathname}${url.search}`, { jar })).status).toBe(303);
  return jar;
}

/** A server function listing the site's tables. */
const TABLES = `export default (req, ctx) => ctx.sql.all("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE '\\\\_%' ESCAPE '\\\\' ORDER BY name").map((r) => r.name);`;
async function tables(site: CreatedSite, slot: Slot, jar?: CookieJar): Promise<string[]> {
  const host = slot === "preview" ? previewOf(site.name) : site.name;
  const r = await srv.fn(host, "/tables", { jar });
  expect(r.status).toBe(200);
  return (await r.json()) as string[];
}

describe("running migrations", () => {
  test("uploads only store them; migrate runs the pending ones in number order", async () => {
    const site = await srv.createSite();
    await upload(site, "server/tables.js", TABLES);
    // Uploaded out of order, as watch's parallel uploads may be.
    await upload(site, "migrations/10_c.sql", "CREATE TABLE c (x);");
    await upload(site, "migrations/0002_b.sql", "CREATE TABLE b (x);");
    await upload(site, "migrations/1_a.sql", "CREATE TABLE a (x);");
    const jar = await signIn(site);
    expect(await tables(site, "preview", jar)).toEqual([]);
    expect(await status(site)).toEqual([
      ["1_a.sql", "pending"],
      ["0002_b.sql", "pending"],
      ["10_c.sql", "pending"],
    ]);
    const r = await migrate(site);
    expect(r.status).toBe(200);
    const body = (await r.json()) as { applied: string[]; migrations: Status[] };
    expect(body.applied).toEqual(["1_a.sql", "0002_b.sql", "10_c.sql"]);
    expect(body.migrations.every((m) => m.state === "applied" && typeof m.appliedAt === "number")).toBe(true);
    expect(await tables(site, "preview", jar)).toEqual(["a", "b", "c"]);
    // Running again does nothing.
    expect(((await (await migrate(site)).json()) as { applied: string[] }).applied).toEqual([]);
  });

  test("a failing migration is rolled back, stops the run, and can be fixed", async () => {
    const site = await srv.createSite();
    await upload(site, "migrations/1_ok.sql", "CREATE TABLE ok (x);");
    await upload(site, "migrations/2_bad.sql", "CREATE TABLE half (x);\nINSERT INTO nope VALUES (1);");
    await upload(site, "migrations/3_later.sql", "CREATE TABLE later (x);");
    const r = await migrate(site);
    expect(r.status).toBe(400);
    expect(await r.json()).toEqual({ error: "migrations/2_bad.sql failed: no such table: nope", applied: ["1_ok.sql"] });
    expect(await status(site)).toEqual([
      ["1_ok.sql", "applied"],
      ["2_bad.sql", "pending"],
      ["3_later.sql", "pending"],
    ]);
    // A pending file may still change.
    await upload(site, "migrations/2_bad.sql", "CREATE TABLE half (x);");
    expect(((await (await migrate(site)).json()) as { applied: string[] }).applied).toEqual(["2_bad.sql", "3_later.sql"]);
  });

  test("a migration that ran can't change, and new ones must come after it", async () => {
    const site = await srv.createSite();
    await upload(site, "migrations/0002_b.sql", "CREATE TABLE b (x);");
    expect((await migrate(site)).status).toBe(200);
    // The same bytes again (watch re-uploading on start) are fine.
    await upload(site, "migrations/0002_b.sql", "CREATE TABLE b (x);");
    let r = await put(site, "migrations/0002_b.sql", "CREATE TABLE b (x, y);");
    expect(r.status).toBe(409);
    expect(((await r.json()) as { error: string }).error).toStartWith("migrations/0002_b.sql has already run and can't change");
    await upload(site, "migrations/0001_a.sql", "CREATE TABLE a (x);");
    r = await migrate(site);
    expect(r.status).toBe(409);
    expect(((await r.json()) as { error: string }).error).toBe(
      "migrations/0001_a.sql comes before migrations/0002_b.sql, which has already run: give it a number after 0002_b.sql",
    );
    expect((await del(site, "migrations/0001_a.sql")).status).toBe(200);
    // Deleting one that ran leaves it in the record.
    expect((await del(site, "migrations/0002_b.sql")).status).toBe(200);
    expect(await status(site)).toEqual([["0002_b.sql", "missing"]]);
  });

  test("names must be <number>_<name>.sql, one level deep", async () => {
    const site = await srv.createSite();
    for (const path of ["migrations/init.sql", "migrations/0001_init.txt", "migrations/a/0001_init.sql"]) {
      const r = await put(site, path, "SELECT 1;");
      expect(r.status).toBe(400);
      expect(((await r.json()) as { error: string }).error).toStartWith("migration files are migrations/<number>_<name>.sql");
    }
  });

  test("migrations run under the ctx.sql guards, and their record is read-only to site SQL", async () => {
    const site = await srv.createSite();
    await upload(site, "migrations/1_attach.sql", "ATTACH 'x.sqlite' AS x;");
    const r = await migrate(site);
    expect(await r.json()).toEqual({ error: "migrations/1_attach.sql failed: ATTACH, DETACH and VACUUM are not allowed", applied: [] });
    await upload(site, "migrations/1_attach.sql", "CREATE TABLE t (x);");
    expect((await migrate(site)).status).toBe(200);
    await upload(site, "server/tamper.js", `export default (req, ctx) => { ctx.sql.run("DELETE FROM _singlepage_migrations"); };`);
    await upload(site, "server/read.js", `export default (req, ctx) => ctx.sql.all("SELECT name FROM _singlepage_migrations");`);
    const jar = await signIn(site);
    const t = await srv.fn(previewOf(site.name), "/tamper", { jar });
    expect(t.status).toBe(500);
    expect(await t.json()).toEqual({ error: "_singlepage_migrations is kept by the platform: site SQL can read it but not change it" });
    expect(await (await srv.fn(previewOf(site.name), "/read", { jar })).json()).toEqual([{ name: "1_attach.sql" }]);
  });

  test("live has its own record (watch --live)", async () => {
    const site = await srv.createSite();
    await upload(site, "server/tables.js", TABLES, "live");
    await upload(site, "migrations/1_a.sql", "CREATE TABLE a (x);", "live");
    expect((await migrate(site, "live")).status).toBe(200);
    expect(await tables(site, "live")).toEqual(["a"]);
    // A site with no preview has nothing to run there.
    expect((await migrate(site, "preview")).status).toBe(409);
  });
});

describe("promote", () => {
  test("runs the preview's migrations on live before the code goes live", async () => {
    const site = await srv.createSite();
    await upload(site, "server/tables.js", TABLES);
    await upload(site, "migrations/1_notes.sql", "CREATE TABLE notes (body TEXT);");
    expect((await migrate(site)).status).toBe(200);
    const dry = await promote(site, { dryRun: true });
    expect(dry.status).toBe(200);
    expect(((await dry.json()) as { migrations: string[] }).migrations).toEqual(["1_notes.sql"]);
    expect(await status(site, "live")).toEqual([]);
    const r = await promote(site);
    expect(r.status).toBe(200);
    expect(((await r.json()) as { migrations: string[] }).migrations).toEqual(["1_notes.sql"]);
    expect(await tables(site, "live")).toEqual(["notes"]);
    expect(await status(site, "live")).toEqual([["1_notes.sql", "applied"]]);
    // The next promote has nothing to run.
    await upload(site, "public/index.html", "v2");
    expect(((await (await promote(site)).json()) as { migrations: string[] }).migrations).toEqual([]);
  });

  test("is refused while the preview has migrations that haven't run on it", async () => {
    const site = await srv.createSite();
    await upload(site, "public/index.html", "new");
    await upload(site, "migrations/1_a.sql", "CREATE TABLE a (x);");
    const r = await promote(site);
    expect(r.status).toBe(409);
    expect(((await r.json()) as { error: string }).error).toStartWith(
      "the preview's migrations haven't all run on it: migrations/1_a.sql (pending)",
    );
    expect(await (await srv.fetch(site.name, "/")).text()).not.toBe("new");
  });

  test("a migration failing on live aborts the promote and leaves live's code", async () => {
    const site = await srv.createSite();
    // Live has data the preview doesn't: the migration works on the preview only.
    await upload(site, "migrations/1_t.sql", "CREATE TABLE t (x UNIQUE);", "live");
    expect((await migrate(site, "live")).status).toBe(200);
    await upload(site, "server/seed.js", `export default (req, ctx) => { ctx.sql.run("INSERT INTO t VALUES (1), (2)"); };`, "live");
    expect((await srv.fn(site.name, "/seed")).status).toBe(200);
    await upload(site, "migrations/1_t.sql", "CREATE TABLE t (x UNIQUE);");
    await upload(site, "migrations/2_same.sql", "UPDATE t SET x = 1;");
    await upload(site, "public/index.html", "new");
    expect((await migrate(site)).status).toBe(200);
    const r = await promote(site);
    expect(r.status).toBe(400);
    expect(((await r.json()) as { error: string }).error).toBe("live: migrations/2_same.sql failed: UNIQUE constraint failed: t.x");
    expect(await (await srv.fetch(site.name, "/")).text()).not.toBe("new");
    // Nothing ran: live's record and its files are as they were.
    expect(await status(site, "live")).toEqual([["1_t.sql", "applied"]]);
  });

  test("rollback restores code but not schema; reset --from-live copies the record", async () => {
    const site = await srv.createSite();
    await upload(site, "server/tables.js", TABLES);
    await upload(site, "migrations/1_a.sql", "CREATE TABLE a (x);");
    expect((await migrate(site)).status).toBe(200);
    expect((await promote(site)).status).toBe(200);
    await upload(site, "migrations/2_b.sql", "CREATE TABLE b (x);");
    expect((await migrate(site)).status).toBe(200);
    expect((await promote(site)).status).toBe(200);
    expect(await tables(site, "live")).toEqual(["a", "b"]);
    const rb = await srv.api("POST", `/api/sites/${site.name}/rollback`, { token: site.deployKey });
    expect(rb.status).toBe(200);
    expect(await tables(site, "live")).toEqual(["a", "b"]);
    expect(await status(site, "live")).toEqual([
      ["1_a.sql", "applied"],
      ["2_b.sql", "missing"],
    ]);
    const reset = await srv.api("POST", `/api/sites/${site.name}/preview/reset`, {
      token: site.deployKey,
      json: { fromLive: true },
    });
    expect(reset.status).toBe(200);
    expect(await status(site)).toEqual([
      ["1_a.sql", "applied"],
      ["2_b.sql", "missing"],
    ]);
  });
});
