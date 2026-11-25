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
  // What Bun infers from the extension today. Rust must map the same table.
  const table: Array<[string, string, string | null]> = [
    // [file, content-type, content-disposition]
    ["a.css", "text/css;charset=utf-8", null],
    ["a.js", "text/javascript;charset=utf-8", null],
    ["a.mjs", "text/javascript;charset=utf-8", null],
    ["a.json", "application/json;charset=utf-8", null],
    ["a.map", "application/json;charset=utf-8", null],
    ["a.txt", "text/plain;charset=utf-8", null],
    ["a.htm", "text/html;charset=utf-8", null],
    ["a.svg", "image/svg+xml", null],
    ["a.png", "image/png", null],
    ["a.jpg", "image/jpeg", null],
    ["a.gif", "image/gif", null],
    ["a.webp", "image/webp", null],
    ["a.avif", "image/avif", null],
    ["a.ico", "image/x-icon", null],
    ["a.woff", "font/woff", null],
    ["a.woff2", "font/woff2", null],
    ["a.ttf", "font/ttf", null],
    ["a.otf", "font/otf", null],
    ["a.wasm", "application/wasm", null],
    ["a.mp3", "audio/mpeg", null],
    ["a.mp4", "video/mp4", null],
    ["a.md", "text/markdown", null],
    ["a.csv", "text/csv", null],
    // QUIRK: Bun serves TypeScript source as JavaScript.
    ["a.ts", "text/javascript;charset=utf-8", null],
    // QUIRK: for these types Bun adds `content-disposition: filename="<name>"`.
    ["a.xml", "application/xml", `filename="a.xml"`],
    ["a.pdf", "application/pdf", `filename="a.pdf"`],
    ["a.zip", "application/zip", `filename="a.zip"`],
    ["a.webmanifest", "application/manifest+json", `filename="a.webmanifest"`],
    // QUIRK: Bun's mime table maps .xyz to chemical/x-xyz.
    ["a.xyz", "chemical/x-xyz", `filename="a.xyz"`],
    ["noext", "application/octet-stream", `filename="noext"`],
    // Extension matching is case-insensitive; upper-case .HTML is NOT injected.
    ["UP.CSS", "text/css;charset=utf-8", null],
    ["UP.HTML", "text/html;charset=utf-8", null],
  ];

  beforeAll(async () => {
    await Promise.all(table.map(([f]) => srv.upload(site.name, site.deployKey, `public/types/${f}`, "x")));
  });

  for (const [file, ct, cd] of table) {
    test(file, async () => {
      const r = await get(`/types/${file}`);
      expect(r.status).toBe(200);
      expect(r.headers.get("content-type")).toBe(ct);
      expect(r.headers.get("content-disposition")).toBe(cd);
      expect(r.headers.get("content-length")).toBe("1");
      expect(await r.text()).toBe("x"); // .htm / .HTML are served verbatim, no injection
    });
  }

  test("binary bytes are served unchanged", async () => {
    const bytes = new Uint8Array(256).map((_, i) => i);
    await srv.upload(site.name, site.deployKey, "public/bin.png", bytes);
    const r = await get("/bin.png");
    expect(new Uint8Array(await r.arrayBuffer())).toEqual(bytes);
  });

  test("no caching or validator headers on static files", async () => {
    const r = await get("/types/a.css");
    expect(r.headers.get("cache-control")).toBeNull();
    expect(r.headers.get("etag")).toBeNull();
    expect(r.headers.get("last-modified")).toBeNull();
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

  test("/sub (no trailing slash) is 404, not a redirect", async () => {
    // QUIRK: a directory path without a slash isn't resolved or redirected.
    const r = await get("/sub");
    expect(r.status).toBe(404);
    expect(await r.text()).toBe("Not found");
  });

  test("/index.html and nested files are served directly", async () => {
    expect(await (await get("/index.html")).text()).toBe(`<p>root</p>${TAG}`);
    expect(await (await get("/sub/page.txt")).text()).toBe("page");
  });

  test("missing files and directories are 404 Not found (text/plain)", async () => {
    for (const p of ["/nope.txt", "/nope/", "/sub/nope.html"]) {
      const r = await get(p);
      expect(r.status).toBe(404);
      expect(await r.text()).toBe("Not found");
      expect(r.headers.get("content-type")).toBe("text/plain;charset=utf-8");
    }
  });

  test("a directory with no index.html is 404", async () => {
    await srv.upload(site.name, site.deployKey, "public/noindex/a.txt", "a");
    expect((await get("/noindex/")).status).toBe(404);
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

  test("any method gets the file", async () => {
    // QUIRK: static files answer POST/PUT/DELETE like GET.
    for (const method of ["POST", "PUT", "DELETE"]) {
      const r = await get("/sub/page.txt", { method, body: method === "DELETE" ? undefined : "x" });
      expect(r.status).toBe(200);
      expect(await r.text()).toBe("page");
    }
  });

  test("HEAD returns headers without a body", async () => {
    const r = await get("/sub/page.txt", { method: "HEAD" });
    expect(r.status).toBe(200);
    expect(r.headers.get("content-length")).toBe("4");
    expect(await r.text()).toBe("");
  });

  test("Range requests are honoured for non-HTML files", async () => {
    // QUIRK: comes from Bun's file Response.
    const r = await get("/sub/page.txt", { headers: { range: "bytes=1-2" } });
    expect(r.status).toBe(206);
    expect(r.headers.get("content-range")).toBe("bytes 1-2/4");
    expect(r.headers.get("accept-ranges")).toBe("bytes");
    expect(await r.text()).toBe("ag");
  });

  test("malformed percent-encoding is a 500", async () => {
    // QUIRK: decodeURIComponent throws; Bun answers with its (production) error response.
    const r = await srv.raw(site.name, "GET", "/%E0%A4%A");
    expect(r.status).toBe(500);
    expect(r.text).toBe("Something went wrong!");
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
      "/..%2fdata%2fdb.sqlite",
      "/..%2f..%2f..%2f..%2fetc%2fpasswd",
      "/%2e%2e%2f.env",
      "/%2E%2E%2F.env",
      "/sub/..%2f..%2f.env",
    ]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(403);
      expect(r.text).toBe("Forbidden");
      expect(r.headers["content-type"]).toBe("text/plain;charset=utf-8");
    }
  });

  test("plain and %2e dot segments are normalised by URL parsing (stay inside public/)", async () => {
    for (const t of ["/../.env", "/../../etc/passwd", "/%2e%2e/.env", "/%2e%2e/%2e%2e/etc/passwd", "/sub/../../.env"]) {
      const r = await srv.raw(site.name, "GET", t);
      expect(r.status).toBe(404);
      expect(r.text).toBe("Not found");
    }
  });

  test("backslashes are not separators", async () => {
    const r = await srv.raw(site.name, "GET", "/..\\.env");
    expect(r.status).toBe(404);
  });

  test("site files outside public/ are never served", async () => {
    for (const p of ["/.env", "/server/secret.js", "/data/db.sqlite", "/singlepage.json"]) {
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
    // QUIRK: the match is case-sensitive, so </BODY> gets the tag appended at the end.
    ["upper-case </BODY>", "<BODY>a</BODY>", `<BODY>a</BODY>${TAG}`],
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

  test("HTML responses ignore Range", async () => {
    const r = await get("/utf8.html", { headers: { range: "bytes=0-1" } });
    expect(r.status).toBe(200);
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
    // The body is the repo's shared client file, byte for byte.
    expect(await r.text()).toBe(readFileSync(join(REPO_ROOT, "src", "client", "inject.js"), "utf8"));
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
