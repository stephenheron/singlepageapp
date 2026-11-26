// Per-client token-bucket rate limits on /__fn/* and KV writes.
// A dedicated instance with tiny buckets and (effectively) no refill.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, type TestServer } from "./harness.ts";

const BURST = 3;
let srv: TestServer;
beforeAll(async () => {
  srv = await startServer({
    env: {
      SINGLEPAGE_RL_FN_RPS: "0.0001",
      SINGLEPAGE_RL_FN_BURST: String(BURST),
      SINGLEPAGE_RL_WRITE_RPS: "0.0001",
      SINGLEPAGE_RL_WRITE_BURST: String(BURST),
    },
  });
});
afterAll(() => srv?.stop());

async function expect429(r: Response): Promise<void> {
  expect(r.status).toBe(429);
  expect(r.headers.get("content-type")).toBe("application/json");
  expect(r.headers.get("retry-after")).toBe("1");
  expect(await r.json()).toEqual({ error: "rate limited" });
}

/**
 * Distinct client identity per test via X-Forwarded-For: the suite connects
 * from loopback, which the default SINGLEPAGE_TRUSTED_PROXIES trusts.
 */
let ipN = 0;
const freshIp = () => `203.0.113.${++ipN}`;

describe("/__fn", () => {
  test(`allows a burst of ${BURST}, then 429 with retry-after: 1`, async () => {
    const site = await srv.createSite("rl-fn");
    await srv.upload(site.name, site.deployKey, "server/f.js", "export default () => 1;");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST; i++) expect((await srv.fn(site.name, "/f", { headers: xff })).status).toBe(200);
    const r = await srv.fn(site.name, "/f", { headers: xff });
    await expect429(r);
  });

  test("the limited response still carries an identity cookie", async () => {
    const site = await srv.createSite("rl-cookie");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST; i++) await srv.fn(site.name, "/missing", { headers: xff });
    const r = await srv.fn(site.name, "/missing", { headers: xff });
    expect(r.status).toBe(429);
    expect(r.headers.getSetCookie()[0]).toStartWith("sp_uid=");
  });

  test("every method and every outcome (404s too) consumes tokens", async () => {
    const site = await srv.createSite("rl-methods");
    const xff = { "x-forwarded-for": freshIp() };
    expect((await srv.fn(site.name, "/missing", { headers: xff })).status).toBe(404);
    expect((await srv.fn(site.name, "/missing", { method: "POST", body: "x", headers: xff })).status).toBe(404);
    expect((await srv.fn(site.name, "", { method: "DELETE", headers: xff })).status).toBe(404);
    await expect429(await srv.fn(site.name, "/missing", { headers: xff }));
  });

  test("unknown sites are a 404 before any limiting", async () => {
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST + 2; i++) {
      const r = await srv.fn("rl-nosuch", "/x", { headers: xff });
      expect(r.status).toBe(404);
      expect(await r.json()).toEqual({ error: "unknown site" });
    }
  });
});

describe("KV writes", () => {
  test("PUT and DELETE on /__kv share one bucket; reads are never limited", async () => {
    const site = await srv.createSite("rl-kv");
    const xff = { "x-forwarded-for": freshIp() };
    const kv = (method: string) => srv.fetch(site.name, "/__kv/k", { method, body: method === "PUT" ? "1" : undefined, headers: xff });
    expect((await kv("PUT")).status).toBe(200);
    expect((await kv("DELETE")).status).toBe(200);
    expect((await kv("PUT")).status).toBe(200);
    await expect429(await kv("PUT"));
    await expect429(await kv("DELETE"));
    for (let i = 0; i < 10; i++) expect((await kv("GET")).status).toBe(200);
    expect((await srv.fetch(site.name, "/__kv", { headers: xff })).status).toBe(200);
  });

  test("rejected methods (405) are still counted when PUT/DELETE", async () => {
    const site = await srv.createSite("rl-kv-405");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST; i++) expect((await srv.fetch(site.name, "/__kv", { method: "PUT", body: "1", headers: xff })).status).toBe(405);
    await expect429(await srv.fetch(site.name, "/__kv", { method: "PUT", body: "1", headers: xff }));
    // POST is not a "write" for the limiter: never 429, just 405.
    for (let i = 0; i < 5; i++) expect((await srv.fetch(site.name, "/__kv/k", { method: "POST", body: "1", headers: xff })).status).toBe(405);
  });

  test("/__me/kv writes share the write bucket with /__kv", async () => {
    const site = await srv.createSite("rl-me");
    const xff = { "x-forwarded-for": freshIp() };
    expect((await srv.fetch(site.name, "/__me/kv/a", { method: "PUT", body: "1", headers: xff })).status).toBe(200);
    expect((await srv.fetch(site.name, "/__kv/b", { method: "PUT", body: "1", headers: xff })).status).toBe(200);
    expect((await srv.fetch(site.name, "/__me/kv/a", { method: "DELETE", headers: xff })).status).toBe(200);
    await expect429(await srv.fetch(site.name, "/__me/kv/a", { method: "PUT", body: "1", headers: xff }));
    await expect429(await srv.fetch(site.name, "/__kv/b", { method: "PUT", body: "1", headers: xff }));
    // /__me itself and /__me/kv reads are not limited.
    expect((await srv.fetch(site.name, "/__me", { headers: xff })).status).toBe(200);
    expect((await srv.fetch(site.name, "/__me/kv", { headers: xff })).status).toBe(200);
  });

  test("the fn and write buckets are independent", async () => {
    const site = await srv.createSite("rl-indep");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST; i++) await srv.fetch(site.name, "/__kv/k", { method: "PUT", body: "1", headers: xff });
    await expect429(await srv.fetch(site.name, "/__kv/k", { method: "PUT", body: "1", headers: xff }));
    expect((await srv.fn(site.name, "/x", { headers: xff })).status).toBe(404); // not 429
  });

  test("server-side ctx.kv writes are not limited", async () => {
    const site = await srv.createSite("rl-ctx");
    await srv.upload(site.name, site.deployKey, "server/w.js", "export default (req, ctx) => { for (let i = 0; i < 20; i++) ctx.kv.set('k' + i, i); return 'ok'; };");
    const r = await srv.fn(site.name, "/w", { headers: { "x-forwarded-for": freshIp() } });
    expect(await r.json()).toBe("ok");
  });
});

describe("isolation and client identity", () => {
  test("buckets are per site", async () => {
    const a = await srv.createSite("rl-site-a");
    const b = await srv.createSite("rl-site-b");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < BURST; i++) await srv.fn(a.name, "/x", { headers: xff });
    await expect429(await srv.fn(a.name, "/x", { headers: xff }));
    expect((await srv.fn(b.name, "/x", { headers: xff })).status).toBe(404);
  });

  test("buckets are per client IP (rightmost untrusted X-Forwarded-For entry)", async () => {
    const site = await srv.createSite("rl-ip");
    const ip = freshIp();
    for (let i = 0; i < BURST; i++) await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": ip } });
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": ip } }));
    // A different client is unaffected.
    expect((await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": freshIp() } })).status).toBe(404);
    // Prepending a spoofed address doesn't escape the bucket: the rightmost public entry is used.
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": `198.51.100.77, ${ip}` } }));
    // Trailing trusted hops (the proxy chain) are skipped.
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": `${ip}, 10.0.0.5, 127.0.0.1, 192.168.1.1, 172.16.0.1` } }));
  });

  test("when every X-Forwarded-For hop is trusted, the leftmost is the client", async () => {
    const site = await srv.createSite("rl-trusted-chain");
    const headers = [{ "x-forwarded-for": "10.1.1.1" }, { "x-forwarded-for": "10.1.1.1, 192.168.0.9" }, { "x-forwarded-for": "10.1.1.1, 127.0.0.1" }];
    for (const h of headers) expect((await srv.fn(site.name, "/x", { headers: h })).status).toBe(404);
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": "10.1.1.1" } }));
    // Without the header the peer (127.0.0.1) is its own client.
    expect((await srv.fn(site.name, "/x")).status).toBe(404);
  });

  test("addresses are compared parsed, not as text", async () => {
    const site = await srv.createSite("rl-parsed");
    for (const ip of ["2001:db8::7", "2001:DB8:0:0::7", "2001:0db8::0007"]) {
      expect((await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": ip } })).status).toBe(404);
    }
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": "2001:db8:0000::7" } }));
    // An IPv4-mapped IPv6 address is the IPv4 client.
    const v4 = freshIp();
    for (let i = 0; i < BURST; i++) await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": v4 } });
    await expect429(await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": `::ffff:${v4}` } }));
  });

  test("an entry that isn't an address stops the walk at the hop before it", async () => {
    const site = await srv.createSite("rl-junk");
    // "junk" is not an address: the client is 127.0.0.1 (the peer) each time.
    for (let i = 0; i < BURST; i++) {
      expect((await srv.fn(site.name, "/x", { headers: { "x-forwarded-for": `${freshIp()}, junk` } })).status).toBe(404);
    }
    await expect429(await srv.fn(site.name, "/x"));
  });

  test("static files, /__inject.js, /up and the API are never limited", async () => {
    const site = await srv.createSite("rl-static");
    const xff = { "x-forwarded-for": freshIp() };
    for (let i = 0; i < 10; i++) {
      expect((await srv.fetch(site.name, "/", { headers: xff })).status).toBe(200);
      expect((await srv.fetch(site.name, "/__inject.js", { headers: xff })).status).toBe(200);
      expect((await srv.fetch(site.name, "/up", { headers: xff })).status).toBe(200);
    }
    for (let i = 0; i < 5; i++) expect((await srv.putFile(site.name, site.deployKey, "public/x.txt", "x")).status).toBe(200);
  });
});

describe("untrusted peers (SINGLEPAGE_TRUSTED_PROXIES empty)", () => {
  let direct: TestServer;
  beforeAll(async () => {
    direct = await startServer({
      env: { SINGLEPAGE_TRUSTED_PROXIES: "", SINGLEPAGE_RL_FN_RPS: "0.0001", SINGLEPAGE_RL_FN_BURST: String(BURST) },
    });
  });
  afterAll(() => direct?.stop());

  test("X-Forwarded-For is ignored: every request is the peer's", async () => {
    const site = await direct.createSite("rl-direct");
    for (let i = 0; i < BURST; i++) {
      const r = await direct.fn(site.name, "/x", { headers: { "x-forwarded-for": freshIp() } });
      expect(r.status).toBe(404);
    }
    await expect429(await direct.fn(site.name, "/x", { headers: { "x-forwarded-for": freshIp() } }));
  });

  test("X-Forwarded-Proto is ignored: no Secure cookie, http URLs", async () => {
    const site = await direct.createSite("rl-direct-proto");
    const r = await direct.fetch(site.name, "/", { headers: { "x-forwarded-proto": "https" } });
    expect(r.headers.getSetCookie()[0]).not.toContain("Secure");
    const created = await direct.api("POST", "/api/sites", {
      token: direct.token,
      json: { name: "rl-direct-url" },
      headers: { "x-forwarded-proto": "https" },
    });
    expect((await created.json()).url).toStartWith("http://");
  });
});

describe("a custom trusted range that excludes the peer", () => {
  let other: TestServer;
  beforeAll(async () => {
    other = await startServer({
      env: { SINGLEPAGE_TRUSTED_PROXIES: "10.0.0.0/8, 2001:db8::1", SINGLEPAGE_RL_FN_RPS: "0.0001", SINGLEPAGE_RL_FN_BURST: "1" },
    });
  });
  afterAll(() => other?.stop());

  test("a loopback peer outside the configured ranges is not believed", async () => {
    const site = await other.createSite("rl-custom");
    expect((await other.fn(site.name, "/x", { headers: { "x-forwarded-for": freshIp() } })).status).toBe(404);
    await expect429(await other.fn(site.name, "/x", { headers: { "x-forwarded-for": freshIp() } }));
  });
});

describe("refill", () => {
  let fast: TestServer;
  beforeAll(async () => {
    fast = await startServer({ env: { SINGLEPAGE_RL_FN_RPS: "20", SINGLEPAGE_RL_FN_BURST: "1" } });
  });
  afterAll(() => fast?.stop());

  test("tokens refill at RPS", async () => {
    const site = await fast.createSite("rl-refill");
    expect((await fast.fn(site.name, "/x")).status).toBe(404);
    // Back-to-back requests drain the single token...
    let limited = false;
    for (let i = 0; i < 5 && !limited; i++) limited = (await fast.fn(site.name, "/x")).status === 429;
    expect(limited).toBe(true);
    // ...and at 20 rps a token is back within ~50 ms.
    const t0 = Date.now();
    let ok = false;
    while (!ok && Date.now() - t0 < 2000) {
      await Bun.sleep(20);
      ok = (await fast.fn(site.name, "/x")).status === 404;
    }
    expect(ok).toBe(true);
  });
});
