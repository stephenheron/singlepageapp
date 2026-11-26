// Custom domains: API validation, add/list/verify/primary/remove, conflicts,
// pending status, activation, routing and canonical redirects.
//
// Activation needs the domain's A/AAAA records to resolve to
// SINGLEPAGE_PUBLIC_IPS. Without a test DNS map, lookups use real DNS: names
// under `.invalid` never resolve, so they stay pending deterministically, and
// the CONFORMANCE_NETWORK=1 block uses real public names. The static-DNS
// blocks at the end of this file run activation offline.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startServer, NETWORK, REPO_ROOT, DEFAULT_CMD, uniq, pollUntil, type TestServer, type CreatedSite } from "./harness.ts";

const SERVER_IP = "203.0.113.10";
const DNS_TIMEOUT = 30_000; // the add/verify calls do a real (failing) DNS lookup

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer({ env: { SINGLEPAGE_PUBLIC_IPS: ` ${SERVER_IP} , ` } });
});
afterAll(() => srv?.stop());

const dom = (site: string, rest = "", init: { method?: string; json?: unknown; token?: string | null; body?: string } = {}) =>
  srv.api(init.method ?? "GET", `/api/sites/${site}/domains${rest}`, {
    token: init.token === null ? undefined : (init.token ?? srv.token),
    json: init.json,
    body: init.body,
    headers: init.body !== undefined ? { "content-type": "application/json" } : undefined,
  });

async function expectJson(r: Response, status: number, body?: unknown): Promise<any> {
  expect(r.status).toBe(status);
  expect(r.headers.get("content-type")).toBe("application/json");
  const j = await r.json();
  if (body !== undefined) expect(j).toEqual(body);
  return j;
}

const invalidName = () => `${uniq("d")}.example.invalid`;

describe("auth and addressing", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("dom-auth");
  });

  test("every domain route needs the admin token", async () => {
    for (const [method, rest] of [
      ["GET", ""],
      ["POST", ""],
      ["POST", "/x.example.com/verify"],
      ["PATCH", "/x.example.com"],
      ["DELETE", "/x.example.com"],
    ] as const) {
      await expectJson(await dom(s.name, rest, { method, token: null }), 401, { error: "unauthorized" });
      await expectJson(await dom(s.name, rest, { method, token: s.deployKey }), 401, { error: "unauthorized" });
    }
  });

  test("site name validation and existence", async () => {
    await expectJson(await dom("Bad_Name"), 400, { error: "invalid site name" });
    await expectJson(await dom("no-such-site"), 404, { error: "unknown site" });
  });

  test("method and path errors", async () => {
    await expectJson(await dom(s.name, "", { method: "PUT" }), 405, { error: "method not allowed" });
    await expectJson(await dom(s.name, "", { method: "DELETE" }), 405, { error: "method not allowed" });
    await expectJson(await dom(s.name, "/x.example.com", { method: "POST" }), 405, { error: "method not allowed" });
    await expectJson(await dom(s.name, "/x.example.com", { method: "GET" }), 405, { error: "method not allowed" });
    await expectJson(await dom(s.name, "/x.example.com/verify", { method: "GET" }), 405, { error: "method not allowed" });
    await expectJson(await dom(s.name, "/a/b"), 404, { error: "not found" });
    await expectJson(await dom(s.name, "/bad_domain!", { method: "DELETE" }), 400, { error: `"bad_domain!" is not a valid hostname` });
  });

  test("a new site has no domains", async () => {
    await expectJson(await dom(s.name), 200, { domains: [] });
  });
});

describe("validation on add", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("dom-validate");
  });
  const add = (domain: unknown) => dom(s.name, "", { method: "POST", json: { domain } });

  test("bad bodies", async () => {
    await expectJson(await dom(s.name, "", { method: "POST", body: "nope" }), 400, { error: "invalid JSON body" });
    await expectJson(await dom(s.name, "", { method: "POST", body: "{}" }), 400, { error: "a 'domain' is required" });
    await expectJson(await add(""), 400, { error: "a 'domain' is required" });
    await expectJson(await add("   "), 400, { error: "a 'domain' is required" });
  });

  const rejects: Array<[string, string]> = [
    ["https://shop.example.com", "give a bare hostname (no scheme, port, or path)"],
    ["shop.example.com:8080", "give a bare hostname (no scheme, port, or path)"],
    ["shop.example.com/path", "give a bare hostname (no scheme, port, or path)"],
    ["user@shop.example.com", "give a bare hostname (no scheme, port, or path)"],
    ["shop example.com", "give a bare hostname (no scheme, port, or path)"],
    ["1.2.3.4", "IP addresses can't be custom domains"],
    ["com", `"com" is not a valid hostname`],
    ["localhost", `"localhost" is not a valid hostname`],
    ["a..b.com", `"a..b.com" is not a valid hostname`],
    ["-a.example.com", `"-a.example.com" is not a valid hostname`],
    ["a-.example.com", `"a-.example.com" is not a valid hostname`],
    ["under_score.example.com", `"under_score.example.com" is not a valid hostname`],
    ["shop.example.123", `"shop.example.123" is not a valid hostname`],
    [`${"a".repeat(64)}.example.com`, `"${"a".repeat(64)}.example.com" is not a valid hostname`],
    [`${"a.".repeat(127)}com`, "domain is too long"],
    // BASE_DOMAIN is "localhost" in the suite.
    ["shop.localhost", "localhost and its subdomains are managed by single-page itself"],
    ["SHOP.LOCALHOST.", "localhost and its subdomains are managed by single-page itself"],
  ];
  for (const [input, error] of rejects) {
    test(`rejects ${JSON.stringify(input.length > 40 ? input.slice(0, 40) + "…" : input)}`, async () => {
      await expectJson(await add(input), 400, { error });
    });
  }

  test("a domain that isn't a JSON string is rejected", async () => {
    for (const d of [12, true, ["a.example.com"], { d: 1 }]) {
      await expectJson(await add(d), 400, { error: "a 'domain' is required" });
    }
  });
});

describe("lifecycle (offline: domains stay pending)", () => {
  let s: CreatedSite;
  let other: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("dom-life");
    other = await srv.createSite("dom-other");
  });

  test(
    "add: 201 { domain: record, check }, normalised, pending, first is primary",
    async () => {
      const name = invalidName();
      const t0 = Date.now();
      const r = await dom(s.name, "", { method: "POST", json: { domain: `  ${name.toUpperCase()}. ` } });
      const body = await expectJson(r, 201);
      expect(Object.keys(body)).toEqual(["domain", "check"]);
      const rec = body.domain;
      expect(Object.keys(rec)).toEqual(["domain", "status", "primary", "addedAt", "verifiedAt", "lastCheck"]);
      expect(rec.domain).toBe(name);
      expect(rec.status).toBe("pending");
      expect(rec.primary).toBe(true);
      expect(rec.addedAt).toBeGreaterThanOrEqual(t0 - 5);
      expect(rec.verifiedAt).toBeNull();
      expect(Object.keys(rec.lastCheck)).toEqual(["at", "ips", "error"]);
      expect(rec.lastCheck.ips).toEqual([]);
      expect(typeof rec.lastCheck.error).toBe("string");

      expect(Object.keys(body.check)).toEqual(["ok", "ips", "expected", "error"]);
      expect(body.check.ok).toBe(false);
      expect(body.check.expected).toEqual([SERVER_IP]); // trimmed, empty entries dropped
      expect(body.check.ips).toEqual([]);
      expect(body.check.error).toBe(rec.lastCheck.error);
      if (NETWORK) expect(body.check.error).toBe("no A/AAAA records yet"); // NXDOMAIN

      const list = await expectJson(await dom(s.name), 200);
      expect(list.domains).toEqual([rec]);
    },
    DNS_TIMEOUT,
  );

  test(
    "the second domain is not primary; primary:true moves it; re-adding is a no-op",
    async () => {
      const t = await srv.createSite("dom-primary");
      const first = invalidName();
      const second = invalidName();
      const third = invalidName();
      await dom(t.name, "", { method: "POST", json: { domain: first } });
      const r2 = await expectJson(await dom(t.name, "", { method: "POST", json: { domain: second } }), 201);
      expect(r2.domain.primary).toBe(false);
      const r3 = await expectJson(await dom(t.name, "", { method: "POST", json: { domain: third, primary: true } }), 201);
      expect(r3.domain.primary).toBe(true);
      const { domains } = await expectJson(await dom(t.name), 200);
      expect(domains.map((d: any) => [d.domain, d.primary])).toEqual([
        [first, false],
        [second, false],
        [third, true],
      ]);
      // Re-adding keeps the record (same addedAt) and only applies `primary`.
      const again = await expectJson(await dom(t.name, "", { method: "POST", json: { domain: first, primary: true } }), 201);
      expect(again.domain.addedAt).toBe(domains[0].addedAt);
      expect(again.domain.primary).toBe(true);
      const after = (await expectJson(await dom(t.name), 200)).domains;
      expect(after.length).toBe(3);
      expect(after.filter((d: any) => d.primary).map((d: any) => d.domain)).toEqual([first]);
      // primary:false on add clears that domain's flag only.
      await dom(t.name, "", { method: "POST", json: { domain: first, primary: false } });
      expect((await expectJson(await dom(t.name), 200)).domains.every((d: any) => !d.primary)).toBe(true);
      // A new domain added with primary:false stays non-primary even with no primary.
      const unclaimed = invalidName();
      const ru = await expectJson(await dom(t.name, "", { method: "POST", json: { domain: unclaimed, primary: false } }), 201);
      expect(ru.domain.primary).toBe(false);
      expect((await expectJson(await dom(t.name), 200)).domains.every((d: any) => !d.primary)).toBe(true);
      // A non-boolean primary is ignored (default rule: primary when none is).
      const fourth = invalidName();
      const r4 = await expectJson(await dom(t.name, "", { method: "POST", json: { domain: fourth, primary: "yes" } }), 201);
      expect(r4.domain.primary).toBe(true);
    },
    DNS_TIMEOUT,
  );

  test(
    "a domain attached to another site is 409",
    async () => {
      const name = invalidName();
      await expectJson(await dom(s.name, "", { method: "POST", json: { domain: name } }), 201);
      await expectJson(await dom(other.name, "", { method: "POST", json: { domain: name } }), 409, {
        error: `${name} is already attached to another site`,
      });
      // Case/trailing-dot variants are the same domain.
      await expectJson(await dom(other.name, "", { method: "POST", json: { domain: name.toUpperCase() + "." } }), 409);
    },
    DNS_TIMEOUT,
  );

  test(
    "verify re-checks and records the result",
    async () => {
      const name = invalidName();
      await dom(s.name, "", { method: "POST", json: { domain: name } });
      const v = await expectJson(await dom(s.name, `/${name}/verify`, { method: "POST" }), 200);
      expect(Object.keys(v)).toEqual(["domain", "check"]);
      expect(v.domain.status).toBe("pending");
      expect(v.check.ok).toBe(false);
      await expectJson(await dom(s.name, `/${invalidName()}/verify`, { method: "POST" }), 404);
    },
    DNS_TIMEOUT,
  );

  test(
    "PATCH primary",
    async () => {
      const t = await srv.createSite("dom-patch");
      const a = invalidName();
      const b = invalidName();
      await dom(t.name, "", { method: "POST", json: { domain: a } });
      await dom(t.name, "", { method: "POST", json: { domain: b } });

      let r = await expectJson(await dom(t.name, `/${b}`, { method: "PATCH", json: { primary: true } }), 200);
      expect(Object.keys(r)).toEqual(["domains"]);
      expect(r.domains.map((d: any) => [d.domain, d.primary])).toEqual([
        [a, false],
        [b, true],
      ]);
      // primary:false on a non-primary domain is a no-op.
      r = await expectJson(await dom(t.name, `/${a}`, { method: "PATCH", json: { primary: false } }), 200);
      expect(r.domains.map((d: any) => d.primary)).toEqual([false, true]);
      // primary:false on the primary clears it.
      r = await expectJson(await dom(t.name, `/${b}`, { method: "PATCH", json: { primary: false } }), 200);
      expect(r.domains.map((d: any) => d.primary)).toEqual([false, false]);
      // The path segment is normalised too.
      r = await expectJson(await dom(t.name, `/${a.toUpperCase()}.`, { method: "PATCH", json: { primary: true } }), 200);
      expect(r.domains.map((d: any) => d.primary)).toEqual([true, false]);

      await expectJson(await dom(t.name, `/${a}`, { method: "PATCH", body: "nope" }), 400, { error: "invalid JSON body" });
      await expectJson(await dom(t.name, `/${a}`, { method: "PATCH", json: {} }), 400, { error: "'primary' (boolean) is required" });
      await expectJson(await dom(t.name, `/${a}`, { method: "PATCH", json: { primary: "yes" } }), 400, {
        error: "'primary' (boolean) is required",
      });
      const missing = invalidName();
      await expectJson(await dom(t.name, `/${missing}`, { method: "PATCH", json: { primary: true } }), 404, {
        error: `${missing} is not attached to this site`,
      });
    },
    DNS_TIMEOUT,
  );

  test(
    "DELETE detaches; a second delete is 404; then another site may claim it",
    async () => {
      const name = invalidName();
      await dom(s.name, "", { method: "POST", json: { domain: name } });
      await expectJson(await dom(s.name, `/${name}`, { method: "DELETE" }), 200, { ok: true, domain: name, deleted: true });
      await expectJson(await dom(s.name, `/${name}`, { method: "DELETE" }), 404, { error: `${name} is not attached to this site` });
      expect((await expectJson(await dom(s.name), 200)).domains.some((d: any) => d.domain === name)).toBe(false);
      await expectJson(await dom(other.name, "", { method: "POST", json: { domain: name } }), 201);
    },
    DNS_TIMEOUT,
  );

  test(
    "deleting a site releases its domains",
    async () => {
      const t = await srv.createSite("dom-release");
      const name = invalidName();
      await dom(t.name, "", { method: "POST", json: { domain: name } });
      await srv.deleteSite(t.name);
      await expectJson(await dom(other.name, "", { method: "POST", json: { domain: name } }), 201);
      // A recreated site of the same name starts with no domains.
      const again = await srv.createSite("dom-release");
      await expectJson(await dom(again.name), 200, { domains: [] });
    },
    DNS_TIMEOUT,
  );

  test(
    "pending domains don't route, don't pass the TLS gate and don't redirect",
    async () => {
      const t = await srv.createSite("dom-pending");
      const name = invalidName();
      await dom(t.name, "", { method: "POST", json: { domain: name } }); // becomes primary, but pending
      const r = await srv.fetch(null, "/", { headers: { host: name } });
      expect(r.status).toBe(404);
      expect(await r.json()).toEqual({ error: "unknown host" });
      expect((await srv.fetch(null, `/internal/allow_domain?domain=${name}`)).status).toBe(404);
      const page = await srv.fetch(t.name, "/");
      expect(page.status).toBe(200); // no canonical redirect while pending
      // The apex still lists the site under its subdomain.
      expect(await (await srv.fetch(null, "/")).text()).toContain(`href="http://${t.name}.localhost:${srv.port}/"`);
    },
    DNS_TIMEOUT,
  );

  test(
    "domains persist across a restart (meta table)",
    async () => {
      const own = await startServer({ env: { SINGLEPAGE_PUBLIC_IPS: SERVER_IP } });
      try {
        const t = await own.createSite("dom-persist");
        const name = invalidName();
        await own.api("POST", `/api/sites/${t.name}/domains`, { token: own.token, json: { domain: name } });
        const before = await (await own.api("GET", `/api/sites/${t.name}/domains`, { token: own.token })).json();
        await own.restart();
        const after = await (await own.api("GET", `/api/sites/${t.name}/domains`, { token: own.token })).json();
        expect(after).toEqual(before);
        // The ownership index is rebuilt from disk too.
        const u = await own.createSite("dom-persist-other");
        const r = await own.api("POST", `/api/sites/${u.name}/domains`, { token: own.token, json: { domain: name } });
        expect(r.status).toBe(409);
      } finally {
        await own.stop();
      }
    },
    DNS_TIMEOUT * 2,
  );
});

// --- Real DNS -------------------------------------------------------------------
// sslip.io answers <anything>.<a-b-c-d>.sslip.io with A <a.b.c.d> and no AAAA.

describe.skipIf(!NETWORK)("activation and canonical redirects [CONFORMANCE_NETWORK]", () => {
  let net: TestServer;
  let s: CreatedSite;
  let primary: string;
  let secondary: string;
  beforeAll(async () => {
    net = await startServer({ env: { SINGLEPAGE_PUBLIC_IPS: "127.0.0.1" } });
    s = await net.createSite("dom-live");
    await net.upload(s.name, s.deployKey, "public/index.html", "<p>live</p>");
    primary = `${uniq("p")}.127-0-0-1.sslip.io`;
    secondary = `${uniq("w")}.127-0-0-1.sslip.io`;
  }, DNS_TIMEOUT);
  afterAll(() => net?.stop());
  const ndom = (rest: string, method = "GET", json?: unknown) =>
    net.api(method, `/api/sites/${s.name}/domains${rest}`, { token: net.token, json });

  test(
    "a domain resolving to the server IPs activates on add",
    async () => {
      const body = await (await ndom("", "POST", { domain: primary })).json();
      expect(body.check).toEqual({ ok: true, ips: ["127.0.0.1"], expected: ["127.0.0.1"], error: null });
      expect(body.domain.status).toBe("active");
      expect(body.domain.primary).toBe(true);
      expect(typeof body.domain.verifiedAt).toBe("number");
      const sec = await (await ndom("", "POST", { domain: secondary })).json();
      expect(sec.domain.status).toBe("active");
      expect(sec.domain.primary).toBe(false);
    },
    DNS_TIMEOUT,
  );

  test("an active domain routes and passes the TLS gate", async () => {
    const r = await net.fetch(null, "/", { headers: { host: primary } });
    expect(r.status).toBe(200);
    expect(await r.text()).toContain("<p>live</p>");
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary}`)).status).toBe(200);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary.toUpperCase()}`)).status).toBe(200);
  });

  test("page loads on other hosts 301 to the primary, keeping path and query", async () => {
    for (const host of [`${s.name}.localhost:${net.port}`, secondary]) {
      for (const method of ["GET", "HEAD"]) {
        const r = await net.fetch(null, "/a/b?x=1&y=2", { method, headers: { host } });
        expect(r.status).toBe(301);
        expect(r.headers.get("location")).toBe(`https://${primary}/a/b?x=1&y=2`);
        expect(await r.text()).toBe("");
        expect(r.headers.getSetCookie()).toEqual([]); // redirected before identity
      }
    }
  });

  test("non-GET/HEAD and reserved /__* routes are never redirected", async () => {
    const host = `${s.name}.localhost:${net.port}`;
    expect((await net.fetch(null, "/", { method: "POST", headers: { host } })).status).toBe(405);
    for (const p of ["/__kv", "/__me", "/__inject.js", "/__fn/x", "/__anything"]) {
      expect((await net.fetch(null, p, { headers: { host } })).status).not.toBe(301);
    }
  });

  test("the apex lists the site under its primary domain (https)", async () => {
    const html = await (await net.fetch(null, "/")).text();
    expect(html).toContain(`<a class="card" href="https://${primary}/">`);
    expect(html).toContain(`<span class="sub">${primary}</span>`);
  });

  test("clearing the primary stops redirects; the domain keeps routing", async () => {
    await ndom(`/${primary}`, "PATCH", { primary: false });
    expect((await net.fetch(s.name, "/")).status).toBe(200);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(200);
    await ndom(`/${secondary}`, "PATCH", { primary: true });
    const r = await net.fetch(s.name, "/");
    expect(r.headers.get("location")).toBe(`https://${secondary}/`);
  });

  test(
    "a domain pointing elsewhere stays pending with the stray IPs reported",
    async () => {
      const stray = `${uniq("x")}.10-0-0-1.sslip.io`;
      const body = await (await ndom("", "POST", { domain: stray })).json();
      expect(body.domain.status).toBe("pending");
      expect(body.check).toEqual({ ok: false, ips: ["10.0.0.1"], expected: ["127.0.0.1"], error: "points at 10.0.0.1, not this server" });
    },
    DNS_TIMEOUT,
  );

  test("removing an active domain stops routing", async () => {
    await ndom(`/${secondary}`, "DELETE");
    const r = await net.fetch(null, "/", { headers: { host: secondary } });
    expect(r.status).toBe(404);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${secondary}`)).status).toBe(404);
    expect((await net.fetch(s.name, "/")).status).toBe(200); // the removed primary no longer redirects
  });

  test("deleting the site stops its domains routing", async () => {
    await net.deleteSite(s.name);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(404);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary}`)).status).toBe(404);
  });
});

// --- Static DNS -----------------------------------------------------------------
// The server reads SINGLEPAGE_UNSAFE_TEST_DNS (`host=ip,ip;host=ip`, a
// test-support map consulted before real DNS) and SINGLEPAGE_DOMAIN_SWEEP_MS,
// so activation, routing and redirects run offline.

const OURS_V4 = "203.0.113.10";
const OURS_V6 = "2001:db8::10";
const STRAY = "198.51.100.9";
const testDns = (entries: Record<string, string[]>) =>
  Object.entries(entries)
    .map(([h, ips]) => `${h}=${ips.join(",")}`)
    .join(";");

describe("activation and canonical redirects [static DNS]", () => {
  let net: TestServer;
  let s: CreatedSite;
  const primary = `${uniq("p")}.example.com`;
  const secondary = `${uniq("w")}.example.com`;
  const stray = `${uniq("x")}.example.com`;
  const empty = `${uniq("e")}.example.com`;
  beforeAll(async () => {
    net = await startServer({
      env: {
        SINGLEPAGE_PUBLIC_IPS: `${OURS_V4},${OURS_V6}`,
        SINGLEPAGE_UNSAFE_TEST_DNS: testDns({
          [primary]: [OURS_V4],
          [secondary]: [OURS_V4, OURS_V6],
          [stray]: [OURS_V4, STRAY],
          [empty]: [],
        }),
      },
    });
    s = await net.createSite("dom-static");
    await net.upload(s.name, s.deployKey, "public/index.html", "<p>live</p>");
  });
  afterAll(() => net?.stop());
  const ndom = (rest: string, method = "GET", json?: unknown) =>
    net.api(method, `/api/sites/${s.name}/domains${rest}`, { token: net.token, json });

  test("a domain resolving to the server IPs activates on add", async () => {
    const body = await (await ndom("", "POST", { domain: primary })).json();
    expect(body.check).toEqual({ ok: true, ips: [OURS_V4], expected: [OURS_V4, OURS_V6], error: null });
    expect(body.domain.status).toBe("active");
    expect(body.domain.primary).toBe(true);
    expect(typeof body.domain.verifiedAt).toBe("number");
    expect(body.domain.lastCheck).toEqual({ at: body.domain.verifiedAt, ips: [OURS_V4], error: null });
    const sec = await (await ndom("", "POST", { domain: secondary })).json();
    expect(sec.check.ips).toEqual([OURS_V4, OURS_V6]);
    expect(sec.domain.status).toBe("active");
    expect(sec.domain.primary).toBe(false);
  });

  test("an active domain routes and passes the TLS gate", async () => {
    for (const host of [primary, primary.toUpperCase(), `${primary}.`, `${primary}:8443`]) {
      const r = await net.fetch(null, "/", { headers: { host } });
      expect(r.status).toBe(200);
      expect(await r.text()).toContain("<p>live</p>");
    }
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary}`)).status).toBe(200);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary.toUpperCase()}`)).status).toBe(200);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${secondary}:443`)).status).toBe(200);
    // Reserved routes answer on the custom domain too, as the same site.
    await net.fetch(s.name, "/__kv/k", { method: "PUT", body: '"v"' });
    expect(await (await net.fetch(null, "/__kv/k", { headers: { host: secondary } })).json()).toBe("v");
  });

  test("/__events accepts pages from the site's active custom domains", async () => {
    for (const origin of [`https://${primary}`, `https://${secondary}`, `http://${s.name}.localhost:${net.port}`]) {
      const ws = await net.events(s.name, { origin });
      ws.close();
    }
    const r = await net.raw(s.name, "GET", "/__events", {
      headers: {
        Origin: `https://${stray}`,
        Upgrade: "websocket",
        Connection: "Upgrade, close",
        "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
        "Sec-WebSocket-Version": "13",
      },
    });
    expect(r.status).toBe(403); // not attached to this site: not this site's page
  });

  test("page loads on other hosts 301 to the primary, keeping path and query", async () => {
    for (const host of [`${s.name}.localhost:${net.port}`, secondary]) {
      for (const method of ["GET", "HEAD"]) {
        const r = await net.fetch(null, "/a/b?x=1&y=2", { method, headers: { host } });
        expect(r.status).toBe(301);
        expect(r.headers.get("location")).toBe(`https://${primary}/a/b?x=1&y=2`);
        expect(await r.text()).toBe("");
        expect(r.headers.getSetCookie()).toEqual([]); // redirected before identity
      }
    }
  });

  test("non-GET/HEAD and reserved /__* routes are never redirected", async () => {
    const host = `${s.name}.localhost:${net.port}`;
    expect((await net.fetch(null, "/", { method: "POST", headers: { host } })).status).toBe(405);
    for (const p of ["/__kv", "/__me", "/__inject.js", "/__fn/x", "/__anything"]) {
      expect((await net.fetch(null, p, { headers: { host } })).status).not.toBe(301);
    }
  });

  test("the apex lists the site under its primary domain (https)", async () => {
    const html = await (await net.fetch(null, "/")).text();
    expect(html).toContain(`<a class="card" href="https://${primary}/">`);
    expect(html).toContain(`<span class="sub">${primary}</span>`);
  });

  test("clearing the primary stops redirects; the domain keeps routing", async () => {
    await ndom(`/${primary}`, "PATCH", { primary: false });
    expect((await net.fetch(s.name, "/")).status).toBe(200);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(200);
    await ndom(`/${secondary}`, "PATCH", { primary: true });
    const r = await net.fetch(s.name, "/");
    expect(r.headers.get("location")).toBe(`https://${secondary}/`);
    await ndom(`/${primary}`, "PATCH", { primary: true });
  });

  test("a domain with a stray address stays pending with the stray IPs reported", async () => {
    const body = await (await ndom("", "POST", { domain: stray })).json();
    expect(body.domain.status).toBe("pending");
    expect(body.check).toEqual({
      ok: false,
      ips: [OURS_V4, STRAY],
      expected: [OURS_V4, OURS_V6],
      error: `points at ${STRAY}, not this server`,
    });
    expect(body.domain.lastCheck.error).toBe(body.check.error);
    expect((await net.fetch(null, "/", { headers: { host: stray } })).status).toBe(404);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${stray}`)).status).toBe(404);
  });

  test("a domain without records stays pending", async () => {
    const body = await (await ndom("", "POST", { domain: empty })).json();
    expect(body.domain.status).toBe("pending");
    expect(body.check).toEqual({ ok: false, ips: [], expected: [OURS_V4, OURS_V6], error: "no A/AAAA records yet" });
  });

  test("removing an active domain stops routing", async () => {
    await ndom(`/${secondary}`, "DELETE");
    const r = await net.fetch(null, "/", { headers: { host: secondary } });
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "unknown host" });
    expect((await net.fetch(null, `/internal/allow_domain?domain=${secondary}`)).status).toBe(404);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(200);
  });

  test("deleting the site stops its domains routing", async () => {
    await net.deleteSite(s.name);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(404);
    expect((await net.fetch(null, `/internal/allow_domain?domain=${primary}`)).status).toBe(404);
  });
});

describe("re-checks across restarts [static DNS]", () => {
  test(
    "an active domain is never demoted; the sweep activates a pending one",
    async () => {
      const dir = realpathSync(mkdtempSync(join(tmpdir(), "sp-conformance-dom-")));
      const live = `${uniq("live")}.example.com`;
      const later = `${uniq("later")}.example.com`;
      const env = (map: Record<string, string[]>, extra: Record<string, string> = {}) => ({
        env: { SINGLEPAGE_PUBLIC_IPS: OURS_V4, SINGLEPAGE_UNSAFE_TEST_DNS: testDns(map), ...extra },
        sitesDir: dir,
      });
      let a: TestServer | undefined;
      let b: TestServer | undefined;
      try {
        a = await startServer(env({ [live]: [OURS_V4], [later]: [STRAY] }));
        const t = await a.createSite("dom-sweep");
        const add = (d: string) => a!.api("POST", `/api/sites/${t.name}/domains`, { token: a!.token, json: { domain: d } });
        expect((await (await add(live)).json()).domain.status).toBe("active");
        expect((await (await add(later)).json()).domain.status).toBe("pending");
        await a.stop();

        // DNS has changed: `live` now points elsewhere, `later` here.
        b = await startServer(env({ [live]: [STRAY], [later]: [OURS_V4] }, { SINGLEPAGE_DOMAIN_SWEEP_MS: "100" }));
        // The index was rebuilt from disk at startup: the active domain routes.
        expect((await b.fetch(null, "/", { headers: { host: live } })).status).toBe(200);
        const v = await (await b.api("POST", `/api/sites/${t.name}/domains/${live}/verify`, { token: b.token })).json();
        expect(v.check.ok).toBe(false);
        expect(v.domain.status).toBe("active"); // a failed check never demotes
        expect(v.domain.lastCheck.error).toBe(`points at ${STRAY}, not this server`);
        expect((await b.fetch(null, "/", { headers: { host: live } })).status).toBe(200);
        // No verify call for `later`: the background sweep activates it.
        const list = async () => (await (await b!.api("GET", `/api/sites/${t.name}/domains`, { token: b!.token })).json()).domains;
        await pollUntil(async () => (await list()).find((d: any) => d.domain === later)?.status === "active", {
          what: "the sweep to activate the pending domain",
        });
        // It now routes to the site (whose primary, `live`, is canonical).
        const r = await b.fetch(null, "/", { headers: { host: later } });
        expect(r.status).toBe(301);
        expect(r.headers.get("location")).toBe(`https://${live}/`);
        expect((await b.fetch(null, "/__inject.js", { headers: { host: later } })).status).toBe(200);
        expect((await b.fetch(null, `/internal/allow_domain?domain=${later}`)).status).toBe(200);
      } finally {
        await a?.stop();
        await b?.stop();
        rmSync(dir, { recursive: true, force: true });
      }
    },
    DNS_TIMEOUT,
  );
});

describe("SINGLEPAGE_PUBLIC_IPS compares parsed addresses [static DNS]", () => {
  let ipsrv: TestServer;
  let s: CreatedSite;
  const v6 = `${uniq("six")}.example.com`;
  const mapped = `${uniq("map")}.example.com`;
  beforeAll(async () => {
    ipsrv = await startServer({
      env: {
        // Non-canonical forms: upper case, explicit zero groups, an IPv4-mapped address.
        SINGLEPAGE_PUBLIC_IPS: " 2001:DB8:0:0::10 , ::ffff:203.0.113.10 ",
        SINGLEPAGE_UNSAFE_TEST_DNS: testDns({ [v6]: [OURS_V6], [mapped]: [OURS_V4] }),
      },
    });
    s = await ipsrv.createSite("dom-ips");
  });
  afterAll(() => ipsrv?.stop());

  test("answers in canonical form match, and are reported canonically", async () => {
    for (const domain of [v6, mapped]) {
      const r = await ipsrv.api("POST", `/api/sites/${s.name}/domains`, { token: ipsrv.token, json: { domain } });
      const body = await expectJson(r, 201);
      expect(body.check.ok).toBe(true);
      expect(body.check.expected).toEqual([OURS_V6, OURS_V4]);
      expect(body.domain.status).toBe("active");
    }
  });

  test("an invalid address stops the server", async () => {
    const cmd = process.env.CONFORMANCE_SERVER_CMD ?? DEFAULT_CMD;
    const proc = Bun.spawn(["sh", "-c", `exec ${cmd}`], {
      cwd: REPO_ROOT,
      env: { ...process.env, PORT: "0", SINGLEPAGE_APP_TOKEN: "t", SINGLEPAGE_PUBLIC_IPS: "203.0.113.10, example.com" },
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(await proc.exited).toBe(1);
    expect((await new Response(proc.stderr as ReadableStream).text()).trim()).toBe(
      'SINGLEPAGE_PUBLIC_IPS="203.0.113.10, example.com" is invalid: expected comma-separated IP addresses',
    );
  });
});
