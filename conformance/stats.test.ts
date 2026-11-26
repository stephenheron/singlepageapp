// Stats: hourly page-load and function-call counters, read through
// GET /api/sites/<name>/stats with the deploy key.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { CookieJar, startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

type Row = { day?: string; hour?: string; kind: string; name: string; calls: number; errors: number; total_ms: number };
type Stats = { from: string; to: string; rows: Row[] };

function stats(site: CreatedSite, query = "", token = site.deployKey): Promise<Response> {
  return srv.api("GET", `/api/sites/${site.name}/stats${query}`, { token });
}

async function read(site: CreatedSite, query = ""): Promise<Stats> {
  const r = await stats(site, query);
  const text = await r.text();
  if (r.status !== 200) throw new Error(`stats: ${r.status} ${text}`);
  return JSON.parse(text) as Stats;
}

/** `kind name calls/errors` for each row, ignoring time. */
const summary = (s: Stats) => s.rows.map((r) => `${r.kind} ${r.name} ${r.calls}/${r.errors}`);

const utcDay = (offset = 0) => new Date(Date.now() + offset * 86_400_000).toISOString().slice(0, 10);

describe("stats", () => {
  test("page loads and function calls are counted and read back", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, "public/index.html", "<p>home</p>");
    await srv.upload(site.name, site.deployKey, "public/app.js", "1");
    await srv.upload(site.name, site.deployKey, "server/hello.js", `export default () => "hi";`);
    await srv.upload(site.name, site.deployKey, "server/fail.js", `export default () => { throw new Error("no"); };`);

    expect((await srv.fetch(site.name, "/")).status).toBe(200);
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
    expect((await srv.fetch(site.name, "/app.js")).status).toBe(200);
    expect((await srv.fetch(site.name, "/missing.html")).status).toBe(404);
    expect((await srv.fn(site.name, "/hello")).status).toBe(200);
    expect((await srv.fn(site.name, "/fail")).status).toBe(500);
    expect((await srv.fn(site.name, "/nothing")).status).toBe(404);

    // Read at once: the route writes pending counts before answering.
    const daily = await read(site);
    expect(daily.to).toBe(utcDay());
    expect(daily.from).toBe(utcDay(-29));
    expect(summary(daily)).toEqual(["fn server/fail.js 1/1", "fn server/hello.js 1/0", "page index.html 2/0"]);
    expect(daily.rows.every((r) => r.day === utcDay() && r.hour === undefined)).toBe(true);
    expect(daily.rows.find((r) => r.kind === "page")?.total_ms).toBe(0);

    const hourly = await read(site, "?by=hour&days=1");
    expect(hourly.from).toBe(utcDay());
    expect(summary(hourly)).toEqual(summary(daily));
    const hour = `${new Date().toISOString().slice(0, 13)}:00Z`;
    expect(hourly.rows.every((r) => r.hour === hour && r.day === undefined)).toBe(true);
  });

  test("the preview's traffic is not counted", async () => {
    const site = await srv.createSite();
    const put = await srv.api("PUT", `/api/sites/${site.name}/files?path=public%2Findex.html&slot=preview`, {
      token: site.deployKey,
      body: "<p>preview</p>",
    });
    expect(put.status).toBe(200);
    const link = await srv.api("POST", `/api/sites/${site.name}/preview/link`, { token: site.deployKey });
    const url = new URL(((await link.json()) as { url: string }).url);
    const jar = new CookieJar();
    expect((await srv.fetch(`preview--${site.name}`, `${url.pathname}${url.search}`, { jar })).status).toBe(303);
    const page = await srv.fetch(`preview--${site.name}`, "/", { jar });
    expect(await page.text()).toContain("<p>preview</p>");
    expect((await read(site)).rows).toEqual([]);
  });

  test("the endpoint needs the site's deploy key and checks its parameters", async () => {
    const site = await srv.createSite();
    const other = await srv.createSite();
    expect((await stats(site, "", "wrong")).status).toBe(401);
    expect((await stats(site, "", other.deployKey)).status).toBe(401);
    expect((await stats(site, "", srv.token)).status).toBe(401);
    expect((await srv.api("GET", `/api/sites/${site.name}/stats`)).status).toBe(401);
    for (const q of ["?days=0", "?days=91", "?days=1.5", "?by=month"]) {
      const r = await stats(site, q);
      expect(r.status).toBe(400);
      expect(((await r.json()) as { error: string }).error).toMatch(/'(days|by)' must be/);
    }
    expect((await read(site, "?days=90")).from).toBe(utcDay(-89));
    expect((await srv.api("GET", "/api/sites/no-such-site/stats", { token: site.deployKey })).status).toBe(404);
    expect((await srv.api("POST", `/api/sites/${site.name}/stats`, { token: site.deployKey })).status).toBe(404);
  });

  test("counts still pending at shutdown are written before the server exits", async () => {
    const site = await srv.createSite();
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
    await srv.restart();
    expect(summary(await read(site))).toEqual(["page index.html 1/0"]);
  });
});
