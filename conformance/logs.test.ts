// Logs: what server and cron code wrote with console.*, read through
// GET /api/sites/<name>/logs with the deploy key.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { CookieJar, startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

type Line = { id: number; ts: number; source: string; level: string; message: string };

function logs(site: CreatedSite, query = "", token = site.deployKey): Promise<Response> {
  return srv.api("GET", `/api/sites/${site.name}/logs${query}`, { token });
}

async function read(site: CreatedSite, query = ""): Promise<Line[]> {
  const r = await logs(site, query);
  const text = await r.text();
  if (r.status !== 200) throw new Error(`logs: ${r.status} ${text}`);
  return (JSON.parse(text) as { logs: Line[] }).logs;
}

const messages = (lines: Line[]) => lines.map((l) => l.message);

const LOGGER = `export default (req) => { for (const m of req.query.m.split(",")) console.log(m); return 1; };`;

async function say(host: string, ...lines: string[]): Promise<void> {
  expect((await srv.fn(host, `/say?m=${lines.join(",")}`)).status).toBe(200);
}

describe("logs", () => {
  test("lines come back oldest first, newest window or after a cursor", async () => {
    const site = await srv.createSite();
    expect(await read(site)).toEqual([]);
    await srv.upload(site.name, site.deployKey, "server/say.js", LOGGER);
    await srv.upload(site.name, site.deployKey, "server/warn.js", `export default () => { console.warn("careful"); return 1; };`);
    await say(site.name, "a", "b", "c");
    expect((await srv.fn(site.name, "/warn")).status).toBe(200);

    const all = await read(site);
    expect(all.map(({ source, level, message }) => ({ source, level, message }))).toEqual([
      { source: "server/say.js", level: "log", message: "a" },
      { source: "server/say.js", level: "log", message: "b" },
      { source: "server/say.js", level: "log", message: "c" },
      { source: "server/warn.js", level: "warn", message: "careful" },
    ]);
    expect(all.every((l) => Math.abs(l.ts - Date.now()) < 60_000)).toBe(true);
    const ids = all.map((l) => l.id);
    expect([...ids].sort((x, y) => x - y)).toEqual(ids);

    expect(messages(await read(site, "?limit=2"))).toEqual(["c", "careful"]);
    expect(messages(await read(site, `?after=${ids[0]}&limit=2`))).toEqual(["b", "c"]);
    expect(await read(site, `?after=${ids[3]}`)).toEqual([]);
    // A cursor past the newest line (the logs were emptied since): the newest again.
    expect(messages(await read(site, `?after=${ids[3] + 1000}&limit=1`))).toEqual(["careful"]);
  });

  test("the preview has its own logs", async () => {
    const site = await srv.createSite();
    expect((await logs(site, "?slot=preview")).status).toBe(409);

    await srv.upload(site.name, site.deployKey, "server/say.js", LOGGER);
    await say(site.name, "on-live");
    const put = await srv.api("PUT", `/api/sites/${site.name}/files?path=server/say.js&slot=preview`, {
      token: site.deployKey,
      body: LOGGER,
    });
    expect(put.status).toBe(200);
    expect(await read(site, "?slot=preview")).toEqual([]);

    const link = await srv.api("POST", `/api/sites/${site.name}/preview/link`, { token: site.deployKey });
    const url = new URL(((await link.json()) as { url: string }).url);
    const jar = new CookieJar();
    expect((await srv.fetch(`preview--${site.name}`, `${url.pathname}${url.search}`, { jar })).status).toBe(303);
    expect((await srv.fn(`preview--${site.name}`, "/say?m=on-preview", { jar })).status).toBe(200);

    expect(messages(await read(site, "?slot=preview"))).toEqual(["on-preview"]);
    expect(messages(await read(site, "?slot=live"))).toEqual(["on-live"]);
    expect(messages(await read(site))).toEqual(["on-live"]);
  });

  test("needs this site's deploy key and valid parameters", async () => {
    const site = await srv.createSite();
    const other = await srv.createSite();
    expect((await logs(site, "", "nope")).status).toBe(401);
    expect((await logs(site, "", other.deployKey)).status).toBe(401);
    for (const q of ["?limit=0", "?limit=1001", "?limit=x", "?after=-1", "?after=x", "?slot=both"]) {
      const r = await logs(site, q);
      expect(r.status).toBe(400);
      expect(((await r.json()) as { error: string }).error).toBeString();
    }
    expect((await logs(site, "?limit=1000")).status).toBe(200);
  });
});
