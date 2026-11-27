// The site's own paths beyond plain files: the `routes` map in singlepage.json
// (files, server functions and redirects), clean URLs (/about -> about.html)
// and the site's 404.html.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let s: CreatedSite;
const TAG = `<script type="module" src="/__inject.js"></script>`;

const up = (path: string, src: string) => srv.upload(s.name, s.deployKey, path, src);
const get = (path: string, init?: RequestInit & { headers?: Record<string, string> }) => srv.fetch(s.name, path, init);
const config = (routes: unknown) => srv.putFile(s.name, s.deployKey, "singlepage.json", JSON.stringify({ routes }));

beforeAll(async () => {
  srv = await startServer();
  s = await srv.createSite("routes-site");
  await Promise.all([
    up("public/index.html", "<body>home</body>"),
    up("public/posts/index.html", "<body>post</body>"),
    up("public/posts/real.txt", "a real file"),
    up("public/data.json", `{"a":1}`),
    up("server/echo.js", `export default (req, ctx) => ctx.json({ method: req.method, path: req.path, query: req.query, body: req.body });`),
    up("server/feed.js", `export default () => new Response("<rss/>", { headers: { "content-type": "application/rss+xml" } });`),
    up("server/page.js", `export default (req, ctx) => ctx.html("<html><body><h1>" + req.path + "</h1></body></html>");`),
    up("server/fragment.js", `export default (req, ctx) => ctx.html("<p>part</p>");`),
    up("server/go.js", `export default (req, ctx) => ctx.redirect("/posts/" + (req.query.to ?? ""), 301);`),
    up("server/bare.js", `export default () => ({ status: 302, headers: { location: "/posts/" } });`),
  ]);
  const r = await config({
    "/posts/*": "public/posts/index.html",
    "/echo/*": "server/echo.ts",
    "/feed.xml": "server/feed",
    "/render/*": "server/page.js",
    "/fragment": "server/fragment.js",
    "/latest": { redirect: "/posts/newest" },
    "/feed": { redirect: "/feed.xml", status: 301 },
    "/away": { redirect: "https://example.com/x?y=1", status: 308 },
    "/data": "public/data.json",
    "/gone": "public/missing.html",
    "/nofn": "server/missing.js",
  });
  expect(r.status).toBe(200);
});
afterAll(() => srv?.stop());

describe("routes to files", () => {
  test("a prefix serves its page for every path below it, as that page", async () => {
    for (const p of ["/posts/the-useful-edge", "/posts/a/b/", "/posts/x?y=1"]) {
      const r = await get(p);
      expect(r.status).toBe(200);
      expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
      expect(await r.text()).toBe(`<body>post${TAG}\n</body>`);
    }
    const first = await get("/posts/x");
    const again = await get("/posts/x", { headers: { "if-none-match": first.headers.get("etag")! } });
    expect(again.status).toBe(304);
    expect((await get("/posts/x", { method: "HEAD" })).status).toBe(200);
  });

  test("a file in public/ wins over a route", async () => {
    expect(await (await get("/posts/real.txt")).text()).toBe("a real file");
    expect(await (await get("/posts/")).text()).toBe(`<body>post${TAG}\n</body>`);
  });

  test("any file type, with its own content type", async () => {
    const r = await get("/data");
    expect(r.headers.get("content-type")).toBe("application/json");
    expect(await r.text()).toBe(`{"a":1}`);
  });

  test("other methods are a 405; a missing target is a 404", async () => {
    const post = await get("/posts/x", { method: "POST", body: "x" });
    expect(post.status).toBe(405);
    expect(post.headers.get("allow")).toBe("GET, HEAD");
    const gone = await get("/gone");
    expect(gone.status).toBe(404);
    expect(await gone.json()).toEqual({ error: "not found" });
  });

  test("the routed page is counted as a load of its file", async () => {
    await get("/posts/counted");
    const r = await srv.api("GET", `/api/sites/${s.name}/stats`, { token: s.deployKey });
    const names = ((await r.json()) as { rows: Array<{ kind: string; name: string }> }).rows
      .filter((row) => row.kind === "page")
      .map((row) => row.name);
    expect(names).toContain("posts/index.html");
  });
});

describe("routes to server functions", () => {
  test("the handler sees the request as it came", async () => {
    const r = await get("/echo/hello-world?x=1");
    expect(r.status).toBe(200);
    expect(await r.json()).toEqual({ method: "GET", path: "/echo/hello-world", query: { x: "1" }, body: "" });
    const post = await get("/echo/a/b", { method: "POST", body: "sent" });
    expect(await post.json()).toEqual({ method: "POST", path: "/echo/a/b", query: {}, body: "sent" });
    // The prefix itself matches too.
    expect(((await (await get("/echo")).json()) as { path: string }).path).toBe("/echo");
  });

  test("a function at a file-like path answers with its own type", async () => {
    const r = await get("/feed.xml");
    expect(r.headers.get("content-type")).toBe("application/rss+xml");
    expect(await r.text()).toBe("<rss/>");
  });

  test("an HTML document gets the client; a fragment does not", async () => {
    const page = await get("/render/my-post");
    expect(page.headers.get("content-type")).toBe("text/html; charset=utf-8");
    expect(await page.text()).toBe(`<html><body><h1>/render/my-post</h1>${TAG}\n</body></html>`);
    expect(await (await get("/fragment")).text()).toBe("<p>part</p>");
    // The same function called through /__fn is sent as it is.
    expect(await (await srv.fn(s.name, "/page")).text()).toBe("<html><body><h1>/__fn/page</h1></body></html>");
  });

  test("a route whose function isn't deployed is a 404", async () => {
    const r = await get("/nofn");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
  });
});

describe("redirects", () => {
  test("a redirect route answers with its status and Location, for any client", async () => {
    for (const [path, status, location] of [
      ["/latest", 302, "/posts/newest"],
      ["/latest/", 302, "/posts/newest"],
      ["/feed", 301, "/feed.xml"],
      ["/away", 308, "https://example.com/x?y=1"],
    ] as const) {
      const r = await get(path);
      expect(r.status).toBe(status);
      expect(r.headers.get("location")).toBe(location);
      expect(await r.text()).toBe("");
    }
  });

  test("ctx.redirect, and { status, headers } without a body", async () => {
    const go = await srv.fn(s.name, "/go?to=x");
    expect(go.status).toBe(301);
    expect(go.headers.get("location")).toBe("/posts/x");
    expect(await go.text()).toBe("");
    const bare = await srv.fn(s.name, "/bare");
    expect(bare.status).toBe(302);
    expect(bare.headers.get("location")).toBe("/posts/");
    expect(await bare.text()).toBe("");
  });
});

describe("clean URLs", () => {
  beforeAll(async () => {
    await Promise.all([
      up("public/about.html", "<body>about</body>"),
      up("public/both.html", "<body>file</body>"),
      up("public/both/index.html", "<body>dir</body>"),
      up("public/docs/intro.html", "<body>intro</body>"),
    ]);
  });

  test("/name serves name.html", async () => {
    expect(await (await get("/about")).text()).toBe(`<body>about${TAG}\n</body>`);
    expect(await (await get("/docs/intro")).text()).toBe(`<body>intro${TAG}\n</body>`);
    expect(await (await get("/about.html")).text()).toBe(`<body>about${TAG}\n</body>`);
  });

  test("a directory with an index still wins, and /name/ is not name.html", async () => {
    const r = await get("/both");
    expect(r.status).toBe(301);
    expect(r.headers.get("location")).toBe("/both/");
    expect(await (await get("/both/")).text()).toBe(`<body>dir${TAG}\n</body>`);
    expect((await get("/about/")).status).toBe(404);
  });
});

describe("404.html", () => {
  test("without one, a miss is the JSON error", async () => {
    const r = await get("/nowhere");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
  });

  test("with one, a miss is that page with status 404", async () => {
    await up("public/404.html", "<body>lost</body>");
    for (const p of ["/nowhere", "/nowhere/", "/img/missing.png", "/gone"]) {
      const r = await get(p);
      expect(r.status).toBe(404);
      expect(r.headers.get("content-type")).toBe("text/html; charset=utf-8");
      expect(await r.text()).toBe(`<body>lost${TAG}\n</body>`);
    }
    const head = await get("/nowhere", { method: "HEAD" });
    expect(head.status).toBe(404);
    expect(await head.text()).toBe("");
    // The platform's own routes keep their JSON errors.
    const fn = await srv.fn(s.name, "/nope");
    expect(fn.status).toBe(404);
    expect(await fn.json()).toEqual({ error: "not found" });
    expect((await get("/nowhere", { method: "POST", body: "x" })).status).toBe(405);
  });
});

describe("the routes map", () => {
  test("invalid routes are refused at upload, saying why; the old ones stay", async () => {
    for (const [routes, error] of [
      [{ posts: "public/a.html" }, `route "posts": a route's path must start with '/'`],
      [{ "/__fn/x": "server/echo" }, `route "/__fn/x": this path is reserved by the platform`],
      [{ "/api/feed.xml": "server/feed" }, `route "/api/feed.xml": this path is reserved by the platform`],
      [{ "/a": "public/../.env" }, `route "/a": "../.env" is not a plain file path`],
      [{ "/a": { redirect: "/b", status: 200 } }, `route "/a": a redirect's status is 301, 302, 303, 307 or 308`],
      [[], `'routes' must be an object of path: target`],
    ] as const) {
      const r = await config(routes);
      expect(r.status).toBe(400);
      expect(await r.json()).toEqual({ error });
    }
    expect((await get("/latest")).status).toBe(302);
  });

  test("a change to the file takes effect at once", async () => {
    const other = await srv.createSite("routes-live");
    const put = (routes: unknown) =>
      srv.putFile(other.name, other.deployKey, "singlepage.json", JSON.stringify({ routes }));
    expect((await srv.fetch(other.name, "/x")).status).toBe(404);
    expect((await put({ "/x": { redirect: "/one" } })).status).toBe(200);
    expect((await srv.fetch(other.name, "/x")).headers.get("location")).toBe("/one");
    expect((await put({ "/x": { redirect: "/two" } })).status).toBe(200);
    expect((await srv.fetch(other.name, "/x")).headers.get("location")).toBe("/two");
    expect((await put({})).status).toBe(200);
    expect((await srv.fetch(other.name, "/x")).status).toBe(404);
  });
});
