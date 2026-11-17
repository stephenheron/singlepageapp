import { test, expect, afterAll, beforeEach } from "bun:test";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { SITES_DIR } from "./config.ts";
import {
  checkDomain,
  normalizeDomain,
  primaryDomain,
  resetDomainIndex,
  setResolver,
  siteForDomain,
  sweepPending,
  type Resolver,
} from "./domains.ts";
import { canonicalRedirect, isKnownHost, siteFromHost } from "./sites.ts";

// api.ts exits at import without an admin token, so set it before importing.
const ADMIN = "test-admin-token";
process.env.SINGLEPAGE_APP_TOKEN = ADMIN;
const { handleApi } = await import("./api.ts");

// BASE_DOMAIN is "localhost" in tests; the fake DNS says the server lives at
// 203.0.113.10 (+ an IPv6), and individual tests point domains wherever they like.
const SERVER = ["203.0.113.10", "2001:db8::10"];
let dns: Record<string, string[]> = {};
const fakeDns: Resolver = async (host) => {
  if (host === "localhost") return SERVER;
  if (host === "broken.example") throw new Error("SERVFAIL");
  return dns[host] ?? [];
};
setResolver(fakeDns);
beforeEach(() => {
  dns = {};
});

const created: string[] = [];
afterAll(() => {
  setResolver();
  for (const name of created) rmSync(join(SITES_DIR, name), { recursive: true, force: true });
});

async function call(method: string, path: string, opts: { token?: string; json?: unknown } = {}) {
  const headers: Record<string, string> = {};
  if (opts.token) headers.authorization = `Bearer ${opts.token}`;
  let body: string | undefined;
  if (opts.json !== undefined) {
    headers["content-type"] = "application/json";
    body = JSON.stringify(opts.json);
  }
  const u = new URL(`http://test.local${path}`);
  return handleApi(new Request(u.href, { method, headers, body }), u);
}

async function createSite(base: string): Promise<string> {
  const res = await call("POST", "/api/sites", { token: ADMIN, json: { name: base } });
  expect(res.status).toBe(201);
  const { name } = (await res.json()) as { name: string };
  created.push(name);
  return name;
}

const addDomainApi = (site: string, domain: string, primary?: boolean) =>
  call("POST", `/api/sites/${site}/domains`, { token: ADMIN, json: { domain, primary } });

// --- normalisation -----------------------------------------------------------

test("normalizeDomain canonicalises valid hostnames", () => {
  expect(normalizeDomain("Shop.Example.COM.")).toEqual({ domain: "shop.example.com" });
  expect(normalizeDomain("  example.co.uk ")).toEqual({ domain: "example.co.uk" });
  expect(normalizeDomain("xn--bcher-kva.example")).toEqual({ domain: "xn--bcher-kva.example" });
});

test("normalizeDomain rejects non-hostnames and reserved names", () => {
  for (const bad of [
    "",
    "https://example.com",
    "example.com:8443",
    "example.com/path",
    "203.0.113.10",
    "::1",
    "example",
    "-bad.example.com",
    "bad-.example.com",
    "a..example.com",
    "under_score.example.com",
    "example.123",
    "localhost",
    "mysite.localhost", // BASE_DOMAIN in tests — belongs to subdomain routing
    `${"a".repeat(64)}.example.com`,
  ]) {
    expect("error" in normalizeDomain(bad)).toBe(true);
  }
});

// --- DNS check ---------------------------------------------------------------

test("checkDomain passes only when every address is the server's", async () => {
  dns["ok.example"] = ["203.0.113.10"];
  dns["both.example"] = ["203.0.113.10", "2001:db8::10"];
  dns["stray.example"] = ["203.0.113.10", "2001:db8::99"]; // leftover AAAA elsewhere
  dns["elsewhere.example"] = ["198.51.100.7"];

  expect((await checkDomain("ok.example")).ok).toBe(true);
  expect((await checkDomain("both.example")).ok).toBe(true);

  const stray = await checkDomain("stray.example");
  expect(stray.ok).toBe(false);
  expect(stray.error).toContain("2001:db8::99");

  expect((await checkDomain("elsewhere.example")).ok).toBe(false);
  expect((await checkDomain("nothing.example")).error).toBe("no A/AAAA records yet");
  expect((await checkDomain("broken.example")).error).toContain("SERVFAIL");
});

test("SINGLEPAGE_PUBLIC_IPS overrides the BASE_DOMAIN lookup", async () => {
  process.env.SINGLEPAGE_PUBLIC_IPS = "198.51.100.7, 198.51.100.8";
  try {
    dns["moved.example"] = ["198.51.100.8"];
    const check = await checkDomain("moved.example");
    expect(check.ok).toBe(true);
    expect(check.expected).toEqual(["198.51.100.7", "198.51.100.8"]);
  } finally {
    delete process.env.SINGLEPAGE_PUBLIC_IPS;
  }
});

// --- lifecycle via the API -----------------------------------------------------

test("domain management requires the admin token", async () => {
  const site = await createSite("dom-auth");
  expect((await call("GET", `/api/sites/${site}/domains`)).status).toBe(401);
  expect(
    (await call("POST", `/api/sites/${site}/domains`, { token: "nope", json: { domain: "a.example" } }))
      .status,
  ).toBe(401);
  expect((await call("GET", `/api/sites/no-such-site/domains`, { token: ADMIN })).status).toBe(404);
  expect((await addDomainApi(site, "https://bad.example/")).status).toBe(400);
});

test("a domain stays pending (unrouted, no TLS) until DNS points here, then activates", async () => {
  const site = await createSite("dom-life");

  // DNS not set up yet: attached but pending.
  const res = await addDomainApi(site, "Life.Example");
  expect(res.status).toBe(201);
  const added = (await res.json()) as { domain: { domain: string; status: string; primary: boolean } };
  expect(added.domain).toMatchObject({ domain: "life.example", status: "pending", primary: true });

  expect(siteFromHost("life.example")).toBeNull();
  expect(isKnownHost("life.example")).toBe(false); // Caddy won't attempt a cert
  expect(primaryDomain(site)).toBeNull(); // no redirects while pending

  // DNS arrives: explicit verify activates it.
  dns["life.example"] = ["203.0.113.10"];
  const v = await call("POST", `/api/sites/${site}/domains/life.example/verify`, { token: ADMIN });
  expect(v.status).toBe(200);
  expect(((await v.json()) as { domain: { status: string } }).domain.status).toBe("active");

  expect(siteFromHost("life.example")).toBe(site);
  expect(siteFromHost("LIFE.example.:443")).toBe(site); // case, FQDN dot, port
  expect(isKnownHost("life.example")).toBe(true);
  expect(primaryDomain(site)).toBe("life.example");

  // Survives a restart: the index is rebuilt from the meta table.
  resetDomainIndex();
  expect(siteFromHost("life.example")).toBe(site);

  // A later DNS blip doesn't demote an active domain.
  dns["life.example"] = [];
  await call("POST", `/api/sites/${site}/domains/life.example/verify`, { token: ADMIN });
  expect(siteFromHost("life.example")).toBe(site);

  // Remove: stops routing and stops passing the TLS gate.
  const del = await call("DELETE", `/api/sites/${site}/domains/life.example`, { token: ADMIN });
  expect(del.status).toBe(200);
  expect(siteFromHost("life.example")).toBeNull();
  expect(isKnownHost("life.example")).toBe(false);
  expect((await call("DELETE", `/api/sites/${site}/domains/life.example`, { token: ADMIN })).status).toBe(
    404,
  );
});

test("add activates immediately when DNS is already in place", async () => {
  const site = await createSite("dom-ready");
  dns["ready.example"] = ["2001:db8::10"];
  const res = await addDomainApi(site, "ready.example");
  const body = (await res.json()) as { domain: { status: string }; check: { ok: boolean } };
  expect(body.check.ok).toBe(true);
  expect(body.domain.status).toBe("active");
  expect(siteFromHost("ready.example")).toBe(site);
});

test("a domain can belong to only one site", async () => {
  const a = await createSite("dom-owner-a");
  const b = await createSite("dom-owner-b");
  expect((await addDomainApi(a, "taken.example")).status).toBe(201);
  const res = await addDomainApi(b, "taken.example");
  expect(res.status).toBe(409);
  // Re-adding to the same site is fine (idempotent).
  expect((await addDomainApi(a, "taken.example")).status).toBe(201);
  const list = (await (await call("GET", `/api/sites/${a}/domains`, { token: ADMIN })).json()) as {
    domains: unknown[];
  };
  expect(list.domains).toHaveLength(1);
});

test("the background sweep activates pending domains", async () => {
  const site = await createSite("dom-sweep");
  await addDomainApi(site, "sweep.example");
  expect(siteFromHost("sweep.example")).toBeNull();
  dns["sweep.example"] = ["203.0.113.10"];
  await sweepPending();
  expect(siteFromHost("sweep.example")).toBe(site);
});

// --- primary + canonical redirect ---------------------------------------------

test("first domain is primary by default; primary can be moved or cleared", async () => {
  const site = await createSite("dom-primary");
  dns["p1.example"] = ["203.0.113.10"];
  dns["www.p1.example"] = ["203.0.113.10"];

  await addDomainApi(site, "p1.example");
  const www = (await (await addDomainApi(site, "www.p1.example")).json()) as {
    domain: { primary: boolean };
  };
  expect(www.domain.primary).toBe(false); // site already had a primary
  expect(primaryDomain(site)).toBe("p1.example");

  await call("PATCH", `/api/sites/${site}/domains/www.p1.example`, { token: ADMIN, json: { primary: true } });
  expect(primaryDomain(site)).toBe("www.p1.example");

  // primary:false on a non-primary domain is a no-op...
  await call("PATCH", `/api/sites/${site}/domains/p1.example`, { token: ADMIN, json: { primary: false } });
  expect(primaryDomain(site)).toBe("www.p1.example");
  // ...and on the primary clears it.
  await call("PATCH", `/api/sites/${site}/domains/www.p1.example`, {
    token: ADMIN,
    json: { primary: false },
  });
  expect(primaryDomain(site)).toBeNull();

  // --no-primary on add never claims primary.
  await call("DELETE", `/api/sites/${site}/domains/p1.example`, { token: ADMIN });
  await addDomainApi(site, "p1.example", false);
  expect(primaryDomain(site)).toBeNull();
});

test("page loads on other hosts redirect to the primary domain; reserved routes don't", async () => {
  const site = await createSite("dom-redirect");
  dns["canon.example"] = ["203.0.113.10"];
  dns["www.canon.example"] = ["203.0.113.10"];
  await addDomainApi(site, "canon.example");
  await addDomainApi(site, "www.canon.example");

  const req = (host: string, path: string, method = "GET") => {
    const u = new URL(`http://${host}${path}`);
    return canonicalRedirect(new Request(u.href, { method, headers: { host } }), u, site);
  };

  const fromSub = req(`${site}.localhost:3000`, "/about?x=1");
  expect(fromSub?.status).toBe(301);
  expect(fromSub?.headers.get("location")).toBe("https://canon.example/about?x=1");

  expect(req("www.canon.example", "/")?.headers.get("location")).toBe("https://canon.example/");
  expect(req("canon.example", "/")).toBeNull(); // already canonical
  expect(req(`${site}.localhost`, "/__fn/hello")).toBeNull();
  expect(req(`${site}.localhost`, "/__events")).toBeNull();
  expect(req(`${site}.localhost`, "/__kv/count", "PUT")).toBeNull();
  expect(req(`${site}.localhost`, "/form", "POST")).toBeNull();
});

// --- site deletion -------------------------------------------------------------

test("deleting a site releases its domains", async () => {
  const site = await createSite("dom-delete");
  dns["gone.example"] = ["203.0.113.10"];
  await addDomainApi(site, "gone.example");
  expect(siteForDomain("gone.example")).toBe(site);

  expect((await call("DELETE", `/api/sites/${site}`, { token: ADMIN })).status).toBe(200);
  expect(siteForDomain("gone.example")).toBeNull();
  expect(isKnownHost("gone.example")).toBe(false);

  // ...so another site can now claim it.
  const other = await createSite("dom-delete-next");
  expect((await addDomainApi(other, "gone.example")).status).toBe(201);
});
