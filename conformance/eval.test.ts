// Eval: POST /api/sites/<name>/eval runs a snippet with the site's ctx
// (deploy key) and returns its value and console lines.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { CookieJar, startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

type Out = { result?: unknown; error?: string; timeout?: boolean; logs: { level: string; message: string }[]; ms: number };

function evalRaw(site: CreatedSite, json: unknown, query = "", token = site.deployKey): Promise<Response> {
  return srv.api("POST", `/api/sites/${site.name}/eval${query}`, { token, json });
}

async function run(site: CreatedSite, code: string, query = "", extra: Record<string, unknown> = {}): Promise<Out> {
  const r = await evalRaw(site, { code, ...extra }, query);
  const text = await r.text();
  if (r.status !== 200) throw new Error(`eval: ${r.status} ${text}`);
  return JSON.parse(text) as Out;
}

describe("eval", () => {
  test("a snippet runs with the site's ctx and returns its value and console lines", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, ".env", "A=from-env\n");
    await srv.upload(site.name, site.deployKey, "migrations/0001_notes.sql", "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);");
    expect((await srv.api("POST", `/api/sites/${site.name}/migrations`, { token: site.deployKey })).status).toBe(200);

    const out = await run(
      site,
      `console.log("hi", 1);
       ctx.console.warn("careful");
       ctx.kv.set("count", 3);
       ctx.sql.run("INSERT INTO notes (body) VALUES (?)", "first");
       return { env: ctx.env.A, user: ctx.user, kv: ctx.kv.get("count"), notes: ctx.sql.all("SELECT * FROM notes") };`,
    );
    // A row with a `body` column comes back as data, not as a response.
    expect(out.result).toEqual({ env: "from-env", user: null, kv: 3, notes: [{ id: 1, body: "first" }] });
    expect(out.logs).toEqual([
      { level: "log", message: "hi 1" },
      { level: "warn", message: "careful" },
    ]);
    expect(out.ms).toBeGreaterThanOrEqual(0);

    // Writes are real: a server function sees them.
    await srv.upload(site.name, site.deployKey, "server/count.js", `export default (req, ctx) => ctx.kv.get("count");`);
    expect(await (await srv.fn(site.name, "/count")).json()).toBe(3);

    // Values come back as JSON: undefined is null, a body-shaped object stays as is.
    expect((await run(site, `const x = 1;`)).result).toBeNull();
    expect((await run(site, `return { body: "x", status: 7 };`)).result).toEqual({ body: "x", status: 7 });
    expect((await run(site, `return await new Promise((r) => setTimeout(() => r("later"), 10));`)).result).toBe("later");
  });

  test("errors and timeouts are 200s with the lines logged before them", async () => {
    const site = await srv.createSite();
    const thrown = await run(site, `console.log("before"); throw new Error("nope");`);
    expect(thrown).toMatchObject({ error: "nope", timeout: false, logs: [{ level: "log", message: "before" }] });
    expect(thrown.result).toBeUndefined();
    const slow = await run(site, `for (;;) {}`, "", { timeoutMs: 200 });
    expect(slow.timeout).toBe(true);
    expect(slow.error).toBeString();
    const syntax = await run(site, `return (`);
    expect(syntax.error).toBeString();
    // The site keeps working.
    expect((await run(site, `return 1 + 1;`)).result).toBe(2);
  });

  test("console lines stay out of the site's logs, which get one audit line per run", async () => {
    const site = await srv.createSite();
    await run(site, `console.log("only in the response"); return 1;`);
    await run(site, `throw new Error("bad");`);
    const lines = await srv.logs(site);
    expect(lines.map(({ source, level }) => [source, level])).toEqual([
      ["eval", "log"],
      ["eval", "error"],
    ]);
    expect(lines[0].message).toMatch(/^eval \(\d+ bytes, \d+ ms\) ok: console\.log\("only in the response"\); return 1;$/);
    expect(lines[1].message).toMatch(/^eval \(\d+ bytes, \d+ ms\) failed: bad: throw new Error\("bad"\);$/);
  });

  test("the preview has its own ctx", async () => {
    const site = await srv.createSite();
    expect((await evalRaw(site, { code: "return 1;" }, "?slot=preview")).status).toBe(409);
    await srv.upload(site.name, site.deployKey, ".env", "A=1\n");
    await run(site, `ctx.kv.set("where", "live");`);
    const put = await srv.api("PUT", `/api/sites/${site.name}/files?path=server/where.js&slot=preview`, {
      token: site.deployKey,
      body: `export default (req, ctx) => ctx.kv.get("where");`,
    });
    expect(put.status).toBe(200);
    await run(site, `ctx.kv.set("where", "preview");`, "?slot=preview");
    expect((await run(site, `return ctx.kv.get("where");`, "?slot=preview")).result).toBe("preview");
    expect((await run(site, `return ctx.kv.get("where");`, "?slot=live")).result).toBe("live");

    const link = await srv.api("POST", `/api/sites/${site.name}/preview/link`, { token: site.deployKey });
    const url = new URL(((await link.json()) as { url: string }).url);
    const jar = new CookieJar();
    expect((await srv.fetch(`preview--${site.name}`, `${url.pathname}${url.search}`, { jar })).status).toBe(303);
    expect(await (await srv.fn(`preview--${site.name}`, "/where", { jar })).json()).toBe("preview");
  });

  test("needs this site's deploy key and a valid body", async () => {
    const site = await srv.createSite();
    const other = await srv.createSite();
    expect((await evalRaw(site, { code: "return 1;" }, "", "nope")).status).toBe(401);
    expect((await evalRaw(site, { code: "return 1;" }, "", other.deployKey)).status).toBe(401);
    expect((await evalRaw(site, { code: "return 1;" }, "", srv.token)).status).toBe(401);
    for (const body of [{}, { code: "" }, { code: "  " }, { code: 5 }, { code: "return 1;", timeoutMs: 0 }, { code: "return 1;", timeoutMs: 60_001 }, { code: "return 1;", timeoutMs: "5" }]) {
      const r = await evalRaw(site, body);
      expect(r.status).toBe(400);
      expect(((await r.json()) as { error: string }).error).toBeString();
    }
    expect((await evalRaw(site, { code: "x".repeat(1024 * 1024 + 1) })).status).toBe(400);
    expect((await evalRaw(site, { code: "return 1;" }, "?slot=both")).status).toBe(400);
    const bad = await srv.api("POST", `/api/sites/${site.name}/eval`, { token: site.deployKey, body: "not json" });
    expect(bad.status).toBe(400);
  });
});
