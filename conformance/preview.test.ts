// Preview slots: preview--<name> hosts, slot=preview uploads, the access
// gate, the shared .env, and preview delete / reset.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { existsSync } from "node:fs";
import { startServer, uniq, CookieJar, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

const previewOf = (name: string) => `preview--${name}`;

function putPreview(site: CreatedSite, relpath: string, body: BodyInit, slot = "preview"): Promise<Response> {
  return srv.api("PUT", `/api/sites/${site.name}/files?path=${encodeURIComponent(relpath)}&slot=${slot}`, {
    token: site.deployKey,
    body,
  });
}

async function uploadPreview(site: CreatedSite, relpath: string, body: BodyInit): Promise<void> {
  const r = await putPreview(site, relpath, body);
  if (r.status !== 200) throw new Error(`preview upload ${relpath}: ${r.status} ${await r.text()}`);
}

async function link(site: CreatedSite, rotate = false): Promise<string> {
  const r = await srv.api("POST", `/api/sites/${site.name}/preview/link`, {
    token: site.deployKey,
    ...(rotate ? { json: { rotate: true } } : {}),
  });
  expect(r.status).toBe(200);
  const { url } = (await r.json()) as { url: string };
  return url;
}

/** Open the preview link and keep its cookie. */
async function signIn(site: CreatedSite, jar = new CookieJar()): Promise<CookieJar> {
  const url = new URL(await link(site));
  const r = await srv.fetch(previewOf(site.name), `${url.pathname}${url.search}`, { jar });
  expect(r.status).toBe(303);
  return jar;
}

describe("preview uploads", () => {
  test("slot=preview writes under preview/ and leaves live alone", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "<p>preview</p>");
    expect(existsSync(srv.sitePath(site.name, "preview", "public", "index.html"))).toBe(true);
    const live = await srv.fetch(site.name, "/");
    expect(await live.text()).toContain("New site created by");
    expect(live.headers.get("x-robots-tag")).toBeNull();
  });

  test("a preview host is unknown until the first preview upload", async () => {
    const site = await srv.createSite();
    expect((await srv.fetch(previewOf(site.name), "/")).status).toBe(404);
    const r = await srv.fetch(null, `/internal/allow_domain?domain=${previewOf(site.name)}.localhost`);
    expect(r.status).toBe(404);
    await uploadPreview(site, "public/index.html", "x");
    const ok = await srv.fetch(null, `/internal/allow_domain?domain=${previewOf(site.name)}.localhost`);
    expect(ok.status).toBe(200);
  });

  test(".env can't go to the preview, and slot must be live or preview", async () => {
    const site = await srv.createSite();
    const env = await putPreview(site, ".env", "A=1\n");
    expect(env.status).toBe(400);
    expect(((await env.json()) as { error: string }).error).toContain("shared by the site and its preview");
    expect((await putPreview(site, "public/a.txt", "x", "staging")).status).toBe(400);
    expect((await putPreview(site, "public/a.txt", "x", "live")).status).toBe(200);
    expect(await (await srv.fetch(site.name, "/a.txt")).text()).toBe("x");
  });

  test("another site's key can't write a preview", async () => {
    const [a, b] = [await srv.createSite(), await srv.createSite()];
    const r = await srv.api("PUT", `/api/sites/${a.name}/files?path=public/x&slot=preview`, {
      token: b.deployKey,
      body: "x",
    });
    expect(r.status).toBe(401);
    expect(existsSync(srv.sitePath(a.name, "preview"))).toBe(false);
  });

  test("preview keys are never site names in the API", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const r = await srv.api("PUT", `/api/sites/${previewOf(site.name)}/files?path=public/x`, {
      token: site.deployKey,
      body: "x",
    });
    expect(r.status).toBe(404);
    const del = await srv.api("DELETE", `/api/sites/${previewOf(site.name)}`, { token: srv.token });
    expect(del.status).toBe(400);
    expect(existsSync(srv.sitePath(site.name, "preview"))).toBe(true);
  });

  test("new site names fit a preview label", async () => {
    const site = await srv.createSite("a".repeat(70));
    expect(site.name.length).toBe(54);
    expect(previewOf(site.name).length).toBe(63);
  });
});

describe("the preview gate", () => {
  test("without the cookie a preview is 401 and noindex", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "<p>secret draft</p>");
    for (const path of ["/", "/index.html", "/__kv/x", "/__fn/x", "/__me"]) {
      const r = await srv.fetch(previewOf(site.name), path);
      expect(r.status).toBe(401);
      expect(r.headers.get("x-robots-tag")).toBe("noindex");
      expect(await r.text()).not.toContain("secret draft");
    }
  });

  test("the link sets a cookie, redirects without the token, then serves", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "<p>draft</p>");
    const url = new URL(await link(site));
    expect(url.host).toBe(`${previewOf(site.name)}.localhost:${srv.port}`);
    const token = url.searchParams.get("__preview")!;
    const jar = new CookieJar();
    const r = await srv.fetch(previewOf(site.name), `/index.html?a=1&__preview=${token}`, { jar });
    expect(r.status).toBe(303);
    expect(r.headers.get("location")).toBe("/index.html?a=1");
    expect(r.headers.get("x-robots-tag")).toBe("noindex");
    const cookie = r.headers.getSetCookie().find((c) => c.startsWith("sp_preview="))!;
    expect(cookie).toContain("HttpOnly");
    expect(cookie).toContain("SameSite=Lax");
    expect(cookie).not.toContain("Domain");
    const page = await srv.fetch(previewOf(site.name), "/", { jar });
    expect(page.status).toBe(200);
    expect(page.headers.get("x-robots-tag")).toBe("noindex");
    expect(await page.text()).toContain("<p>draft</p>");
  });

  test("a wrong token, or another site's, is refused", async () => {
    const [a, b] = [await srv.createSite(), await srv.createSite()];
    await uploadPreview(a, "public/index.html", "a");
    await uploadPreview(b, "public/index.html", "b");
    expect((await srv.fetch(previewOf(a.name), "/?__preview=nope")).status).toBe(401);
    const jarB = await signIn(b);
    const cookie = jarB.header();
    expect((await srv.fetch(previewOf(a.name), "/", { headers: { cookie } })).status).toBe(401);
    const bToken = new URL(await link(b)).searchParams.get("__preview")!;
    expect((await srv.fetch(previewOf(a.name), `/?__preview=${bToken}`)).status).toBe(401);
  });

  test("rotating the link invalidates earlier cookies", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const before = await link(site);
    const jar = await signIn(site);
    expect((await srv.fetch(previewOf(site.name), "/", { jar })).status).toBe(200);
    const fresh = await link(site, true);
    expect(fresh).not.toBe(before);
    expect(await link(site)).toBe(fresh);
    expect((await srv.fetch(previewOf(site.name), "/", { jar })).status).toBe(401);
    await signIn(site, jar);
    expect((await srv.fetch(previewOf(site.name), "/", { jar })).status).toBe(200);
  });

  test("a duplicated cookie counts as none", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const jar = await signIn(site);
    const one = jar.header();
    expect((await srv.fetch(previewOf(site.name), "/", { headers: { cookie: `${one}; ${one}` } })).status).toBe(401);
  });
});

describe("preview runtime", () => {
  test("KV is separate from live", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const jar = await signIn(site);
    const put = await srv.fetch(previewOf(site.name), "/__kv/k", { method: "PUT", body: "1", jar });
    expect(put.status).toBe(200);
    expect(await (await srv.fetch(previewOf(site.name), "/__kv/k", { jar })).text()).toBe("1");
    expect((await srv.fetch(site.name, "/__kv/k")).status).toBe(404);
    expect(existsSync(srv.sitePath(site.name, "preview", "data", "kv.sqlite"))).toBe(true);
  });

  test("the preview reads the site's .env and is flagged", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, ".env", "SECRET=s3\nSINGLEPAGE_PREVIEW=forged\n");
    const fn = `export default (req, ctx) => ctx.json({ s: ctx.env.SECRET ?? null, p: ctx.env.SINGLEPAGE_PREVIEW ?? null });`;
    await srv.upload(site.name, site.deployKey, "server/env.js", fn);
    await uploadPreview(site, "server/env.js", fn);
    expect(await (await srv.fn(site.name, "/env")).json()).toEqual({ s: "s3", p: null });
    const jar = await signIn(site);
    expect(await (await srv.fn(previewOf(site.name), "/env", { jar })).json()).toEqual({ s: "s3", p: "1" });
  });

  test("live code can't import from the preview", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "server/lib.js", `export const x = "preview code";`);
    await srv.upload(site.name, site.deployKey, "server/peek.js", `import { x } from "../preview/server/lib.js"; export default () => x;`);
    const r = await srv.fn(site.name, "/peek");
    expect(r.status).toBe(500);
    expect(await r.text()).not.toContain("preview code");
  });

  test("preview tabs reload on preview uploads only", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const jar = await signIn(site);
    const preview = await srv.events(previewOf(site.name), { cookie: jar.header() });
    const live = await srv.events(site.name);
    await uploadPreview(site, "public/app.js", "1");
    await preview.next((f) => f.type === "change" && f.data === "/app.js");
    await srv.upload(site.name, site.deployKey, "public/live.js", "1");
    await live.next((f) => f.type === "change" && f.data === "/live.js");
    expect(preview.frames.some((f) => f.data === "/live.js")).toBe(false);
    expect(live.frames.some((f) => f.data === "/app.js")).toBe(false);
  });
});

describe("preview delete and reset", () => {
  test("DELETE removes the preview, not the site", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const r = await srv.api("DELETE", `/api/sites/${site.name}/preview`, { token: site.deployKey });
    expect(r.status).toBe(200);
    expect(await r.json()).toEqual({ ok: true, deleted: true });
    expect(existsSync(srv.sitePath(site.name, "preview"))).toBe(false);
    expect((await srv.fetch(previewOf(site.name), "/")).status).toBe(404);
    expect((await srv.fetch(site.name, "/")).status).toBe(200);
  });

  test("reset --from-live copies live's code, KV and SQL database, not its .env", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, ".env", "A=1\n");
    await srv.upload(site.name, site.deployKey, "public/index.html", "<p>live page</p>");
    await srv.upload(
      site.name,
      site.deployKey,
      "server/sql.js",
      `export default (req, ctx) => {
        ctx.sql.exec("CREATE TABLE IF NOT EXISTS t (v TEXT)");
        if (req.body) ctx.sql.run("INSERT INTO t VALUES (?)", req.body);
        return ctx.sql.all("SELECT v FROM t").map((r) => r.v);
      };`,
    );
    expect(await (await srv.fn(site.name, "/sql", { method: "POST", body: "live" })).json()).toEqual(["live"]);
    expect((await srv.fetch(site.name, "/__kv/k", { method: "PUT", body: '"live"' })).status).toBe(200);
    await uploadPreview(site, "public/old.html", "stale");
    const r = await srv.api("POST", `/api/sites/${site.name}/preview/reset`, {
      token: site.deployKey,
      json: { fromLive: true },
    });
    expect(r.status).toBe(200);
    expect(await r.json()).toEqual({ ok: true, fromLive: true });
    expect(existsSync(srv.sitePath(site.name, "preview", "public", "old.html"))).toBe(false);
    expect(existsSync(srv.sitePath(site.name, "preview", ".env"))).toBe(false);
    const jar = await signIn(site);
    expect(await (await srv.fetch(previewOf(site.name), "/", { jar })).text()).toContain("<p>live page</p>");
    expect(await (await srv.fetch(previewOf(site.name), "/__kv/k", { jar })).text()).toBe('"live"');
    // The copy is independent of live.
    await srv.fetch(previewOf(site.name), "/__kv/k", { method: "PUT", body: '"preview"', jar });
    expect(await (await srv.fetch(site.name, "/__kv/k")).text()).toBe('"live"');
    expect(await (await srv.fn(previewOf(site.name), "/sql", { method: "POST", body: "preview", jar })).json()).toEqual([
      "live",
      "preview",
    ]);
    expect(await (await srv.fn(site.name, "/sql")).json()).toEqual(["live"]);
  });

  test("reset without fromLive leaves an empty preview", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    const r = await srv.api("POST", `/api/sites/${site.name}/preview/reset`, { token: site.deployKey });
    expect(await r.json()).toEqual({ ok: true, fromLive: false });
    expect(existsSync(srv.sitePath(site.name, "preview"))).toBe(true);
    expect(existsSync(srv.sitePath(site.name, "preview", "public"))).toBe(false);
  });

  test("deleting the site removes its preview", async () => {
    const site = await srv.createSite();
    await uploadPreview(site, "public/index.html", "x");
    expect((await srv.deleteSite(site.name)).status).toBe(200);
    expect(existsSync(srv.sitePath(site.name))).toBe(false);
    expect((await srv.fetch(previewOf(site.name), "/")).status).toBe(404);
  });

  test("preview routes take the deploy key", async () => {
    const site = await srv.createSite();
    for (const [method, path] of [
      ["DELETE", "preview"],
      ["POST", "preview/reset"],
      ["POST", "preview/link"],
    ] as const) {
      expect((await srv.api(method, `/api/sites/${site.name}/${path}`, { token: srv.token })).status).toBe(401);
      expect((await srv.api(method, `/api/sites/${uniq("missing")}/${path}`, { token: site.deployKey })).status).toBe(404);
    }
  });
});
