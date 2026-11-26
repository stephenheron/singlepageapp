// Static file serving from public/: content types, index resolution, traversal
// guards, HTML client injection, and /__inject.js.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { startServer, REPO_ROOT, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let site: CreatedSite;
const TAG = `<script type="module" src="/__inject.js"></script>`;

beforeAll(async () => {
  srv = await startServer();
  site = await srv.createSite("static-site");
});
afterAll(() => srv?.stop());

const get = (path: string, init?: RequestInit & { headers?: Record<string, string> }) => srv.fetch(site.name, path, init);

describe("content types", () => {
  // Standard registrations by extension (case-insensitive); text types are
  // labelled UTF-8 and nothing is sent as an attachment.
  const table: Array<[string, string]> = [
    ["a.css", "text/css; charset=utf-8"],
    ["a.js", "text/javascript; charset=utf-8"],
    ["a.mjs", "text/javascript; charset=utf-8"],
    ["a.json", "application/json"],
    ["a.map", "application/json"],
    ["a.txt", "text/plain; charset=utf-8"],
    ["a.svg", "image/svg+xml"],
    ["a.png", "image/png"],
    ["a.jpg", "image/jpeg"],
    ["a.gif", "image/gif"],
    ["a.webp", "image/webp"],
    ["a.avif", "image/avif"],
    ["a.ico", "image/x-icon"],
    ["a.woff", "font/woff"],
    ["a.woff2", "font/woff2"],
    ["a.ttf", "font/ttf"],
    ["a.otf", "font/otf"],
    ["a.wasm", "application/wasm"],
    ["a.mp3", "audio/mpeg"],
    ["a.mp4", "video/mp4"],
    ["a.ts", "video/mp2t"],
    ["a.md", "text/markdown; charset=utf-8"],
    ["a.csv", "text/csv; charset=utf-8"],
    ["a.xml", "text/xml; charset=utf-8"],
    ["a.pdf", "application/pdf"],
    ["a.zip", "application/zip"],
    ["a.webmanifest", "application/manifest+json"],
    ["noext", "application/octet-stream"],
    ["a.unknownext", "application/octet-stream"],
    ["UP.CSS", "text/css; charset=utf-8"],
  ];

  beforeAll(async () => {
    await Promise.all(table.map(([f]) => srv.upload(site.name, site.deployKey, `public/types/${f}`, "x")));
  });

  for (const [file, ct] of table) {
    test(file, async () => {
      const r = await get(`/types/${file}`);
      expect(r.status).toBe(200);
      expect(r.headers.get("content-type")).toBe(ct);
      expect(r.headers.get("content-disposition")).toBeNull();
      expect(r.headers.get("content-length")).toBe("1");
      expect(await r.text()).toBe("x");
    });
  }

  test("binary bytes are served unchanged", async () => {
    const bytes = new Uint8Array(256).map((_, i) => i);
    await srv.upload(site.name, site.deployKey, "public/bin.png", bytes);
    const r = await get("/bin.png");
    expect(new Uint8Array(await r.arrayBuffer())).toEqual(bytes);
  });

  test("static files carry validators and are revalidated on every use", async () => {
    const r = await get("/types/a.css");
    expect(r.headers.get("cache-control")).toBe("no-cache");
    expect(r.headers.get("etag")).toMatch(/^"[^"]+"$/);
    expect(new Date(r.headers.get("last-modified")!).getTime()).toBeGreaterThan(0);
  });
});

describe("conditional requests", () => {
  beforeAll(async () => {
    await srv.upload(site.name, site.deployKey, "public/cond.txt", "v1");
    await srv.upload(site.name, site.deployKey, "public/cond.html", "<body>v1</body>");
  });

  for (const file of ["/cond.txt", "/cond.html"]) {
    test(`${file}: a matching If-None-Match is a 304 without a body`, async () => {
      const etag = (await get(file)).headers.get("etag")!;
      for (const inm of [etag, `W/${etag}`, `"other", ${etag}`, "*"]) {
        for (const method of ["GET", "HEAD"]) {
          const r = await srv.raw(site.name, method, file, { headers: { "If-None-Match": inm } });
          expect(r.status).toBe(304);
          expect(r.headers["etag"]).toBe(etag);
          expect(r.headers["cache-control"]).toBe("no-cache");
          expect(r.text).toBe("");
        }
      }
      expect((await get(file, { headers: { "if-none-match": `"other"` } })).status).toBe(200);
    });

    test(`${file}: If-Modified-Since at or after Last-Modified is a 304`, async () => {
      const lm = (await get(file)).headers.get("last-modified")!;
      expect((await get(file, { headers: { "if-modified-since": lm } })).status).toBe(304);
      const later = new Date(Date.parse(lm) + 60_000).toUTCString();
      expect((await get(file, { headers: { "if-modified-since": later } })).status).toBe(304);
      const earlier = new Date(Date.parse(lm) - 60_000).toUTCString();
      expect((await get(file, { headers: { "if-modified-since": earlier } })).status).toBe(200);
      // If-None-Match takes precedence over If-Modified-Since.
      const r = await get(file, { headers: { "if-modified-since": lm, "if-none-match": `"other"` } });
      expect(r.status).toBe(200);
    });
  }

  test("a redeploy changes the ETag", async () => {
    await srv.upload(site.name, site.deployKey, "public/cond-change.txt", "one");
    const before = (await get("/cond-change.txt")).headers.get("etag")!;
    await srv.upload(site.name, site.deployKey, "public/cond-change.txt", "two!");
    const r = await get("/cond-change.txt", { headers: { "if-none-match": before } });
    expect(r.status).toBe(200);
    expect(await r.text()).toBe("two!");
    expect(r.headers.get("etag")).not.toBe(before);
  });
});

describe("index resolution and 404s", () => {
  beforeAll(async () => {
    await srv.upload(site.name, site.deployKey, "public/index.html", "<p>root</p>");
    await srv.upload(site.name, site.deployKey, "public/sub/index.html", "<p>sub</p>");
    await srv.upload(site.name, site.deployKey, "public/sub/page.txt", "page");
  });

  test("/ serves public/index.html", async () => {
    const r = await get("/");
    expect(r.status).toBe(200);
    expect(await r.text()).toBe(`<p>root</p>${TAG}`);
  });

  test("/sub/ serves public/sub/index.html", async () => {
    const r = await get("/sub/");
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
    expect(await r.text()).toBe(`<p>sub</p>${TAG}`);
  });

  test("/sub (no trailing slash) redirects to /sub/, keeping the query", async () => {
    const r = await get("/sub");
    expect(r.status).toBe(301);
    expect(r.headers.get("location")).toBe("/sub/");
    const q = await get("/sub?a=1&b");
    expect(q.status).toBe(301);
    expect(q.headers.get("location")).toBe("/sub/?a=1&b");
  });

  test("/index.html and nested files are served directly", async () => {
    expect(await (await get("/index.html")).text()).toBe(`<p>root</p>${TAG}`);
    expect(await (await get("/sub/page.txt")).text()).toBe("page");
  });

  test("missing files and directories are 404 with the JSON error", async () => {
    for (const p of ["/nope.txt", "/nope/", "/nope", "/sub/nope.html"]) {
      const r = await get(p);
      expect(r.status).toBe(404);
      expect(r.headers.get("content-type")).toBe("application/json");
      expect(await r.json()).toEqual({ error: "not found" });
    }
  });

  test("a directory with no index.html is 404, with or without the slash", async () => {
    await srv.upload(site.name, site.deployKey, "public/noindex/a.txt", "a");
    expect((await get("/noindex/")).status).toBe(404);
    expect((await get("/noindex")).status).toBe(404);
  });

  test("query strings are ignored; percent-encoded names are decoded", async () => {
    await srv.upload(site.name, site.deployKey, "public/with space.txt", "spaced");
    expect(await (await get("/sub/page.txt?v=123")).text()).toBe("page");
    expect(await (await get("/with%20space.txt")).text()).toBe("spaced");
    // An encoded slash is decoded into a path separator.
    expect(await (await get("/sub%2Fpage.txt")).text()).toBe("page");
  });

  test("dot segments inside the site resolve normally", async () => {
    for (const t of ["/./sub/page.txt", "/sub/../sub/page.txt", "//sub/page.txt"]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(200);
      expect(r.text).toBe("page");
    }
  });

  test("methods other than GET and HEAD are 405 with Allow", async () => {
    for (const method of ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"]) {
      for (const path of ["/sub/page.txt", "/nope.txt", "/__inject.js"]) {
        const r = await get(path, { method, body: ["DELETE", "OPTIONS"].includes(method) ? undefined : "x" });
        expect(r.status).toBe(405);
        expect(r.headers.get("allow")).toBe("GET, HEAD");
        expect(await r.json()).toEqual({ error: "method not allowed" });
      }
    }
  });

  test("HEAD returns headers without a body", async () => {
    const r = await get("/sub/page.txt", { method: "HEAD" });
    expect(r.status).toBe(200);
    expect(r.headers.get("content-length")).toBe("4");
    expect(await r.text()).toBe("");
  });

  test("Range requests are honoured", async () => {
    const r = await get("/sub/page.txt", { headers: { range: "bytes=1-2" } });
    expect(r.status).toBe(206);
    expect(r.headers.get("content-range")).toBe("bytes 1-2/4");
    expect(r.headers.get("accept-ranges")).toBe("bytes");
    expect(r.headers.get("content-length")).toBe("2");
    expect(await r.text()).toBe("ag");
    const unsat = await get("/sub/page.txt", { headers: { range: "bytes=10-" } });
    expect(unsat.status).toBe(416);
    expect(unsat.headers.get("content-range")).toBe("bytes */4");
  });

  test("If-Range: a current validator keeps the range, a stale one sends everything", async () => {
    const full = await get("/sub/page.txt");
    const etag = full.headers.get("etag")!;
    const lm = full.headers.get("last-modified")!;
    for (const ifRange of [etag, lm]) {
      const r = await get("/sub/page.txt", { headers: { range: "bytes=1-2", "if-range": ifRange } });
      expect(r.status).toBe(206);
    }
    for (const ifRange of [`"stale"`, `W/${etag}`, new Date(Date.parse(lm) - 60_000).toUTCString()]) {
      const r = await get("/sub/page.txt", { headers: { range: "bytes=1-2", "if-range": ifRange } });
      expect(r.status).toBe(200);
      expect(await r.text()).toBe("page");
    }
  });

  test("malformed percent-encoding is a 400", async () => {
    for (const t of ["/%E0%A4%A", "/%zz", "/%FF"]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(400);
      expect(r.headers["content-type"]).toBe("application/json");
      expect(JSON.parse(r.text)).toEqual({ error: "malformed percent-encoding in path" });
    }
  });

  test("an encoded NUL byte is a 400", async () => {
    const r = await srv.raw(site.name, "GET", "/a%00b");
    expect(r.status).toBe(400);
    expect(JSON.parse(r.text)).toEqual({ error: "path contains a NUL byte" });
  });
});

describe("traversal", () => {
  beforeAll(async () => {
    await srv.upload(site.name, site.deployKey, ".env", "SECRET=1");
    await srv.upload(site.name, site.deployKey, "server/secret.js", "export default () => 1;");
  });

  test("encoded slashes that escape public/ are 403 Forbidden", async () => {
    for (const t of [
      "/..%2f.env",
      "/..%2fserver%2fsecret.js",
      "/..%2fdata%2fkv.sqlite",
      "/..%2f..%2f..%2f..%2fetc%2fpasswd",
      "/%2e%2e%2f.env",
      "/%2E%2E%2F.env",
      "/sub/..%2f..%2f.env",
    ]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(403);
      expect(JSON.parse(r.text)).toEqual({ error: "forbidden" });
      expect(r.headers["content-type"]).toBe("application/json");
    }
  });

  test("plain and %2e dot segments are normalised by URL parsing (stay inside public/)", async () => {
    for (const t of ["/../.env", "/../../etc/passwd", "/%2e%2e/.env", "/%2e%2e/%2e%2e/etc/passwd", "/sub/../../.env"]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(404);
      expect(JSON.parse(r.text)).toEqual({ error: "not found" });
    }
  });

  test("backslashes are not separators", async () => {
    const r = await srv.raw(site.name, "GET", "/..\\.env");
    expect(r.status).toBe(404);
  });

  test("site files outside public/ are never served", async () => {
    for (const p of ["/.env", "/server/secret.js", "/data/site.sqlite", "/data/kv.sqlite", "/singlepage.json"]) {
      expect((await get(p)).status).toBe(404);
    }
  });
});

describe("HTML client injection", () => {
  const cases: Array<[string, string, string]> = [
    ["with </body>", "<html><body><p>x</p></body></html>", `<html><body><p>x</p>${TAG}\n</body></html>`],
    ["without </body>", "<p>fragment</p>", `<p>fragment</p>${TAG}`],
    ["empty file", "", TAG],
    // Only the first </body> is replaced.
    ["two </body>", "<body>a</body><body>b</body>", `<body>a${TAG}\n</body><body>b</body>`],
    // The match ignores ASCII case.
    ["upper-case </BODY>", "<BODY>a</BODY>", `<BODY>a${TAG}\n</BODY>`],
    ["mixed-case </Body>", "<body>a</Body></html>", `<body>a${TAG}\n</Body></html>`],
    ["</body> in a script string", `<script>"</body>"</script><body></body>`, `<script>"${TAG}\n</body>"</script><body></body>`],
  ];
  for (const [label, input, expected] of cases) {
    test(label, async () => {
      const f = `inject-${label.replace(/[^a-z]+/gi, "-")}.html`;
      await srv.upload(site.name, site.deployKey, `public/${f}`, input);
      const r = await get(`/${f}`);
      expect(r.status).toBe(200);
      expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
      expect(await r.text()).toBe(expected);
    });
  }

  test("UTF-8 content survives injection", async () => {
    await srv.upload(site.name, site.deployKey, "public/utf8.html", "<body>héllo 👋</body>");
    const r = await get("/utf8.html");
    const text = await r.text();
    expect(text).toBe(`<body>héllo 👋${TAG}\n</body>`);
    expect(r.headers.get("content-length")).toBe(String(Buffer.byteLength(text)));
  });

  test(".htm and upper-case extensions are injected too", async () => {
    for (const f of ["page.htm", "PAGE.HTML", "Page.Htm"]) {
      await srv.upload(site.name, site.deployKey, `public/${f}`, "<body>x</body>");
      const r = await get(`/${f}`);
      expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
      expect(await r.text()).toBe(`<body>x${TAG}\n</body>`);
    }
  });

  test("Content-Length, ETag and ranges describe the page as served", async () => {
    const full = await get("/utf8.html");
    const text = await full.text();
    expect(full.headers.get("content-length")).toBe(String(Buffer.byteLength(text)));
    const r = await get("/utf8.html", { headers: { range: "bytes=0-5" } });
    expect(r.status).toBe(206);
    expect(r.headers.get("content-range")).toBe(`bytes 0-5/${Buffer.byteLength(text)}`);
    expect(await r.text()).toBe("<body>");
    const tail = await get("/utf8.html", { headers: { range: "bytes=-8" } });
    expect(await tail.text()).toBe("\n</body>");
    // The ETag differs from that of the same bytes served verbatim.
    await srv.upload(site.name, site.deployKey, "public/utf8.txt", "<body>héllo 👋</body>");
    expect((await get("/utf8.txt")).headers.get("etag")).not.toBe(full.headers.get("etag"));
  });

  test("the starter page of a new site is the documented template", async () => {
    const s = await srv.createSite("starter-check");
    const r = await srv.fetch(s.name, "/");
    expect(await r.text()).toBe(`<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>${s.name}</title>
  </head>
  <body>
    <h1>${s.name}</h1>
    <p>New site created by <code>singlepage init</code>.</p>
  ${TAG}
</body>
</html>
`);
  });
});

describe("/__inject.js", () => {
  test("serves the shared client with no-cache", async () => {
    const r = await get("/__inject.js");
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("text/javascript; charset=utf-8");
    expect(r.headers.get("cache-control")).toBe("no-cache");
    const etag = r.headers.get("etag")!;
    expect(etag).toMatch(/^"[^"]+"$/);
    expect((await get("/__inject.js", { headers: { "if-none-match": etag } })).status).toBe(304);
    // The body is the repo's shared client file, byte for byte.
    expect(await r.text()).toBe(readFileSync(join(REPO_ROOT, "crates", "server", "src", "inject.js"), "utf8"));
  });

  test("takes precedence over a site file of the same name", async () => {
    await srv.upload(site.name, site.deployKey, "public/__inject.js", "// site copy");
    const r = await get("/__inject.js");
    expect(await r.text()).not.toBe("// site copy");
  });

  test("carries an identity cookie for a new visitor", async () => {
    const r = await get("/__inject.js");
    expect(r.headers.getSetCookie()[0]).toStartWith("sp_uid=");
  });
});
