// /__events WebSocket: live-reload "change" frames, filtered "kv" frames, no log
// frames, and socket teardown.
//
// Absence is asserted without sleeps: frames on one socket arrive in order, and
// every broadcast for a request happens before its response, so after an
// awaited request we use a barrier (a later frame we know must arrive) and check
// what came before it.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, CookieJar, pollUntil, type TestServer, type CreatedSite, type Frame } from "./harness.ts";

let srv: TestServer;
beforeAll(async () => {
  srv = await startServer();
});
afterAll(() => srv?.stop());

const put = (site: string, key: string, body: string, init: RequestInit = {}) =>
  srv.fetch(site, `/__kv/${encodeURIComponent(key)}`, { method: "PUT", body, ...init });
const del = (site: string, key: string) => srv.fetch(site, `/__kv/${encodeURIComponent(key)}`, { method: "DELETE" });
const kvKeys = (frames: Frame[]) => frames.filter((f) => f.type === "kv").map((f) => f.data.key);

describe("live reload (change frames)", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("ev-reload");
  });

  test("uploading a public file sends { type: change, data: <browser path> }", async () => {
    const ws = await srv.events(s.name);
    await srv.upload(s.name, s.deployKey, "public/styles/main.css", "body{}");
    const f = await ws.next((x) => x.type === "change");
    expect((f as any).raw).toBe('{"type":"change","data":"/styles/main.css"}');
    // Same frame shape for non-CSS assets; the client decides CSS hot-swap vs reload.
    await srv.upload(s.name, s.deployKey, "public/index.html", "<p>hi</p>");
    expect(await ws.next((x) => x.type === "change")).toMatchObject({ type: "change", data: "/index.html" });
    await srv.upload(s.name, s.deployKey, "public/app.js", "1");
    expect((await ws.next((x) => x.type === "change")).data).toBe("/app.js");
    ws.close();
  });

  test("deleting a public file also sends a change frame", async () => {
    const ws = await srv.events(s.name);
    await srv.upload(s.name, s.deployKey, "public/gone.css", "x");
    await ws.next((x) => x.type === "change" && x.data === "/gone.css");
    await srv.deleteFile(s.name, s.deployKey, "public/gone.css");
    expect((await ws.next((x) => x.type === "change")).data).toBe("/gone.css");
    ws.close();
  });

  test("server/, cron/, singlepage.json and .env uploads send no change frame", async () => {
    const ws = await srv.events(s.name);
    await srv.upload(s.name, s.deployKey, "server/f.js", "export default () => 1;");
    await srv.upload(s.name, s.deployKey, "cron/j.js", "export default () => 1;");
    await srv.upload(s.name, s.deployKey, "singlepage.json", "{}");
    await srv.upload(s.name, s.deployKey, ".env", "A=1");
    await srv.deleteFile(s.name, s.deployKey, "server/f.js");
    const before = await ws.barrier(s.deployKey);
    expect(before).toEqual([]);
    ws.close();
  });

  // Un-normalised upload paths are rejected with 400 (see api.test.ts
  // "uploads"), so there is nothing to announce.
  test("a leading-slash upload path is refused and sends no change frame", async () => {
    const ws = await srv.events(s.name);
    expect((await srv.putFile(s.name, s.deployKey, "/public/slashed.css", "x")).status).toBe(400);
    expect(await ws.barrier(s.deployKey)).toEqual([]);
    ws.close();
  });

  test("a dot-segment upload path is refused and sends no change frame", async () => {
    const ws = await srv.events(s.name);
    expect((await srv.putFile(s.name, s.deployKey, "public/a/../dotted.css", "x")).status).toBe(400);
    expect(await ws.barrier(s.deployKey)).toEqual([]);
    ws.close();
  });

  test("frames go to every socket of the site and no other site", async () => {
    const other = await srv.createSite("ev-other");
    const w1 = await srv.events(s.name);
    const w2 = await srv.events(s.name);
    const wo = await srv.events(other.name);
    await srv.upload(s.name, s.deployKey, "public/both.txt", "x");
    expect((await w1.next((x) => x.type === "change")).data).toBe("/both.txt");
    expect((await w2.next((x) => x.type === "change")).data).toBe("/both.txt");
    expect(await wo.barrier(other.deployKey)).toEqual([]);
    for (const w of [w1, w2, wo]) w.close();
  });
});

describe("kv frames", () => {
  let s: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("ev-kv");
    await srv.upload(
      s.name,
      s.deployKey,
      "server/write.js",
      `export default (req, ctx) => {
        const op = req.query.op;
        if (op === "private") ctx.kv.set(req.query.k, "hidden", { class: "private" });
        if (op === "readonly") ctx.kv.set(req.query.k, { cfg: true }, { class: "readonly" });
        if (op === "set") ctx.kv.set(req.query.k, { from: "server" });
        if (op === "hide") ctx.kv.setClass(req.query.k, "private");
        if (op === "remove") ctx.kv.remove(req.query.k);
        if (op === "user") ctx.user.kv.set(req.query.k, 1);
        return "ok";
      };`,
    );
  });

  test("set and delete frame shapes", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["shape:*"]);
    await put(s.name, "shape:a", '{"n":1}');
    const set = await ws.next((f) => f.type === "kv");
    expect((set as any).raw).toBe('{"type":"kv","data":{"key":"shape:a","action":"set","value":{"n":1}}}');
    await del(s.name, "shape:a");
    const d = await ws.next((f) => f.type === "kv");
    expect((d as any).raw).toBe('{"type":"kv","data":{"key":"shape:a","action":"delete"}}');
    // The stored JSON text is sent as written, not re-serialised.
    await put(s.name, "shape:b", ' {"b": 1.50, "a": [] } ');
    expect((await ws.next((f) => f.type === "kv") as any).raw).toBe('{"type":"kv","data":{"key":"shape:b","action":"set","value": {"b": 1.50, "a": [] } }}');
    ws.close();
  });

  test("deleting an absent key broadcasts nothing", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["*"]);
    await del(s.name, "never-set");
    await srv.fn(s.name, "/write?op=remove&k=never-set-either");
    expect((await ws.sync()).filter((f) => f.type === "kv")).toEqual([]);
    ws.close();
  });

  test("a socket that never subscribed gets no kv frames", async () => {
    const ws = await srv.events(s.name);
    await put(s.name, "nobody", "1");
    expect(await ws.barrier(s.deployKey)).toEqual([]);
    ws.close();
  });

  test("exact, prefix and wildcard patterns are filtered server-side", async () => {
    const exact = await srv.events(s.name);
    const prefix = await srv.events(s.name);
    const all = await srv.events(s.name);
    await exact.subscribe(["room"]);
    await prefix.subscribe(["room:*"]);
    await all.subscribe(["*"]);

    for (const k of ["room", "room:1", "roomy", "other", "room:"]) await put(s.name, k, "1");
    const exactGot = kvKeys(await exact.sync());
    const prefixGot = kvKeys(await prefix.sync());
    const allGot = kvKeys(await all.sync()).filter((k) => !k.startsWith("__sync:"));
    expect(exactGot).toEqual(["room"]);
    expect(prefixGot).toEqual(["room:1", "room:"]);
    expect(allGot).toEqual(["room", "room:1", "roomy", "other", "room:"]);
    for (const w of [exact, prefix, all]) w.close();
  });

  test("a new sub message replaces the previous patterns", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["first"]);
    await ws.subscribe(["second"]);
    await put(s.name, "first", "1");
    await put(s.name, "second", "1");
    expect(kvKeys(await ws.sync())).toEqual(["second"]);
    ws.close();
  });

  test("malformed and unknown client messages are ignored", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["keep"]);
    for (const m of ["not json", "{}", '{"type":"sub"}', '{"type":"sub","patterns":"keep"}', '{"type":"other","patterns":[]}', "null", "[]"]) {
      ws.send(m);
    }
    // Non-string patterns are dropped, the rest applied.
    await put(s.name, "keep", "1");
    expect(kvKeys(await ws.sync())).toEqual(["keep"]);
    ws.send({ type: "sub", patterns: [1, null, "num", { x: 1 }, ws.sentinel] });
    await ws.sync();
    await put(s.name, "keep", "2");
    await put(s.name, "num", "2");
    expect(kvKeys(await ws.sync())).toEqual(["num"]);
    expect(ws.closed).toBeNull();
    ws.close();
  });

  test("private keys are never broadcast, even to '*'", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["*"]);
    await srv.fn(s.name, "/write?op=private&k=p1");
    await put(s.name, "p2", "1");
    await srv.fn(s.name, "/write?op=hide&k=p2"); // reclassify, then...
    await srv.fn(s.name, "/write?op=set&k=p2"); // ...a plain set keeps it private
    await srv.fn(s.name, "/write?op=remove&k=p2"); // deleting a private key: no frame
    await srv.fetch(s.name, "/__me/kv/mine", { method: "PUT", body: "1" }); // per-user: private
    await srv.fn(s.name, "/write?op=user&k=fromfn");
    await srv.fn(s.name, "/write?op=readonly&k=ro"); // readonly IS broadcast
    const got = (await ws.sync()).filter((f) => f.type === "kv");
    expect(got.map((f) => f.data)).toEqual([
      { key: "p2", action: "set", value: 1 }, // before it was made private
      { key: "ro", action: "set", value: { cfg: true } },
    ]);
    ws.close();
  });

  test("server-side writes are broadcast with the parsed value", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["srv"]);
    await srv.fn(s.name, "/write?op=set&k=srv");
    await srv.fn(s.name, "/write?op=remove&k=srv");
    expect((await ws.sync()).map((f) => f.data)).toEqual([
      { key: "srv", action: "set", value: { from: "server" } },
      { key: "srv", action: "delete" },
    ]);
    ws.close();
  });

  test("rejected writes broadcast nothing", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["*"]);
    await srv.fn(s.name, "/write?op=readonly&k=locked");
    await ws.sync();
    expect((await put(s.name, "locked", "1")).status).toBe(403);
    expect((await put(s.name, "toolarge", "a".repeat(256 * 1024 + 1))).status).toBe(413);
    expect((await put(s.name, "user:x:y", "1")).status).toBe(404);
    expect(kvKeys(await ws.sync())).toEqual([]);
    ws.close();
  });

  test("kv frames don't cross sites", async () => {
    const other = await srv.createSite("ev-kv-other");
    const ws = await srv.events(other.name);
    await ws.subscribe(["*"]);
    await put(s.name, "cross", "1");
    expect(kvKeys(await ws.sync())).toEqual([]);
    ws.close();
  });
});

describe("logs", () => {
  test("console output from server code is never sent to pages, only kept for the logs API", async () => {
    const s = await srv.createSite("ev-log");
    await srv.upload(
      s.name,
      s.deployKey,
      "server/log.js",
      `export default (req, ctx) => {
        console.log("hello", { a: 1 }, 2, [3]);
        ctx.console.warn("careful");
        console.error("bad");
        console.info("info is log");
        console.log(undefined, null, true);
        return "done";
      };`,
    );
    const ws = await srv.events(s.name); // no subscription needed
    expect(await (await srv.fn(s.name, "/log")).json()).toBe("done");
    // Server code may log what visitors must not see.
    expect((await ws.barrier(s.deployKey)).filter((f) => f.type === "log")).toEqual([]);
    const r = await srv.api("GET", `/api/sites/${s.name}/logs`, { token: s.deployKey });
    expect(r.status).toBe(200);
    const { logs } = (await r.json()) as { logs: { id: number; ts: number; source: string; level: string; message: string }[] };
    expect(logs.map(({ source, level, message }) => ({ source, level, message }))).toEqual([
      { source: "server/log.js", level: "log", message: 'hello {"a":1} 2 [3]' },
      { source: "server/log.js", level: "warn", message: "careful" },
      { source: "server/log.js", level: "error", message: "bad" },
      { source: "server/log.js", level: "log", message: "info is log" },
      { source: "server/log.js", level: "log", message: "undefined null true" },
    ]);
    for (const l of logs) {
      expect(Object.keys(l).sort()).toEqual(["id", "level", "message", "source", "ts"]);
      expect(Math.abs(l.ts - Date.now())).toBeLessThan(60_000);
    }
    ws.close();
  });
});

describe("teardown", () => {
  test("deleting the site closes its sockets with 4000 'site deleted'", async () => {
    const s = await srv.createSite("ev-doomed");
    const keep = await srv.createSite("ev-survivor");
    const w1 = await srv.events(s.name);
    const w2 = await srv.events(s.name);
    const survivor = await srv.events(keep.name);
    await srv.deleteSite(s.name);
    expect(await w1.waitClosed()).toEqual({ code: 4000, reason: "site deleted" });
    expect(await w2.waitClosed()).toEqual({ code: 4000, reason: "site deleted" });
    await survivor.subscribe(["x"]); // still alive and working
    expect(survivor.closed).toBeNull();
    survivor.close();
  });

  test("a socket opened with the site's cookie is unaffected by identity", async () => {
    const s = await srv.createSite("ev-cookie");
    const jar = new CookieJar();
    await srv.fetch(s.name, "/", { jar });
    const ws = await srv.events(s.name, { cookie: jar.header() });
    await ws.subscribe(["k"]);
    await put(s.name, "k", "1");
    expect(kvKeys(await ws.sync())).toEqual(["k"]);
    ws.close();
  });
});

/** A raw handshake (the connection closes after the response). */
const handshake = (server: TestServer, site: string, headers: Record<string, string> = {}) =>
  server.raw(site, "GET", "/__events", {
    headers: {
      Upgrade: "websocket",
      Connection: "Upgrade, close",
      "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ==",
      "Sec-WebSocket-Version": "13",
      ...headers,
    },
  });

describe("Origin check", () => {
  let s: CreatedSite;
  let other: CreatedSite;
  beforeAll(async () => {
    s = await srv.createSite("ev-origin");
    other = await srv.createSite("ev-origin-other");
  });

  test("a page of the site itself may connect (any port, http or https)", async () => {
    for (const origin of [`http://${s.name}.localhost:${srv.port}`, `https://${s.name}.localhost`, `http://${s.name.toUpperCase()}.LOCALHOST:1`]) {
      const ws = await srv.events(s.name, { origin });
      await ws.subscribe(["k"]);
      ws.close();
    }
  });

  test("no Origin (a non-browser client) may connect", async () => {
    const ws = await srv.events(s.name);
    await ws.subscribe(["k"]);
    ws.close();
  });

  test("another site, the apex, a foreign host, null and other schemes are 403", async () => {
    for (const origin of [
      `http://${other.name}.localhost:${srv.port}`,
      `http://localhost:${srv.port}`,
      "https://evil.example",
      `http://${s.name}.localhost.evil.example`,
      "null",
      `file://${s.name}.localhost`,
      "not a url",
    ]) {
      const r = await handshake(srv, s.name, { Origin: origin });
      expect([origin, r.status]).toEqual([origin, 403]);
      expect(JSON.parse(r.text)).toEqual({ error: "origin not allowed" });
    }
  });
});

describe("inbound message limit", () => {
  test("a message over 64 KiB closes the socket", async () => {
    const s = await srv.createSite("ev-big-msg");
    const ok = await srv.events(s.name);
    ok.send({ type: "sub", patterns: ["x".repeat(60 * 1024)] });
    await ok.subscribe(["k"]); // still open after a large but allowed message
    ok.send("x".repeat(65 * 1024));
    expect(await ok.waitClosed()).toEqual({ code: 1009, reason: "message too big" });
  });
});

describe("socket caps", () => {
  let capped: TestServer;
  beforeAll(async () => {
    capped = await startServer({ env: { SINGLEPAGE_EVENTS_MAX_PER_IP: "2", SINGLEPAGE_EVENTS_MAX_PER_SITE: "3" } });
  });
  afterAll(() => capped?.stop());

  test("per client address (across sites) and per site", async () => {
    const a = await capped.createSite("ev-cap-a");
    const b = await capped.createSite("ev-cap-b");
    const from = (ip: string) => ({ "x-forwarded-for": ip });
    const a1 = await capped.events(a.name, from("203.0.113.1"));
    const b1 = await capped.events(b.name, from("203.0.113.1"));
    const third = await handshake(capped, a.name, from("203.0.113.1"));
    expect(third.status).toBe(429);
    expect(JSON.parse(third.text)).toEqual({ error: "too many event connections from this address" });

    const a2 = await capped.events(a.name, from("203.0.113.2"));
    const a3 = await capped.events(a.name, from("203.0.113.3"));
    const full = await handshake(capped, a.name, from("203.0.113.4"));
    expect(full.status).toBe(503);
    expect(JSON.parse(full.text)).toEqual({ error: "too many event connections for this site" });
    // Site b still has room.
    const b2 = await capped.events(b.name, from("203.0.113.4"));

    // Closing a socket frees its slots (once the server has seen the close).
    a1.close();
    await a1.waitClosed();
    const again = await pollUntil(() => capped.events(a.name, from("203.0.113.1")).catch(() => null), {
      what: "a freed slot",
    });
    for (const w of [b1, a2, a3, b2, again]) w.close();
  });
});
