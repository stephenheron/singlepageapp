// Sandbox resource limits and the request body cap.
//
// The 60 s per-request deadline is not tunable, so tests that need it only run
// with CONFORMANCE_SLOW=1.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, SLOW, REPO_ROOT, DEFAULT_CMD, ADMIN_TOKEN, type TestServer, type CreatedSite } from "./harness.ts";

let srv: TestServer;
let s: CreatedSite;
beforeAll(async () => {
  srv = await startServer({ env: { SINGLEPAGE_MAX_BODY_BYTES: "4096" } });
  s = await srv.createSite("limits");
});
afterAll(() => srv?.stop());

const up = (path: string, src: string) => srv.upload(s.name, s.deployKey, path, src);

describe("memory (64 MB heap per context)", () => {
  test("allocating without bound is a 500 'out of memory', and the handler recovers", async () => {
    await up(
      "server/oom.js",
      `export default (req) => {
        if (req.query.small) return "small ok";
        const a = []; for (;;) a.push(new Array(100000).fill(1));
      };`,
    );
    const r = await srv.fn(s.name, "/oom");
    expect(r.status).toBe(500);
    expect(r.headers.get("content-type")).toBe("application/json");
    expect(await r.json()).toEqual({ error: "out of memory" });
    // Same handler, fresh call: works.
    expect(await (await srv.fn(s.name, "/oom?small=1")).json()).toBe("small ok");
  });

  test("a large-but-bounded allocation under the limit succeeds", async () => {
    await up("server/alloc.js", `export default () => { const a = new Uint8Array(32 * 1024 * 1024); a[a.length - 1] = 7; return a[a.length - 1]; };`);
    expect(await (await srv.fn(s.name, "/alloc")).json()).toBe(7);
  });

  test("an allocation over the limit fails", async () => {
    await up("server/alloc-big.js", `export default () => { const a = new Uint8Array(80 * 1024 * 1024); return a.length; };`);
    const r = await srv.fn(s.name, "/alloc-big");
    expect(r.status).toBe(500);
    expect((await r.json()).error).toBe("out of memory");
  });
});

describe("stack (1 MB)", () => {
  test("unbounded recursion is a 500 'stack overflow'", async () => {
    await up("server/recurse.js", `function f(n) { return f(n + 1) + 1; } export default () => f(0);`);
    const r = await srv.fn(s.name, "/recurse");
    expect(r.status).toBe(500);
    expect(await r.json()).toEqual({ error: "stack overflow" });
  });

  test("moderate recursion depth works", async () => {
    await up("server/recurse-ok.js", `function f(n) { return n === 0 ? 0 : f(n - 1) + 1; } export default () => f(1000);`);
    expect(await (await srv.fn(s.name, "/recurse-ok")).json()).toBe(1000);
  });
});

describe("contexts per handler (8)", () => {
  test("at most 8 calls to one handler run at once; the rest wait and still succeed", async () => {
    // Each call reports when it ran. (Not read-modify-write bookkeeping in KV:
    // the contexts run on parallel threads, so that would race.) A
    // waiting call starts on a context only after the call before it there has
    // returned, so with half-open [t0, t1) intervals the count is exact.
    await up(
      "server/slot.js",
      `export default async (req) => {
        const t0 = Date.now();
        await new Promise((r) => setTimeout(r, 400));
        return { n: Number(req.query.n), t0, t1: Date.now() };
      };`,
    );
    const rs = await Promise.all(Array.from({ length: 12 }, (_, i) => srv.fn(s.name, `/slot?n=${i}`)));
    expect(rs.map((r) => r.status)).toEqual(Array(12).fill(200));
    const runs = (await Promise.all(rs.map((r) => r.json()))) as { n: number; t0: number; t1: number }[];
    expect(runs.map((r) => r.n).sort((a, b) => a - b)).toEqual(Array.from({ length: 12 }, (_, i) => i));
    const maxActive = Math.max(...runs.map((a) => runs.filter((b) => b.t0 <= a.t0 && a.t0 < b.t1).length));
    expect(maxActive).toBe(8);
  });
});

describe("request body cap (SINGLEPAGE_MAX_BODY_BYTES)", () => {
  test("an oversized upload is rejected with 413 before any handler", async () => {
    const r = await srv.putFile(s.name, s.deployKey, "public/big.txt", "x".repeat(5000));
    expect(r.status).toBe(413);
    // QUIRK: Bun's own 413: empty body, no content-type, connection closed.
    expect(await r.text()).toBe("");
    expect(r.headers.get("content-type")).toBeNull();
    expect((await srv.fetch(s.name, "/big.txt")).status).toBe(404);
  });

  test("applies to every route (kv, fn, api) and is checked against the declared length", async () => {
    const big = "x".repeat(5000);
    expect((await srv.fetch(s.name, "/__kv/k", { method: "PUT", body: big })).status).toBe(413);
    expect((await srv.fn(s.name, "/anything", { method: "POST", body: big })).status).toBe(413);
    expect((await srv.api("POST", "/api/sites", { token: srv.token, body: big })).status).toBe(413);
    const liar = await srv.raw(s.name, "PUT", "/__kv/k", { headers: { "Content-Length": "5000" }, body: "1" });
    expect(liar.status).toBe(413);
  });

  test("a body at the cap is accepted", async () => {
    expect((await srv.putFile(s.name, s.deployKey, "public/ok.txt", "x".repeat(4096))).status).toBe(200);
  });
});

describe("configuration", () => {
  for (const [name, value, expected] of [
    ["SINGLEPAGE_RL_FN_RPS", "abc", "a positive number of requests per second"],
    ["SINGLEPAGE_RL_WRITE_BURST", "0", "a positive integer"],
    ["SINGLEPAGE_MAX_SITE_KV_BYTES", "5MB", "a non-negative integer"],
    ["SINGLEPAGE_MAX_BODY_BYTES", "1e3", "a non-negative integer number of bytes"],
    ["PORT", "http", "an integer port in 0..=65535"],
  ] as const) {
    test(`an invalid ${name} stops the server with a message naming it`, async () => {
      const cmd = process.env.CONFORMANCE_SERVER_CMD ?? DEFAULT_CMD;
      const proc = Bun.spawn(["sh", "-c", `exec ${cmd}`], {
        cwd: REPO_ROOT,
        env: { ...process.env, PORT: "0", SINGLEPAGE_APP_TOKEN: ADMIN_TOKEN, [name]: value },
        stdout: "pipe",
        stderr: "pipe",
      });
      expect(await proc.exited).toBe(1);
      const stderr = await new Response(proc.stderr as ReadableStream).text();
      expect(stderr.trim()).toBe(`${name}="${value}" is invalid: expected ${expected}`);
    });
  }
});

describe.skipIf(!SLOW)("60 s deadline [CONFORMANCE_SLOW]", () => {
  test(
    "a CPU-bound infinite loop is interrupted: 504 { error: interrupted }",
    async () => {
      await up("server/spin.js", `export default (req) => { if (req.query.ok) return "ok"; for (;;) {} };`);
      const t0 = Date.now();
      const r = await srv.fn(s.name, "/spin");
      const took = Date.now() - t0;
      expect(r.status).toBe(504);
      expect(r.headers.get("content-type")).toBe("application/json");
      expect(await r.json()).toEqual({ error: "interrupted" });
      expect(took).toBeGreaterThanOrEqual(59_000);
      expect(took).toBeLessThan(70_000);
      // The handler still works afterwards.
      expect(await (await srv.fn(s.name, "/spin?ok=1")).json()).toBe("ok");
    },
    90_000,
  );

  test(
    "a handler awaiting forever answers 504 deadline exceeded at 60 s",
    async () => {
      await up("server/forever.js", `export default () => new Promise(() => {});`);
      const t0 = Date.now();
      const outcome = await srv
        .raw(s.name, "GET", "/__fn/forever")
        .then((r) => `status ${r.status} ${r.text}`)
        .catch((e: Error) => `dropped: ${e.message}`);
      const took = Date.now() - t0;
      expect(outcome).toBe('status 504 {"error":"deadline exceeded"}');
      expect(took).toBeGreaterThanOrEqual(59_000);
      expect(took).toBeLessThan(70_000);
    },
    90_000,
  );
});
