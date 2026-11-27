// Private sites: `"access": "link"` in live's singlepage.json puts the live
// site behind a link (cookie or bearer token), the same way a preview is.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startServer, uniq, CookieJar, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

async function createPrivate(server = srv, access: unknown = "link"): Promise<CreatedSite> {
  const r = await server.api("POST", "/api/sites", { token: server.token, json: { name: uniq("priv"), access } });
  if (r.status !== 201) throw new Error(`create: ${r.status} ${await r.text()}`);
  return (await r.json()) as CreatedSite;
}

async function link(site: CreatedSite, rotate = false, server = srv): Promise<URL> {
  const r = await server.api("POST", `/api/sites/${site.name}/access/link`, {
    token: site.deployKey,
    ...(rotate ? { json: { rotate: true } } : {}),
  });
  if (r.status !== 200) throw new Error(`link: ${r.status} ${await r.text()}`);
  return new URL(((await r.json()) as { url: string }).url);
}

/** Open the site's link and keep its cookie. */
async function signIn(site: CreatedSite, jar = new CookieJar()): Promise<CookieJar> {
  const url = await link(site);
  const r = await srv.fetch(site.name, `${url.pathname}${url.search}`, { jar });
  expect(r.status).toBe(303);
  return jar;
}

async function mode(site: CreatedSite): Promise<string> {
  const r = await srv.api("GET", `/api/sites/${site.name}/access`, { token: site.deployKey });
  expect(r.status).toBe(200);
  return ((await r.json()) as { mode: string }).mode;
}

const setAccess = (site: CreatedSite, access: unknown, slot = "") =>
  srv.api("PUT", `/api/sites/${site.name}/files?path=singlepage.json${slot}`, {
    token: site.deployKey,
    body: JSON.stringify({ access }),
  });

describe("public sites", () => {
  test("are the default: served, indexable and listed", async () => {
    const site = await srv.createSite();
    const r = await srv.fetch(site.name, "/");
    expect(r.status).toBe(200);
    expect(r.headers.get("x-robots-tag")).toBeNull();
    expect(await mode(site)).toBe("public");
    expect(await (await srv.fetch(null, "/")).text()).toContain(site.name);
  });

  test("have no link", async () => {
    const site = await srv.createSite();
    const r = await srv.api("POST", `/api/sites/${site.name}/access/link`, { token: site.deployKey });
    expect(r.status).toBe(409);
  });
});

describe("the access gate", () => {
  test("a site created private refuses everything without the cookie", async () => {
    const site = await createPrivate();
    expect(await mode(site)).toBe("link");
    for (const path of ["/", "/index.html", "/__kv/x", "/__fn/x", "/__me", "/__inject.js", "/__events"]) {
      const r = await srv.fetch(site.name, path);
      expect(r.status).toBe(401);
      expect(r.headers.get("x-robots-tag")).toBe("noindex");
      expect(r.headers.get("cache-control")).toBe("no-store");
      expect(r.headers.get("content-type")).toBe("application/json");
      expect(await r.text()).not.toContain("New site created by");
    }
  });

  test("a browser gets a page that says nothing about the site", async () => {
    const site = await createPrivate();
    const r = await srv.fetch(site.name, "/", { headers: { accept: "text/html,*/*" } });
    expect(r.status).toBe(401);
    expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
    const body = await r.text();
    expect(body).toContain("This site is private");
    expect(body).not.toContain(site.name);
  });

  test("a private site isn't on the apex page", async () => {
    const site = await createPrivate();
    expect(await (await srv.fetch(null, "/")).text()).not.toContain(site.name);
  });

  test("the link sets a cookie, redirects without the token, then serves", async () => {
    const site = await createPrivate();
    const url = await link(site);
    expect(url.host).toBe(`${site.name}.localhost:${srv.port}`);
    const jar = new CookieJar();
    const r = await srv.fetch(site.name, `/a/b?x=1&${url.search.slice(1)}`, { jar });
    expect(r.status).toBe(303);
    expect(r.headers.get("location")).toBe("/a/b?x=1");
    const set = r.headers.getSetCookie()[0]!;
    expect(set).toMatch(/^sp_access=/);
    expect(set).toContain("HttpOnly");
    expect(set).toContain("SameSite=Lax");

    const page = await srv.fetch(site.name, "/", { jar });
    expect(page.status).toBe(200);
    expect(await page.text()).toContain("New site created by");
    expect(page.headers.get("x-robots-tag")).toBe("noindex");
    expect(page.headers.get("cache-control")).toBe("private, no-cache");
    expect((await srv.fetch(site.name, "/__kv/x", { jar })).status).toBe(404);
  });

  test("a bearer token gets in; a wrong one doesn't", async () => {
    const site = await createPrivate();
    const token = (await link(site)).searchParams.get("__access")!;
    const ok = await srv.fetch(site.name, "/", { headers: { authorization: `Bearer ${token}` } });
    expect(ok.status).toBe(200);
    const bad = await srv.fetch(site.name, "/", { headers: { authorization: `Bearer ${token}x` } });
    expect(bad.status).toBe(401);
    expect((await srv.fetch(site.name, `/?__access=${token}x`)).status).toBe(401);
  });

  test("the event socket opens only with the cookie", async () => {
    const site = await createPrivate();
    await expect(srv.events(site.name)).rejects.toThrow();
    const jar = await signIn(site);
    const ws = await srv.events(site.name, { cookie: jar.header() });
    ws.close();
  });

  test("functions answer behind the gate, and their cache headers become private", async () => {
    const site = await createPrivate();
    await srv.upload(
      site.name,
      site.deployKey,
      "server/hi.js",
      `export default () => new Response("hi", { headers: { "cache-control": "public, max-age=60" } });`,
    );
    expect((await srv.fn(site.name, "/hi")).status).toBe(401);
    const jar = await signIn(site);
    const r = await srv.fn(site.name, "/hi", { jar });
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("hi");
    expect(r.headers.get("cache-control")).toBe("private, max-age=60");
  });

  test("rotating kills earlier links and cookies", async () => {
    const site = await createPrivate();
    const old = await link(site);
    const jar = await signIn(site);
    const fresh = await link(site, true);
    expect(fresh.search).not.toBe(old.search);
    expect((await srv.fetch(site.name, "/", { jar })).status).toBe(401);
    expect((await srv.fetch(site.name, `/${old.search}`)).status).toBe(401);
    expect((await srv.fetch(site.name, `/${fresh.search}`)).status).toBe(303);
  });

  test("preview and live links don't open each other", async () => {
    const site = await createPrivate();
    await srv.api("PUT", `/api/sites/${site.name}/files?path=public/index.html&slot=preview`, {
      token: site.deployKey,
      body: "<p>draft</p>",
    });
    const liveToken = (await link(site)).searchParams.get("__access")!;
    const previewUrl = new URL(
      ((await (await srv.api("POST", `/api/sites/${site.name}/preview/link`, { token: site.deployKey })).json()) as {
        url: string;
      }).url,
    );
    const previewToken = previewUrl.searchParams.get("__preview")!;
    expect((await srv.fetch(site.name, `/?__access=${previewToken}`)).status).toBe(401);
    expect((await srv.fetch(`preview--${site.name}`, `/?__preview=${liveToken}`)).status).toBe(401);
    // The live cookie isn't a preview cookie either.
    const jar = await signIn(site);
    expect((await srv.fetch(`preview--${site.name}`, "/", { jar })).status).toBe(401);
  });

  test("another site's key can't read the mode or mint a link", async () => {
    const [a, b] = [await createPrivate(), await srv.createSite()];
    expect((await srv.api("GET", `/api/sites/${a.name}/access`, { token: b.deployKey })).status).toBe(401);
    expect((await srv.api("POST", `/api/sites/${a.name}/access/link`, { token: b.deployKey })).status).toBe(401);
  });
});

describe("the access setting", () => {
  test("creation rejects an unknown mode", async () => {
    for (const access of ["secret", true, { mode: "link" }]) {
      const r = await srv.api("POST", "/api/sites", { token: srv.token, json: { name: uniq("bad"), access } });
      expect(r.status).toBe(400);
    }
    expect((await createPrivate(srv, "public")).name).toBeTruthy();
  });

  test("a live singlepage.json upload switches it both ways", async () => {
    const site = await srv.createSite();
    expect((await setAccess(site, "link")).status).toBe(200);
    expect((await srv.fetch(site.name, "/")).status).toBe(401);
    expect(await mode(site)).toBe("link");
    expect((await setAccess(site, "public")).status).toBe(200);
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
    // Deleting the file makes it public too.
    await setAccess(site, "link");
    await srv.deleteFile(site.name, site.deployKey, "singlepage.json");
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
  });

  test("an unknown value is a 400, on live and preview", async () => {
    const site = await srv.createSite();
    for (const slot of ["", "&slot=preview"]) {
      const r = await setAccess(site, "Link", slot);
      expect(r.status).toBe(400);
      expect(((await r.json()) as { error: string }).error).toContain("'access'");
    }
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
  });

  test("a config that isn't JSON makes the site private (fails closed)", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, "singlepage.json", "{ not json");
    expect((await srv.fetch(site.name, "/")).status).toBe(401);
  });

  test("a preview's own setting never opens or closes live", async () => {
    const site = await srv.createSite();
    expect((await setAccess(site, "link", "&slot=preview")).status).toBe(200);
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
  });

  test("going private again rotates the link", async () => {
    const site = await createPrivate();
    const jar = await signIn(site);
    const old = await link(site);
    await setAccess(site, "public");
    await setAccess(site, "link");
    expect((await srv.fetch(site.name, "/", { jar })).status).toBe(401);
    expect((await srv.fetch(site.name, `/${old.search}`)).status).toBe(401);
  });
});

describe("promote and rollback", () => {
  const call = (site: CreatedSite, path: string, json: unknown = {}) =>
    srv.api("POST", `/api/sites/${site.name}/${path}`, { token: site.deployKey, json });

  test("ship the setting, and report it before and after", async () => {
    const site = await srv.createSite();
    expect((await setAccess(site, "link", "&slot=preview")).status).toBe(200);

    const dry = await (await call(site, "promote", { dryRun: true })).json();
    expect(dry.access).toEqual({ before: "public", after: "link" });
    expect((await srv.fetch(site.name, "/")).status).toBe(200);

    const promoted = await (await call(site, "promote")).json();
    expect(promoted.access).toEqual({ before: "public", after: "link" });
    expect((await srv.fetch(site.name, "/")).status).toBe(401);
    expect(await (await srv.fetch(null, "/")).text()).not.toContain(site.name);

    const dryBack = await (await call(site, "rollback", { dryRun: true })).json();
    expect(dryBack.access).toEqual({ before: "link", after: "public" });
    const back = await (await call(site, "rollback")).json();
    expect(back.access).toEqual({ before: "link", after: "public" });
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
  });

  test("a site created private stays private when rolled all the way back", async () => {
    const site = await createPrivate();
    await srv.api("PUT", `/api/sites/${site.name}/files?path=public/index.html&slot=preview`, {
      token: site.deployKey,
      body: "<p>v2</p>",
    });
    await srv.api("PUT", `/api/sites/${site.name}/files?path=singlepage.json&slot=preview`, {
      token: site.deployKey,
      body: JSON.stringify({ access: "link" }),
    });
    await call(site, "promote");
    const back = await (await call(site, "rollback", { to: 1 })).json();
    expect(back.access).toEqual({ before: "link", after: "link" });
    expect((await srv.fetch(site.name, "/")).status).toBe(401);
  });

  test("rolling back doesn't bring back a rotated link", async () => {
    const site = await createPrivate();
    await srv.api("PUT", `/api/sites/${site.name}/files?path=singlepage.json&slot=preview`, {
      token: site.deployKey,
      body: JSON.stringify({ access: "link" }),
    });
    await call(site, "promote");
    const jar = await signIn(site);
    await link(site, true);
    await call(site, "rollback");
    expect((await srv.fetch(site.name, "/", { jar })).status).toBe(401);
  });
});

test("the mode survives a restart", async () => {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), "sp-access-")));
  const own = await startServer({ sitesDir: dir });
  try {
    const site = await createPrivate(own);
    await own.restart();
    expect((await own.fetch(site.name, "/")).status).toBe(401);
    const url = await link(site, false, own);
    expect((await own.fetch(site.name, `/${url.search}`)).status).toBe(303);
  } finally {
    await own.stop();
    rmSync(dir, { recursive: true, force: true });
  }
});

describe("custom domains [static DNS]", () => {
  const OURS = "203.0.113.10";
  const primary = `${uniq("p")}.example.com`;
  let net: TestServer;
  let site: CreatedSite;
  beforeAll(async () => {
    net = await startServer({
      env: { SINGLEPAGE_PUBLIC_IPS: OURS, SINGLEPAGE_UNSAFE_TEST_DNS: `${primary}=${OURS}` },
    });
    site = await createPrivate(net);
    const r = await net.api("POST", `/api/sites/${site.name}/domains`, { token: net.token, json: { domain: primary } });
    expect(((await r.json()) as any).domain.status).toBe("active");
  });
  afterAll(() => net?.stop());

  test("the link is on the primary domain, and the subdomain forwards the token there", async () => {
    const url = await link(site, false, net);
    expect(url.origin).toBe(`https://${primary}`);
    const onSub = await net.fetch(site.name, `/x${url.search}`);
    expect(onSub.status).toBe(301);
    expect(onSub.headers.get("location")).toBe(`https://${primary}/x${url.search}`);
    expect(onSub.headers.getSetCookie()).toEqual([]);

    const jar = new CookieJar();
    const onPrimary = await net.fetch(null, `/x${url.search}`, { headers: { host: primary }, jar });
    expect(onPrimary.status).toBe(303);
    expect(onPrimary.headers.get("location")).toBe("/x");
    expect((await net.fetch(null, "/", { headers: { host: primary, cookie: jar.header() } })).status).toBe(200);
    expect((await net.fetch(null, "/", { headers: { host: primary } })).status).toBe(401);
  });
});
