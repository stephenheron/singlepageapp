// Host routing, /up, the apex page, unknown hosts/sites, and the TLS ask gate.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, rawRequest, type TestServer, type CreatedSite } from "./harness.ts";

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
    // The tooltip is the deploy time in UTC.
    const stamp = new Date().toISOString().slice(0, 10);
    expect(html).toMatch(new RegExp(`<span class="deployed" title="${stamp} \\d\\d:\\d\\d UTC">Deployed just now</span>`));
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
      expect(r.headers.get("content-type")).toBe("text/plain; charset=utf-8");
      expect(r.headers.getSetCookie()).toEqual([]);
    }
  });

  test("answers GET and HEAD only", async () => {
    expect((await srv.fetch(null, "/up", { method: "HEAD" })).status).toBe(200);
    for (const method of ["POST", "PUT", "DELETE"]) {
      const r = await srv.fetch(null, "/up", { method });
      expect([method, r.status, r.headers.get("allow"), await r.json()]).toEqual([method, 405, "GET, HEAD", { error: "method not allowed" }]);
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
    expect(await r.json()).toEqual({ error: "unknown host" });
    expect(r.headers.get("content-type")).toBe("application/json");
    expect(r.headers.getSetCookie()).toEqual([]);
  });

  test("the bare base domain on any port is the apex", async () => {
    const r = await srv.fetch(null, "/", { headers: { host: "localhost" } });
    expect(r.status).toBe(200);
    expect(await r.text()).toContain("<title>Sites</title>");
  });

  test("unknown site: every path is 404 unknown site, with no identity cookie", async () => {
    for (const path of ["/", "/index.html", "/__kv", "/__kv/k", "/__fn/x", "/__fn", "/__me", "/__me/kv", "/__inject.js", "/__events"]) {
      for (const method of ["GET", "PUT"]) {
        const r = await srv.fetch("nosuch-site", path, { method, body: method === "PUT" ? "1" : undefined });
        expect(r.status).toBe(404);
        expect(r.headers.get("content-type")).toBe("application/json");
        expect(await r.json()).toEqual({ error: "unknown site" });
        expect(r.headers.getSetCookie()).toEqual([]);
      }
    }
  });

  test("unknown site: the /__events upgrade is refused", async () => {
    const r = await srv.raw("nosuch-site", "GET", "/__events", {
      headers: { Upgrade: "websocket", Connection: "Upgrade, close", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==", "Sec-WebSocket-Version": "13" },
    });
    expect(r.status).toBe(404);
    expect(r.setCookies).toEqual([]);
  });

  test("a stray file in the sites directory is not a site", async () => {
    const { writeFileSync } = await import("node:fs");
    writeFileSync(srv.sitePath("stray-file"), "x");
    const r = await srv.fetch("stray-file", "/");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "unknown site" });
  });

  test("an existing site: a new visitor's cookie comes with every answer, errors included", async () => {
    for (const path of ["/hello.txt", "/nope.txt", "/__kv/nope", "/__fn/nope", "/%zz"]) {
      const r = await srv.raw(site.name, "GET", path);
      expect(r.setCookies.length).toBe(1);
      expect(r.setCookies[0]).toStartWith("sp_uid=");
    }
  });

  test("a multi-label or non-slug subdomain is an unknown host", async () => {
    // Only slug-shaped labels are site names, so these hosts are not ours at all.
    for (const host of [`a.${site.name}.localhost:${srv.port}`, `A_B.localhost:${srv.port}`]) {
      const r = await srv.fetch(null, "/", { headers: { host } });
      expect(r.status).toBe(404);
      expect(await r.json()).toEqual({ error: "unknown host" });
      const k = await srv.fetch(null, "/__kv", { headers: { host } });
      expect(await k.json()).toEqual({ error: "unknown host" });
    }
  });

  test("/__events without an upgrade is 426", async () => {
    const r = await srv.fetch(site.name, "/__events");
    expect(r.status).toBe(426);
    expect(r.headers.get("upgrade")).toBe("websocket");
    expect(await r.json()).toEqual({ error: "expected a WebSocket upgrade" });
    expect(r.headers.getSetCookie()).toEqual([]); // handled before identity
  });

  test("an empty or malformed Host header is a 400", async () => {
    for (const host of ["", "a b", "user@localhost", "localhost:99999", "[::1"]) {
      for (const path of ["/", "/up", "/api/sites"]) {
        const r = await srv.raw(null, "GET", path, { headers: { Host: host } });
        expect(r.status).toBe(400);
        expect(r.headers["content-type"]).toBe("application/json");
        expect(JSON.parse(r.text)).toEqual({ error: "invalid Host header" });
      }
    }
  });

  test("a request without Host is a 400", async () => {
    const r = await rawRequest(srv.port, "GET /up HTTP/1.1\r\nConnection: close");
    expect(r.status).toBe(400);
    expect(JSON.parse(r.text)).toEqual({ error: "missing Host header" });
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
    expect(r.headers.get("content-type")).toBe("text/plain; charset=utf-8");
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
      expect(await r.json()).toEqual({ error: "unknown host" });
      expect(r.headers.getSetCookie()).toEqual([]);
    }
  });

  test("a dotted label ('..<base>') is an unknown host", async () => {
    // Only slug-shaped labels are site names, so "..localhost" never maps to
    // the sites dir itself.
    const r = await ask("?domain=..localhost");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "unknown host" });
  });

  test("answers on any Host header", async () => {
    const r = await ask("?domain=localhost", `${site.name}.localhost:${srv.port}`);
    expect(r.status).toBe(200);
  });
});
