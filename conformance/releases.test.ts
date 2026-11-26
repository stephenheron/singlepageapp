// Releases: promote, rollback, snapshots, listing and the storage cap.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { startServer, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

type Summary = {
  id: number;
  createdAt: number;
  source: string;
  restoredFrom: number | null;
  message: string | null;
  git?: { commit: string; dirty: boolean };
  files: number;
  bytes: number;
};
type Changes = { added: string[]; removed: string[]; changed: string[] };

async function preview(site: CreatedSite, relpath: string, body: string): Promise<void> {
  const r = await srv.api("PUT", `/api/sites/${site.name}/files?path=${encodeURIComponent(relpath)}&slot=preview`, {
    token: site.deployKey,
    body,
  });
  if (r.status !== 200) throw new Error(`preview upload: ${r.status} ${await r.text()}`);
}

function call(site: CreatedSite, method: string, path: string, json?: unknown): Promise<Response> {
  return srv.api(method, `/api/sites/${site.name}/${path}`, { token: site.deployKey, ...(json ? { json } : {}) });
}

async function ok<T>(r: Response, status = 200): Promise<T> {
  const text = await r.text();
  if (r.status !== status) throw new Error(`${r.status}: ${text}`);
  return JSON.parse(text) as T;
}

/** A page's text without the injected client script. */
const page = async (site: CreatedSite, path = "/") =>
  (await (await srv.fetch(site.name, path)).text()).replace(`<script type="module" src="/__inject.js"></script>`, "");

describe("promote", () => {
  test("the first promote records live as a baseline, then swaps the preview in", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, ".env", "A=1\n");
    expect((await srv.fetch(site.name, "/__kv/k", { method: "PUT", body: '"kept"' })).status).toBe(200);
    await preview(site, "public/index.html", "<p>v1</p>");
    await preview(site, "server/hi.js", `export default (req, ctx) => ctx.json(ctx.env.A ?? null);`);

    const dry = await ok<{ release: null; changes: Changes }>(await call(site, "POST", "promote", { dryRun: true }));
    expect(dry.release).toBeNull();
    expect(dry.changes).toEqual({ added: ["server/hi.js"], removed: [], changed: ["public/index.html"] });
    expect(await page(site)).toContain("New site created by");

    const out = await ok<{ release: Summary; changes: Changes }>(
      await call(site, "POST", "promote", { message: "launch", git: { commit: "ABCDEF1", dirty: false } }),
    );
    expect(out.release).toMatchObject({ id: 2, source: "promote", message: "launch", files: 2 });
    expect(out.release.git).toEqual({ commit: "abcdef1", dirty: false });
    expect(out.changes.added).toEqual(["server/hi.js"]);
    expect(await page(site)).toBe("<p>v1</p>");
    expect(await (await srv.fn(site.name, "/hi")).json()).toBe("1");
    // KV and .env belong to live and are untouched.
    expect(await (await srv.fetch(site.name, "/__kv/k")).text()).toBe('"kept"');
    expect(readFileSync(srv.sitePath(site.name, ".env"), "utf8")).toBe("A=1\n");

    const list = await ok<{ current: number; liveDirty: boolean; releases: Summary[] }>(await call(site, "GET", "releases"));
    expect(list.current).toBe(2);
    expect(list.liveDirty).toBe(false);
    expect(list.releases.map((r) => [r.id, r.source])).toEqual([
      [2, "promote"],
      [1, "baseline"],
    ]);
  });

  test("promoting swaps server code that is already warm", async () => {
    const site = await srv.createSite();
    await srv.upload(site.name, site.deployKey, "server/v.js", `export default () => "old";`);
    expect(await (await srv.fn(site.name, "/v")).json()).toBe("old");
    await preview(site, "server/v.js", `export default () => "new";`);
    await ok(await call(site, "POST", "promote"));
    expect(await (await srv.fn(site.name, "/v")).json()).toBe("new");
  });

  test("open live tabs are told to reload", async () => {
    const site = await srv.createSite();
    await preview(site, "public/index.html", "x");
    const live = await srv.events(site.name);
    await ok(await call(site, "POST", "promote"));
    await live.next((f) => f.type === "change" && f.data === "/");
  });

  test("without a preview there is nothing to promote", async () => {
    const site = await srv.createSite();
    const r = await call(site, "POST", "promote");
    expect(r.status).toBe(409);
    expect(await r.json()).toEqual({ error: "this site has no preview to promote" });
  });

  test("bad notes are refused", async () => {
    const site = await srv.createSite();
    await preview(site, "public/index.html", "x");
    for (const body of [
      { message: 7 },
      { message: "m".repeat(1001) },
      { git: { commit: "not-hex", dirty: false } },
      { git: { commit: "abcdef1" } },
      { dryRun: "yes" },
    ]) {
      expect((await call(site, "POST", "promote", body)).status).toBe(400);
    }
    expect((await srv.api("POST", `/api/sites/${site.name}/promote`, { token: site.deployKey, body: "[1]" })).status).toBe(400);
    expect(existsSync(srv.sitePath(site.name, ".releases"))).toBe(false);
  });
});

describe("rollback", () => {
  test("restores the previous release as a new one, and back again", async () => {
    const site = await srv.createSite();
    await preview(site, "public/index.html", "v1");
    await ok(await call(site, "POST", "promote")); // 1 baseline, 2
    await preview(site, "public/index.html", "v2");
    await preview(site, "public/new.js", "n");
    await ok(await call(site, "POST", "promote")); // 3

    const dry = await ok<{ release: null; target: Summary; changes: Changes }>(
      await call(site, "POST", "rollback", { dryRun: true }),
    );
    expect(dry.target.id).toBe(2);
    expect(dry.changes).toEqual({ added: [], removed: ["public/new.js"], changed: ["public/index.html"] });
    expect(await page(site)).toBe("v2");

    const back = await ok<{ release: Summary; target: Summary }>(await call(site, "POST", "rollback"));
    expect(back.release).toMatchObject({ id: 4, source: "rollback", restoredFrom: 2 });
    expect(await page(site)).toBe("v1");
    expect((await srv.fetch(site.name, "/new.js")).status).toBe(404);

    await ok(await call(site, "POST", "rollback"));
    expect(await page(site)).toBe("v2");
    await ok(await call(site, "POST", "rollback", { to: 1 }));
    expect(await page(site)).toContain("New site created by");
  });

  test("errors: no earlier release, unknown release, bad target", async () => {
    const site = await srv.createSite();
    const none = await call(site, "POST", "rollback");
    expect(none.status).toBe(409);
    await preview(site, "public/index.html", "v1");
    await ok(await call(site, "POST", "promote"));
    expect((await call(site, "POST", "rollback", { to: 99 })).status).toBe(404);
    expect((await call(site, "POST", "rollback", { to: 0 })).status).toBe(400);
    expect((await call(site, "POST", "rollback", { to: "1" })).status).toBe(400);
  });
});

describe("live edits and snapshots", () => {
  test("an upload to live after a release makes it dirty and leaves the release intact", async () => {
    const site = await srv.createSite();
    await preview(site, "public/index.html", "released");
    await ok(await call(site, "POST", "promote"));
    await srv.upload(site.name, site.deployKey, "public/index.html", "hotfix");
    const list = await ok<{ liveDirty: boolean }>(await call(site, "GET", "releases"));
    expect(list.liveDirty).toBe(true);
    const m = await ok<{ files: Record<string, { sha256: string }> }>(await call(site, "GET", "releases/2"));
    const hash = m.files["public/index.html"]!.sha256;
    const obj = srv.sitePath(site.name, ".releases", "objects", hash.slice(0, 2), hash.slice(2));
    expect(readFileSync(obj, "utf8")).toBe("released");
    // Rolling back to the release discards the hotfix.
    await ok(await call(site, "POST", "rollback", { to: 2 }));
    expect(await page(site)).toBe("released");
  });

  test("POST releases snapshots live without changing it", async () => {
    const site = await srv.createSite();
    const r = await ok<{ release: Summary }>(await call(site, "POST", "releases", { message: "as is" }), 201);
    expect(r.release).toMatchObject({ id: 1, source: "snapshot", message: "as is", files: 1 });
    const m = await ok<Record<string, unknown>>(await call(site, "GET", "releases/1"));
    expect(Object.keys(m.files as object)).toEqual(["public/index.html"]);
    expect(m).not.toHaveProperty("git");
    expect((await call(site, "GET", "releases/2")).status).toBe(404);
    expect((await call(site, "GET", "releases/x")).status).toBe(404);
  });

  test("only the newest 10 releases are kept", async () => {
    const site = await srv.createSite();
    for (let i = 0; i < 12; i++) {
      await srv.upload(site.name, site.deployKey, "public/index.html", `v${i}`);
      await ok(await call(site, "POST", "releases"), 201);
    }
    const list = await ok<{ releases: Summary[] }>(await call(site, "GET", "releases"));
    expect(list.releases.map((r) => r.id)).toEqual([12, 11, 10, 9, 8, 7, 6, 5, 4, 3]);
    const objects = readdirSync(srv.sitePath(site.name, ".releases", "objects")).flatMap((d) =>
      readdirSync(join(srv.sitePath(site.name, ".releases", "objects"), d)),
    );
    expect(objects.length).toBe(10);
  });

  test("release routes take the deploy key", async () => {
    const site = await srv.createSite();
    const other = await srv.createSite();
    for (const [method, path] of [
      ["POST", "promote"],
      ["POST", "rollback"],
      ["GET", "releases"],
      ["POST", "releases"],
      ["GET", "releases/1"],
    ] as const) {
      expect((await srv.api(method, `/api/sites/${site.name}/${path}`, { token: other.deployKey })).status).toBe(401);
      expect((await srv.api(method, `/api/sites/${site.name}/${path}`, { token: srv.token })).status).toBe(401);
    }
  });
});

describe("storage cap", () => {
  test("a promote over the cap is a 507 and live is untouched", async () => {
    const capped = await startServer({ env: { SINGLEPAGE_RELEASE_STORAGE_BYTES: "2000" } });
    try {
      const site = await capped.createSite();
      const r1 = await capped.api("PUT", `/api/sites/${site.name}/files?path=public/big.txt&slot=preview`, {
        token: site.deployKey,
        body: "x".repeat(5000),
      });
      expect(r1.status).toBe(200);
      const r = await capped.api("POST", `/api/sites/${site.name}/promote`, { token: site.deployKey });
      expect(r.status).toBe(507);
      expect(await r.json()).toEqual({ error: "release storage limit exceeded (2000 bytes)" });
      expect((await capped.fetch(site.name, "/big.txt")).status).toBe(404);
    } finally {
      await capped.stop();
    }
  });
});
