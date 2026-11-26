// Cron jobs scheduled from singlepage.json. Uses a every-second expression
// ("* * * * * *", croner's 6-field form) and observes runs through KV frames on
// /__events, so nothing sleeps.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { startServer, type TestServer, type CreatedSite, type EventSocket } from "./harness.ts";

const EVERY_SECOND = "* * * * * *";

let srv: TestServer;
beforeAll(async () => {
  // A zone far from UTC: schedules must not depend on the server's TZ.
  srv = await startServer({ env: { TZ: "Pacific/Chatham" } });
});
afterAll(() => srv?.stop());

/** A cron job that records each run under kv key `run:<name>`. */
const recorder = (name: string) => `export default (event, ctx) => {
  ctx.kv.set("run:${name}", { event, user: ctx.user, envA: ctx.env.A ?? null, n: (ctx.kv.get("run:${name}")?.n ?? 0) + 1 });
};`;

async function site(name: string): Promise<{ s: CreatedSite; ws: EventSocket }> {
  const s = await srv.createSite(name);
  const ws = await srv.events(s.name);
  await ws.subscribe(["run:*"]);
  return { s, ws };
}
const runFrame = (ws: EventSocket, job: string, timeoutMs = 4000) =>
  ws.next((f) => f.type === "kv" && f.data.key === `run:${job}`, timeoutMs);

describe("scheduling", () => {
  test("a job in singlepage.json runs with (event, ctx)", async () => {
    const { s, ws } = await site("cron-basic");
    await srv.upload(s.name, s.deployKey, ".env", "A=from-env\n");
    await srv.upload(s.name, s.deployKey, "cron/tick.js", recorder("tick"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { tick: EVERY_SECOND } }));
    const f = await runFrame(ws, "tick");
    const v = f.data.value;
    expect(Object.keys(v.event)).toEqual(["job", "scheduledAt"]);
    expect(v.event.job).toBe("tick");
    expect(Math.abs(v.event.scheduledAt - Date.now())).toBeLessThan(10_000);
    expect(v.user).toBeNull(); // no visitor in cron
    expect(v.envA).toBe("from-env");
    // And again, a second later.
    const g = await runFrame(ws, "tick");
    expect(g.data.value.n).toBeGreaterThan(v.n);
    ws.close();
  });

  test("uploading singlepage.json reschedules: removed jobs stop, new ones start", async () => {
    const { s, ws } = await site("cron-resched");
    await srv.upload(s.name, s.deployKey, "cron/old.js", recorder("old"));
    await srv.upload(s.name, s.deployKey, "cron/new.js", recorder("new"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { old: EVERY_SECOND } }));
    await runFrame(ws, "old");

    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { new: EVERY_SECOND } }));
    await runFrame(ws, "new");
    const mark = ws.cursor;
    await runFrame(ws, "new");
    await runFrame(ws, "new");
    // Between the first and third "new" runs (~2 s), "old" never ran.
    const olds = ws.frames.slice(mark).filter((f) => f.type === "kv" && f.data.key === "run:old");
    expect(olds).toEqual([]);
    ws.close();
  });

  test("an empty or invalid config unschedules everything", async () => {
    const { s, ws } = await site("cron-clear");
    await srv.upload(s.name, s.deployKey, "cron/j.js", recorder("j"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { j: EVERY_SECOND } }));
    await runFrame(ws, "j");
    await srv.upload(s.name, s.deployKey, "singlepage.json", "{ not json");
    // Prove it stopped without sleeping: schedule a different job and see 2 of its
    // runs with no "j" run after the first.
    await srv.upload(s.name, s.deployKey, "cron/probe.js", recorder("probe"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { probe: EVERY_SECOND } }));
    await runFrame(ws, "probe");
    const mark = ws.cursor;
    await runFrame(ws, "probe");
    expect(ws.frames.slice(mark).filter((f) => f.data?.key === "run:j")).toEqual([]);
    ws.close();
  });

  test("deleting singlepage.json unschedules", async () => {
    const { s, ws } = await site("cron-delcfg");
    await srv.upload(s.name, s.deployKey, "cron/j.js", recorder("j"));
    await srv.upload(s.name, s.deployKey, "cron/probe.js", recorder("probe"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { j: EVERY_SECOND } }));
    await runFrame(ws, "j");
    await srv.deleteFile(s.name, s.deployKey, "singlepage.json");
    // Then schedule only a probe job and check j stays silent.
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { probe: EVERY_SECOND } }));
    await runFrame(ws, "probe");
    const mark = ws.cursor;
    await runFrame(ws, "probe");
    expect(ws.frames.slice(mark).filter((f) => f.data?.key === "run:j")).toEqual([]);
    ws.close();
  });

  test("re-uploading a job's code takes effect on its next run", async () => {
    const { s, ws } = await site("cron-recode");
    await srv.upload(s.name, s.deployKey, "cron/v.js", `export default (e, ctx) => ctx.kv.set("run:v", "one");`);
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { v: EVERY_SECOND } }));
    expect((await runFrame(ws, "v")).data.value).toBe("one");
    await srv.upload(s.name, s.deployKey, "cron/v.js", `export default (e, ctx) => ctx.kv.set("run:v", "two");`);
    const f = await ws.next((x) => x.type === "kv" && x.data.key === "run:v" && x.data.value === "two", 4000);
    expect(f.data.value).toBe("two");
    ws.close();
  });
});

describe("errors", () => {
  test("an invalid expression is logged and doesn't stop the other jobs", async () => {
    const { s, ws } = await site("cron-invalid");
    await srv.upload(s.name, s.deployKey, "cron/good.js", recorder("good"));
    await srv.upload(s.name, s.deployKey, "cron/bad.js", recorder("bad"));
    await srv.upload(
      s.name,
      s.deployKey,
      "singlepage.json",
      JSON.stringify({ cron: { bad: "not a cron expression", empty: "   ", nonstring: 5, good: EVERY_SECOND } }),
    );
    // Each bad entry is logged once, in job-name order.
    const logs = [];
    for (let i = 0; i < 3; i++) logs.push((await ws.next((f) => f.type === "log")).data);
    for (const l of logs) expect([l.source, l.level]).toEqual(["cron", "error"]);
    expect(logs[0].message).toStartWith(`invalid cron expression for "bad": `);
    expect(logs[1].message).toStartWith(`invalid cron expression for "empty": `);
    expect(logs[2].message).toBe(`invalid cron expression for "nonstring": 5 is not a string`);
    await runFrame(ws, "good");
    // Nothing more is logged as the good job keeps running.
    const mark = ws.cursor;
    await runFrame(ws, "good");
    expect(ws.frames.slice(mark).filter((f) => f.type === "log")).toEqual([]);
    ws.close();
  });

  test("the documented forms are accepted: ?, @midnight, nicknames, L, #, W, 7 fields, ISO dates", async () => {
    const { s, ws } = await site("cron-forms");
    await srv.upload(s.name, s.deployKey, "cron/good.js", recorder("good"));
    await srv.upload(
      s.name,
      s.deployKey,
      "singlepage.json",
      JSON.stringify({
        cron: {
          a: "0 0 ? * MON",
          b: "? * * * *",
          c: "@midnight",
          d: "@WEEKLY",
          e: "0 0 0 1 1 * 2099",
          f: "0 0 L * *",
          g: "0 0 * * FRI#L",
          h: "2099-01-01T00:00:00",
          i: "0 0 15W * *",
          j: "0 0 * * MON#2",
          good: EVERY_SECOND,
        },
      }),
    );
    await runFrame(ws, "good");
    await runFrame(ws, "good");
    // No "invalid cron expression" line for any of them.
    expect(ws.frames.filter((f) => f.type === "log")).toEqual([]);
    ws.close();
  });

  test("an ISO 8601 date-time without an offset runs once, at that time in UTC", async () => {
    const { s, ws } = await site("cron-once");
    await srv.upload(s.name, s.deployKey, "cron/once.js", recorder("once"));
    await srv.upload(s.name, s.deployKey, "cron/probe.js", recorder("probe"));
    const at = new Date(Date.now() + 2500);
    const utc = at.toISOString().slice(0, 19); // YYYY-MM-DDTHH:MM:SS, no offset
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { once: utc, probe: EVERY_SECOND } }));
    const f = await runFrame(ws, "once", 6000);
    expect(Math.abs(f.data.value.event.scheduledAt - Math.floor(at.getTime() / 1000) * 1000)).toBeLessThan(1500);
    // Two more probe runs, and "once" stays done.
    await runFrame(ws, "probe");
    await runFrame(ws, "probe");
    expect(ws.frames.filter((x) => x.type === "kv" && x.data.key === "run:once").length).toBe(1);
    ws.close();
  });

  test("a tick is skipped while the job's previous run is still going", async () => {
    const { s, ws } = await site("cron-protect");
    // Each run marks its start, then takes 2.5 s on an every-second schedule.
    await srv.upload(
      s.name,
      s.deployKey,
      "cron/slow.js",
      `export default async (e, ctx) => {
        ctx.kv.set("run:slow", { at: Date.now() });
        await new Promise((r) => setTimeout(r, 2500));
      };`,
    );
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { slow: EVERY_SECOND } }));
    const a = await runFrame(ws, "slow");
    const b = await runFrame(ws, "slow", 6000);
    // Unprotected, the next run would start a second later.
    expect(b.data.value.at - a.data.value.at).toBeGreaterThanOrEqual(2400);
    ws.close();
  });

  test("a scheduled job with no file logs 'not found' each tick", async () => {
    const { s, ws } = await site("cron-ghost");
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { ghost: EVERY_SECOND } }));
    const log = await ws.next((f) => f.type === "log", 4000);
    expect(log.data).toMatchObject({ source: "cron/ghost.js", level: "error", message: 'cron "ghost" failed: not found' });
    ws.close();
  });

  test("a throwing job logs its error and keeps its schedule", async () => {
    const { s, ws } = await site("cron-throw");
    await srv.upload(s.name, s.deployKey, "cron/boom.js", `export default () => { throw new Error("kaboom"); };`);
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { boom: EVERY_SECOND } }));
    const a = await ws.next((f) => f.type === "log", 4000);
    expect(a.data).toMatchObject({ source: "cron/boom.js", level: "error", message: 'cron "boom" failed: kaboom' });
    const b = await ws.next((f) => f.type === "log", 4000);
    expect(b.data.message).toBe('cron "boom" failed: kaboom');
    ws.close();
  });

  test("console output from a job is logged with the job's source", async () => {
    const { s, ws } = await site("cron-console");
    await srv.upload(s.name, s.deployKey, "cron/talk.js", `export default (e) => console.log("ran", e.job);`);
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { talk: EVERY_SECOND } }));
    const log = await ws.next((f) => f.type === "log", 4000);
    expect(log.data).toMatchObject({ source: "cron/talk.js", level: "log", message: "ran talk" });
    ws.close();
  });
});

describe("lifecycle", () => {
  test("jobs are scheduled at boot from sites already on disk", async () => {
    const own = await startServer();
    try {
      const s = await own.createSite("cron-boot");
      await own.upload(s.name, s.deployKey, "cron/b.js", recorder("b"));
      await own.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { b: EVERY_SECOND } }));
      await own.restart();
      const ws = await own.events(s.name);
      await ws.subscribe(["run:*"]);
      const f = await ws.next((x) => x.type === "kv" && x.data.key === "run:b", 4000);
      expect(f.data.value.event.job).toBe("b");
      ws.close();
    } finally {
      await own.stop();
    }
  });

  test("deleting a site stops its jobs (a recreated site of that name stays quiet)", async () => {
    const { s, ws } = await site("cron-deleted");
    await srv.upload(s.name, s.deployKey, "cron/zombie.js", recorder("zombie"));
    await srv.upload(s.name, s.deployKey, "singlepage.json", JSON.stringify({ cron: { zombie: EVERY_SECOND } }));
    await runFrame(ws, "zombie");
    await srv.deleteSite(s.name);
    await ws.waitClosed();

    const again = await srv.createSite("cron-deleted");
    expect(again.name).toBe(s.name);
    const ws2 = await srv.events(again.name);
    await ws2.subscribe(["run:*"]);
    await srv.upload(again.name, again.deployKey, "cron/probe.js", recorder("probe"));
    await srv.upload(again.name, again.deployKey, "singlepage.json", JSON.stringify({ cron: { probe: EVERY_SECOND } }));
    await ws2.next((x) => x.type === "kv" && x.data.key === "run:probe", 4000);
    const mark = ws2.cursor;
    await ws2.next((x) => x.type === "kv" && x.data.key === "run:probe", 4000);
    // A surviving old schedule would either write run:zombie or (with the file
    // gone) log 'cron "zombie" failed: not found' on the new site.
    expect(ws2.frames.filter((f) => f.data?.key === "run:zombie" || String(f.data?.message ?? "").includes("zombie"))).toEqual([]);
    expect(mark).toBeGreaterThan(0);
    expect((await srv.fetch(again.name, "/__kv/run:zombie")).status).toBe(404);
    ws2.close();
  });
});
