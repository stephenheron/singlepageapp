// Host routing, /up, the apex page, unknown hosts/sites, and the TLS ask gate.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, perTarget, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

describe("apex page", () => {
  // Runs first, before any site exists in this instance's fresh sites dir.
  test("with no sites shows the empty state", async () => {
    const r = await srv.fetch(null, "/");
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
    expect(r.headers.getSetCookie()).toEqual([]); // apex mints no identity
    const html = await r.text();
    expect(html.startsWith("<!doctype html>")).toBe(true);
    expect(html).toContain("<title>Sites</title>");
    expect(html).toContain(`<p class="empty">No sites found in <code>./sites</code> yet.</p>`);
    expect(html).not.toContain(`class="card"`);
    expect(html).not.toContain("/__inject.js"); // apex is not a site page
  });

  test("lists sites with title, host and a link built from the request origin", async () => {
    const a = await srv.createSite("apex-listed");
    await srv.upload(a.name, a.deployKey, "public/index.html", "<title> My \"Fancy\" & Site </title><body>x</body>");
    const b = await srv.createSite("apex-untitled");
    await srv.upload(b.name, b.deployKey, "public/index.html", "<body>no title</body>");

    const html = await (await srv.fetch(null, "/")).text();
    expect(html).toContain(`<a class="card" href="http://${a.name}.localhost:${srv.port}/">`);
    expect(html).toContain(`<span class="title">My &quot;Fancy&quot; &amp; Site</span>`); // trimmed, HTML-escaped
    expect(html).toContain(`<span class="sub">${a.name}.localhost</span>`);
    expect(html).toContain(`<span class="title">${b.name}</span>`); // falls back to the name
    // QUIRK: the title attribute is the server's toLocaleString() of the deploy
    // time (locale/timezone dependent), so only the relative text is pinned.
    expect(html).toMatch(/<span class="deployed" title="[^"]+">Deployed just now<\/span>/);
    expect(html).toContain(`<iframe src="http://${a.name}.localhost:${srv.port}/"`);

    // Scheme from x-forwarded-proto; authority from Host (no internal port leak).
    const proxied = await (
      await srv.fetch(null, "/", { headers: { host: "localhost", "x-forwarded-proto": "https" } })
    ).text();
    expect(proxied).toContain(`<a class="card" href="https://${a.name}.localhost/">`);
  });

  test("most recently deployed site is listed first", async () => {
    const older = await srv.createSite("apex-older");
    const newer = await srv.createSite("apex-newer");
    await srv.upload(older.name, older.deployKey, "public/a.txt", "1");
    await Bun.sleep(5); // deployed_at is epoch ms; make the order unambiguous
    await srv.upload(newer.name, newer.deployKey, "public/a.txt", "1");
    const html = await (await srv.fetch(null, "/")).text();
    expect(html.indexOf(`href="http://${newer.name}.`)).toBeLessThan(html.indexOf(`href="http://${older.name}.`));
  });
});

describe("/up", () => {
  test("answers ok on any host", async () => {
    for (const host of [`localhost:${srv.port}`, `nosuch.localhost:${srv.port}`, "example.com"]) {
      const r = await srv.fetch(null, "/up", { headers: { host } });
      expect(r.status).toBe(200);
      expect(await r.text()).toBe("ok");
      // QUIRK: Bun's default content-type for a string Response (no space before charset).
      expect(r.headers.get("content-type")).toBe("text/plain;charset=utf-8");
      expect(r.headers.getSetCookie()).toEqual([]);
    }
  });
});

describe("host routing", () => {
  let site: CreatedSite;
  beforeAll(async () => {
    site = await srv.createSite("route-me");
    await srv.upload(site.name, site.deployKey, "public/hello.txt", "hi");
  });

  test("<site>.localhost:<port> serves the site", async () => {
    const r = await srv.fetch(site.name, "/hello.txt");
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("hi");
  });

  test("host matching is case-insensitive and ignores a trailing dot and the port", async () => {
    for (const host of [`${site.name.toUpperCase()}.LOCALHOST:${srv.port}`, `${site.name}.localhost.:${srv.port}`, `${site.name}.localhost`]) {
      const r = await srv.fetch(null, "/hello.txt", { headers: { host } });
      expect(r.status).toBe(200);
      expect(await r.text()).toBe("hi");
    }
  });

  test("a host outside the base domain is 404 Unknown host", async () => {
    const r = await srv.fetch(null, "/", { headers: { host: "example.com" } });
    expect(r.status).toBe(404);
    expect(await r.text()).toBe("Unknown host");
    expect(r.headers.get("content-type")).toBe("text/plain;charset=utf-8");
    expect(r.headers.getSetCookie()).toEqual([]);
  });

  test("the bare base domain on any port is the apex", async () => {
    const r = await srv.fetch(null, "/", { headers: { host: "localhost" } });
    expect(r.status).toBe(200);
    expect(await r.text()).toContain("<title>Sites</title>");
  });

  test("unknown site: static 404 Not found (with an identity cookie)", async () => {
    const r = await srv.fetch("nosuch-site", "/");
    expect(r.status).toBe(404);
    expect(await r.text()).toBe("Not found");
    // QUIRK: an identity cookie is minted even for a site that doesn't exist.
    expect(r.headers.getSetCookie().length).toBe(1);
  });

  test("unknown site: reserved routes answer 404 Unknown site", async () => {
    for (const path of ["/__kv", "/__kv/k", "/__fn/x", "/__fn", "/__me", "/__me/kv"]) {
      const r = await srv.fetch("nosuch-site", path);
      expect(r.status).toBe(404);
      expect(await r.text()).toBe("Unknown site");
      expect(r.headers.get("content-type")).toBe("text/plain;charset=utf-8");
    }
  });

  test("unknown site: /__inject.js is still served", async () => {
    const r = await srv.fetch("nosuch-site", "/__inject.js");
    expect(r.status).toBe(200);
  });

  test("unknown site: /__events still upgrades", async () => {
    // QUIRK: no existence check before the WebSocket upgrade.
    const ws = await srv.events("nosuch-site");
    expect(ws.ws.readyState).toBe(WebSocket.OPEN);
    ws.close();
  });

  test("a multi-label subdomain: Bun treats it as a (nonexistent) site name", async () => {
    // QUIRK: Bun's siteFromHost accepts "a.b" as a label; it just never
    // exists (and ".." + base resolves to site ".", the sites dir itself). Rust
    // only takes slug-shaped labels as site names (deliberate fix), so these
    // hosts are not ours at all.
    for (const host of [`a.${site.name}.localhost:${srv.port}`, `A_B.localhost:${srv.port}`]) {
      const r = await srv.fetch(null, "/", { headers: { host } });
      expect(r.status).toBe(404);
      expect(await r.text()).toBe(perTarget({ bun: "Not found", rust: "Unknown host" }));
      const k = await srv.fetch(null, "/__kv", { headers: { host } });
      expect(await k.text()).toBe(perTarget({ bun: "Unknown site", rust: "Unknown host" }));
    }
  });

  test("/__events without an upgrade is 426", async () => {
    const r = await srv.fetch(site.name, "/__events");
    expect(r.status).toBe(426);
    expect(await r.text()).toBe("expected websocket");
    expect(r.headers.getSetCookie()).toEqual([]); // handled before identity
  });

  test("an empty Host header is a 500", async () => {
    // QUIRK: Bun can't build req.url without a host and throws before routing.
    const r = await srv.raw(null, "GET", "/", { headers: { Host: "" } });
    expect(r.status).toBe(500);
    // Bun's production error response (NODE_ENV=production, as deployed).
    expect(r.text).toBe("Something went wrong!");
    expect(r.headers["content-type"]).toBe("text/plain");
  });
});

describe("/api is host-agnostic", () => {
  test("answers on a site host and an unknown host", async () => {
    for (const host of [`whatever.localhost:${srv.port}`, "example.com"]) {
      const r = await srv.fetch(null, "/api/nope", { headers: { host } });
      expect(r.status).toBe(404);
      expect(r.headers.get("content-type")).toBe("application/json");
      expect(await r.json()).toEqual({ error: "not found" });
    }
  });
});

describe("/internal/allow_domain", () => {
  let site: CreatedSite;
  beforeAll(async () => {
    site = await srv.createSite("allow-me");
  });
  const ask = (q: string, host = "example.com") => srv.fetch(null, `/internal/allow_domain${q}`, { headers: { host } });

  test("the base domain is allowed", async () => {
    const r = await ask("?domain=localhost");
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("ok");
    expect(r.headers.get("content-type")).toBe("text/plain;charset=utf-8");
  });

  test("an existing site's subdomain is allowed (case-insensitive, port stripped)", async () => {
    for (const d of [`${site.name}.localhost`, `${site.name.toUpperCase()}.LOCALHOST`, `${site.name}.localhost:443`]) {
      const r = await ask(`?domain=${encodeURIComponent(d)}`);
      expect(r.status).toBe(200);
      expect(await r.text()).toBe("ok");
    }
  });

  test("unknown sites, foreign hosts and a missing param are 404 unknown host", async () => {
    for (const q of ["?domain=nosuch.localhost", "?domain=example.com", "", "?domain=", `?domain=a.${site.name}.localhost`]) {
      const r = await ask(q);
      expect(r.status).toBe(404);
      expect(await r.text()).toBe("unknown host");
      expect(r.headers.getSetCookie()).toEqual([]);
    }
  });

  test("a dotted label: Bun allows '..<base>' (site '.', the sites dir itself)", async () => {
    // QUIRK(BUG): Bun resolves "..localhost" to site ".", whose directory (the
    // sites dir) exists, so it would ask for a certificate. Rust only takes
    // slug-shaped labels as site names (deliberate fix).
    const r = await ask("?domain=..localhost");
    expect(r.status).toBe(perTarget({ bun: 200, rust: 404 }));
    expect(await r.text()).toBe(perTarget({ bun: "ok", rust: "unknown host" }));
  });

  test("answers on any Host header", async () => {
    const r = await ask("?domain=localhost", `${site.name}.localhost:${srv.port}`);
    expect(r.status).toBe(200);
  });
});
