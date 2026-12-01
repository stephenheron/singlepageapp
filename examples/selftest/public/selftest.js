// Runs every check against this site and renders the results. Automation can
// read `window.selftest` ({ done, passed, failed, results }) once `done` is true.
import { kv, fn, user } from "/__inject.js";

// ---- helpers -----------------------------------------------------------------

const j = (v) => JSON.stringify(v);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function eq(got, want, what = "value") {
  if (j(got) !== j(want)) throw new Error(`${what}: expected ${j(want)}, got ${j(got)}`);
}
function ok(cond, msg) {
  if (!cond) throw new Error(msg);
}

// fetch, read the body once, parse JSON when it is JSON.
async function req(path, init = {}) {
  const r = await fetch(path, { cache: "no-store", ...init });
  const text = await r.text();
  let json;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: r.status, headers: r.headers, text, json, url: r.url, redirected: r.redirected };
}
const kvPath = (key) => `/__kv/${encodeURIComponent(key)}`;
const mePath = (key) => `/__me/kv/${encodeURIComponent(key)}`;
const put = (path, body) => req(path, { method: "PUT", body });
const serverKv = (body) => fn.post("kv", body);

async function waitFor(pred, ms, what) {
  const t0 = Date.now();
  for (;;) {
    const v = pred();
    if (v) return v;
    if (Date.now() - t0 > ms) throw new Error(`timed out after ${ms} ms waiting for ${what}`);
    await sleep(100);
  }
}

// Subscribe through the injected client. Resolves once subscribed with
// { event }: a promise for the first matching change. (Wrapped, because
// awaiting an async function that returns a bare promise would wait for the
// event itself.) The subscription travels over the page's WebSocket, so give
// it a moment to reach the server before the caller writes.
async function listen(pattern, match = () => true, ms = 8000) {
  let off;
  const event = new Promise((resolve, reject) => {
    const t = setTimeout(() => {
      off();
      reject(new Error(`no kv event for "${pattern}" within ${ms} ms`));
    }, ms);
    off = kv.subscribe(pattern, (e) => {
      if (!match(e)) return;
      clearTimeout(t);
      off();
      resolve(e);
    });
  });
  await sleep(400);
  return { event };
}

// A raw /__events socket of our own, to see exactly what the server sends.
function openEvents(patterns) {
  return new Promise((resolve, reject) => {
    const proto = location.protocol === "https:" ? "wss" : "ws";
    const ws = new WebSocket(`${proto}://${location.host}/__events`);
    const frames = [];
    ws.onmessage = (e) => frames.push(JSON.parse(e.data));
    ws.onerror = () => reject(new Error("events socket failed to open"));
    ws.onopen = async () => {
      if (patterns) ws.send(j({ type: "sub", patterns }));
      await sleep(400);
      resolve({ frames, close: () => ws.close() });
    };
  });
}

// ---- the checks --------------------------------------------------------------

const RUN = `t:${Math.random().toString(36).slice(2, 8)}:`; // this run's key prefix
const userKeys = new Set(); // per-visitor keys to clean up
const tests = [];
const test = (group, name, run) => tests.push({ group, name, run });

// Static files
test("Static files", "home page gets the injected client", async () => {
  const r = await req("/");
  eq(r.status, 200, "status");
  ok(r.headers.get("content-type").startsWith("text/html"), `content-type ${r.headers.get("content-type")}`);
  ok(r.text.includes('<script type="module" src="/__inject.js"></script>'), "no inject tag in /");
});
test("Static files", "files are served with their content type", async () => {
  for (const [path, want] of [["/style.css", "text/css"], ["/data.json", "application/json"], ["/selftest.js", "javascript"]]) {
    const ct = (await req(path)).headers.get("content-type");
    ok(ct && ct.includes(want), `${path}: content-type ${ct}, wanted ${want}`);
  }
});
test("Static files", "ETag + no-cache, and 304 on a matching If-None-Match", async () => {
  const r = await req("/style.css");
  eq(r.headers.get("cache-control"), "no-cache", "cache-control");
  const etag = r.headers.get("etag");
  ok(/^"[^"]+"$/.test(etag ?? ""), `etag ${etag}`);
  eq((await req("/style.css", { headers: { "If-None-Match": etag } })).status, 304, "conditional status");
});
test("Static files", "HEAD returns headers without a body", async () => {
  const r = await req("/data.json", { method: "HEAD" });
  eq([r.status, r.text], [200, ""], "status, body");
});
test("Static files", "/sub redirects to /sub/", async () => {
  const raw = await fetch("/sub", { redirect: "manual", cache: "no-store" });
  eq(raw.type, "opaqueredirect", "first response");
  const r = await req("/sub");
  ok(r.redirected && r.url.endsWith("/sub/"), `landed on ${r.url}`);
  ok(r.text.includes("sub page"), "sub page body");
});
test("Static files", "a missing file is a JSON 404", async () => {
  const r = await req("/nope.txt");
  eq([r.status, r.json], [404, { error: "not found" }], "status, body");
});
test("Static files", "secrets, config and server code are never served", async () => {
  for (const path of ["/.env", "/.singlepage.credentials.json", "/singlepage.json", "/server/echo.js", "/cron/tick.js"]) {
    eq((await req(path)).status, 404, path);
  }
});

// Shared key/value store
test("KV store", "set/get round-trips JSON values", async () => {
  const values = { obj: { a: 1, b: [true, null] }, arr: [1, "two", { three: 3 }], str: "héllo ✓", num: 4.5, bool: false };
  for (const [k, v] of Object.entries(values)) {
    await kv.set(RUN + k, v);
    eq(await kv.get(RUN + k), v, k);
  }
});
test("KV store", "keys() lists what was set", async () => {
  const keys = await kv.keys();
  for (const k of ["obj", "arr", "str", "num", "bool"]) ok(keys.includes(RUN + k), `missing ${RUN + k}`);
});
test("KV store", "remove() deletes", async () => {
  await kv.remove(RUN + "num");
  eq(await kv.get(RUN + "num"), null, "after remove");
  eq((await req(kvPath(RUN + "num"))).status, 404, "raw GET status");
});
test("KV store", "keys with spaces, slashes and unicode", async () => {
  const key = `${RUN}a b/c?d#é✓`;
  await kv.set(key, 1);
  eq(await kv.get(key), 1, key);
});
test("KV store", "a non-JSON body is refused with 400", async () => {
  const r = await put(kvPath(RUN + "bad"), "not json");
  eq([r.status, r.json], [400, { error: "value must be JSON" }], "status, body");
});
test("KV store", "values over 256 KB are refused with 413", async () => {
  const r = await put(kvPath(RUN + "big"), j("x".repeat(300_000)));
  eq([r.status, r.json], [413, { error: "value too large" }], "status, body");
});

// Visibility classes
test("Visibility classes", "server sets private, readonly and readwrite keys", async () => {
  await serverKv({ op: "set", key: RUN + "secret", value: "s3cret", class: "private" });
  await serverKv({ op: "set", key: RUN + "config", value: { theme: "dark" }, class: "readonly" });
  await serverKv({ op: "set", key: RUN + "open", value: 1, class: "readwrite" });
});
test("Visibility classes", "private keys look absent to the browser", async () => {
  const key = RUN + "secret";
  eq(await kv.get(key), null, "kv.get");
  ok(!(await kv.keys()).includes(key), "listed in kv.keys()");
  eq((await put(kvPath(key), j("overwritten"))).status, 404, "PUT status");
  eq((await req(kvPath(key), { method: "DELETE" })).status, 404, "DELETE status");
  eq((await serverKv({ op: "get", key })).value, "s3cret", "server value after browser writes");
});
test("Visibility classes", "readonly keys: browser reads, writes are 403", async () => {
  const key = RUN + "config";
  eq(await kv.get(key), { theme: "dark" }, "kv.get");
  for (const method of ["PUT", "DELETE"]) {
    const r = await req(kvPath(key), { method, body: method === "PUT" ? "{}" : undefined });
    eq([r.status, r.json], [403, { error: "read-only key" }], method);
  }
});
test("Visibility classes", "readwrite keys are browser-writable", async () => {
  await kv.set(RUN + "open", 2);
  eq(await kv.get(RUN + "open"), 2, "after browser write");
});
test("Visibility classes", "a plain server set keeps the key's class", async () => {
  await serverKv({ op: "set", key: RUN + "config", value: { theme: "light" } });
  eq(await kv.get(RUN + "config"), { theme: "light" }, "new value");
  eq((await put(kvPath(RUN + "config"), "{}")).status, 403, "still readonly");
});
test("Visibility classes", "setClass reclassifies in place", async () => {
  await serverKv({ op: "setClass", key: RUN + "config", class: "private" });
  eq(await kv.get(RUN + "config"), null, "now private");
});

// Live updates
test("Live updates", "kv.on() receives a browser write", async () => {
  const key = RUN + "live";
  const { event } = await listen(key);
  await kv.set(key, { n: 1 });
  eq(await event, { key, action: "set", value: { n: 1 } }, "event");
});
test("Live updates", "a prefix subscription receives deletes", async () => {
  const key = RUN + "pre:x";
  await kv.set(key, 1);
  const { event } = await listen(RUN + "pre:*", (e) => e.action === "delete");
  await kv.remove(key);
  eq(await event, { key, action: "delete" }, "event");
});
test("Live updates", "server writes are broadcast", async () => {
  const key = RUN + "srv";
  const { event } = await listen(key);
  await serverKv({ op: "set", key, value: "from server", class: "readonly" });
  eq(await event, { key, action: "set", value: "from server" }, "event");
});
test("Live updates", "the server only sends subscribed keys", async () => {
  const ev = await openEvents([RUN + "only:*"]);
  try {
    await kv.set(RUN + "other", 1);
    await kv.set(RUN + "only:x", 2);
    const kvFrames = await waitFor(() => {
      const f = ev.frames.filter((f) => f.type === "kv");
      return f.length ? f : null;
    }, 5000, "a kv frame");
    eq(kvFrames.map((f) => f.data.key), [RUN + "only:x"], "keys received");
  } finally {
    ev.close();
  }
});
test("Live updates", "private keys are never broadcast", async () => {
  const ev = await openEvents(["*"]);
  try {
    await serverKv({ op: "set", key: RUN + "hush", value: "quiet", class: "private" });
    await kv.set(RUN + "barrier", 1);
    await waitFor(() => ev.frames.some((f) => f.type === "kv" && f.data.key === RUN + "barrier"), 5000, "the barrier key");
    const leaked = ev.frames.filter((f) => f.type === "kv" && f.data.key === RUN + "hush");
    eq(leaked.length, 0, "private frames");
  } finally {
    ev.close();
  }
});

// Per-visitor identity and store
let myId;
test("Visitors", "user.id() is a stable string", async () => {
  myId = await user.id();
  ok(typeof myId === "string" && myId.length >= 8, `id ${j(myId)}`);
  eq(await user.id(), myId, "second call");
});
test("Visitors", "the identity cookie is HttpOnly", async () => {
  ok(!document.cookie.includes("sp_uid"), "sp_uid visible to page JS");
});
test("Visitors", "user.kv round-trips, lists and removes", async () => {
  const key = RUN + "cart";
  userKeys.add(key);
  await user.kv.set(key, ["apple", 2]);
  eq(await user.kv.get(key), ["apple", 2], "get");
  ok((await user.kv.keys()).includes(key), "listed");
  await user.kv.remove(key);
  eq(await user.kv.get(key), null, "after remove");
});
test("Visitors", "server functions see the same visitor (ctx.user)", async () => {
  const key = RUN + "pref";
  userKeys.add(key);
  await user.kv.set(key, { dark: true });
  const me = await fn.get("me", { key });
  eq([me.id, me.value], [myId, { dark: true }], "ctx.user.id, ctx.user.kv value");
});
test("Visitors", "server writes reach the visitor's store", async () => {
  const key = RUN + "fromServer";
  userKeys.add(key);
  await fn.post("me", { key, value: 42 });
  eq(await user.kv.get(key), 42, "user.kv.get");
});
test("Visitors", "another visitor gets a new id and can't see this data", async () => {
  const other = await req("/__me", { credentials: "omit" });
  ok(other.json?.id && other.json.id !== myId, `other id ${other.json?.id}`);
  eq((await req(mePath(RUN + "pref"), { credentials: "omit" })).status, 404, "other visitor reading pref");
});
test("Visitors", "per-visitor keys stay out of the shared store", async () => {
  ok(!(await kv.keys()).some((k) => k.startsWith("user:")), "user:* listed in kv.keys()");
  eq((await req(kvPath(`user:${myId}:${RUN}pref`))).status, 404, "raw shared GET");
});
test("Visitors", "user values over 256 KB are refused with 413", async () => {
  const r = await put(mePath(RUN + "big"), j("x".repeat(300_000)));
  eq([r.status, r.json], [413, { error: "value too large" }], "status, body");
});

// Server functions
test("Server functions", "server/index.js answers at /__fn", async () => {
  eq((await req("/__fn")).json, { index: true, method: "GET" }, "body");
});
test("Server functions", "GET: method, path and decoded query (last value wins)", async () => {
  const r = await req("/__fn/echo?a=1&a=2&b=x%20y", { headers: { "X-SelfTest": "hi" } });
  eq(
    [r.json.method, r.json.path, r.json.query, r.json.body, r.json.header, r.json.headerNamesLowercase],
    ["GET", "/__fn/echo", { a: "2", b: "x y" }, "", "hi", true],
    "method, path, query, body, header, lower-case names",
  );
});
test("Server functions", "POST: the JSON body arrives as a string (fn.post)", async () => {
  const r = await fn.post("echo", { x: 1 });
  eq([r.method, r.body], ["POST", '{"x":1}'], "method, body");
});
const returns = [
  ["text", 200, "text/plain", null, "plain text"],
  ["html", 200, "text/html", null, "<p>html</p>"],
  ["json-init", 202, "application/json", ["x-made", "yes"], '{"made":true}'],
  ["response", 203, null, ["x-kind", "response"], "from Response"],
  ["object", 201, "application/json", ["x-number", "42"], '{"created":true}'],
  ["object-string", 200, "text/plain", null, "string body"],
  ["object-empty", 204, null, null, ""],
  ["array", 200, "application/json", null, "[1,2,3]"],
];
for (const [kind, status, ct, header, body] of returns) {
  test("Server functions", `returns: ${kind}`, async () => {
    const r = await req(`/__fn/returns?kind=${kind}`);
    eq(r.status, status, "status");
    if (ct) ok((r.headers.get("content-type") ?? "").startsWith(ct), `content-type ${r.headers.get("content-type")}`);
    if (header) eq(r.headers.get(header[0]), header[1], header[0]);
    eq(r.text, body, "body");
  });
}
test("Server functions", "returns: several set-cookie headers", async () => {
  await req("/__fn/returns?kind=cookies");
  ok(document.cookie.includes("st_a=1") && document.cookie.includes("st_b=2"), `document.cookie: ${document.cookie}`);
  document.cookie = "st_a=; Max-Age=0; Path=/";
  document.cookie = "st_b=; Max-Age=0; Path=/";
});
test("Server functions", "an invalid status is a JSON 500", async () => {
  const r = await req("/__fn/returns?kind=bad-status");
  ok(r.status === 500 && typeof r.json?.error === "string", `${r.status} ${r.text}`);
});
test("Server functions", "an unknown function is a JSON 404", async () => {
  const r = await req("/__fn/nope");
  eq([r.status, r.json], [404, { error: "not found" }], "status, body");
});
for (const [kind, label] of [["", "an uncaught error"], ["reject", "a rejected promise"]]) {
  test("Server functions", `${label} is a JSON 500`, async () => {
    const r = await req(`/__fn/throw?kind=${kind}`);
    ok(r.status === 500 && typeof r.json?.error === "string", `${r.status} ${r.text}`);
  });
}
test("Server functions", "a stack overflow is contained", async () => {
  const r = await req("/__fn/throw?kind=stack");
  eq([r.status, r.json], [500, { error: "stack overflow" }], "status, body");
});
test("Server functions", "ctx.env reads .env (plain, quoted, literal $)", async () => {
  eq(await fn.get("env"), { plain: true, doubleQuoted: true, singleQuoted: true, absentIsUndefined: true, readOnly: true }, "checks");
});

let fetched;
test("Outbound fetch", "a public host is reachable", async () => {
  fetched = await fn.get("fetch");
  eq([fetched.public.status, fetched.public.ok, fetched.public.hasTitle], [200, true, true], "status, ok, body");
});
test("Outbound fetch", "loopback, private and metadata hosts are blocked", async () => {
  ok(fetched, "previous check did not run");
  const notBlocked = Object.entries(fetched.blocked).filter(([, msg]) => msg.startsWith("NOT BLOCKED"));
  eq(notBlocked, [], "reachable private hosts");
});

test("Sandbox APIs", "web and node APIs (from a bundled TypeScript function)", async () => {
  const results = await fn.get("webapi");
  return Object.entries(results).map(([name, r]) => ({ name, ok: r.ok, detail: r.ok ? "" : `got ${r.got}` }));
});

test("Logs", "console output is not sent to pages", async () => {
  const ev = await openEvents();
  try {
    const token = RUN + "log";
    await fn.get("log", { token });
    // Server code may log what visitors must not see: read logs with
    // `singlepage logs`, never from the page's event stream.
    await sleep(1500);
    eq(ev.frames.filter((f) => f.type === "log"), [], "log frames");
  } finally {
    ev.close();
  }
});

// Cron
let tick;
test("Cron", "the 10-second job has run recently", async () => {
  tick = await kv.get("cron:tick");
  ok(tick, "cron:tick not set: has the job run yet?");
  eq([tick.job, tick.userIsNull], ["tick", true], "job, ctx.user === null");
  ok(Date.now() - tick.ranAt < 30_000, `last run ${Math.round((Date.now() - tick.ranAt) / 1000)} s ago`);
});
test("Cron", "runs land on the 10-second UTC schedule", async () => {
  ok(tick, "previous check did not run");
  const off = tick.scheduledAt % 10_000;
  ok(off < 2_000 || off > 9_000, `scheduledAt is ${off} ms past a 10 s boundary`);
});
test("Cron", "the cron key is readonly to the browser", async () => {
  eq((await put(kvPath("cron:tick"), "{}")).status, 403, "PUT status");
});
test("Cron", "the next run arrives live", async () => {
  ok(tick, "previous check did not run");
  const { event } = await listen("cron:tick", (e) => e.value?.runs > tick.runs, 15_000);
  const e = await event;
  ok(e.value.runs > tick.runs, `runs ${e.value.runs}`);
});

// SQL (ctx.sql, with tables from migrations/)
test("SQL", "ctx.sql from a server function", async () => {
  const results = await fn.get("sql", { run: RUN });
  return Object.entries(results).map(([name, r]) => ({ name, ok: r.ok, detail: r.ok ? "" : `got ${r.got}` }));
});
test("SQL", "rows persist across calls", async () => {
  eq(await fn.post("sql", { op: "count", run: RUN }), { n: 2 }, "rows of this run");
});
test("SQL", "the browser has no route to the database", async () => {
  for (const path of ["/data/app.sqlite", "/migrations/0001_create_notes.sql", "/__sql"]) {
    eq((await req(path)).status, 404, path);
  }
});
test("SQL", "the cron job writes too", async () => {
  const t = await fn.post("sql", { op: "tick" });
  ok(t?.runs > 0, `ticks row ${j(t)}`);
  ok(Date.now() - t.at < 30_000, `last SQL write ${Math.round((Date.now() - t.at) / 1000)} s ago`);
});

// Stored files (ctx.files, /__files)
test("Files", "ctx.files from a server function", async () => {
  const results = await fn.get("files", { run: RUN });
  return Object.entries(results).map(([name, r]) => ({ name, ok: r.ok, detail: r.ok ? "" : `got ${r.got}` }));
});
test("Files", "/__files serves public objects with strict headers", async () => {
  const urls = await fn.post("files", { op: "publish", run: RUN });
  const hello = await req(urls.hello);
  eq([hello.status, hello.text], [200, "public hello"], "public object");
  eq(hello.headers.get("x-content-type-options"), "nosniff", "nosniff");
  eq(hello.headers.get("content-security-policy"), "sandbox; default-src 'none'", "CSP");
  eq(hello.headers.get("cache-control"), "no-cache", "Cache-Control");
  eq((await req(urls.hello, { headers: { "if-none-match": urls.etag } })).status, 304, "conditional GET");
  const page = await req(urls.page);
  eq(page.headers.get("content-disposition"), "attachment", "HTML is never inline");
  eq((await req(urls.secret)).status, 404, "a private object looks absent");
});
test("Files", "ctx.files.response streams a private object", async () => {
  const key = `${RUN}pub/secret.txt`;
  const r = await req(`/__fn/files?op=response&key=${encodeURIComponent(key)}&download=secret.txt`);
  eq([r.status, r.text], [200, "private"], "response");
  ok(r.headers.get("content-disposition")?.startsWith('attachment; filename="secret.txt"'), r.headers.get("content-disposition"));
  const part = await req(`/__fn/files?op=response&key=${encodeURIComponent(key)}`, { headers: { range: "bytes=0-2" } });
  eq([part.status, part.text], [206, "pri"], "range");
});

// Limits (last: it uses up this client's request budget for a moment)
test("Limits", "bursts of function calls get 429, then recover", async () => {
  const codes = await Promise.all(Array.from({ length: 160 }, () => fetch("/__fn", { cache: "no-store" }).then((r) => r.status)));
  const limited = codes.filter((c) => c === 429).length;
  ok(limited > 0, `no 429 in ${codes.length} requests (${j([...new Set(codes)])})`);
  await sleep(3000);
  eq((await req("/__fn")).status, 200, "status after waiting");
});

// ---- runner and rendering ----------------------------------------------------

const state = (window.selftest = { done: false, passed: 0, failed: 0, results: [] });
const main = document.getElementById("results");
const summary = document.getElementById("summary");
const rerun = document.getElementById("rerun");

function row(list, name) {
  const li = document.createElement("li");
  li.className = "run";
  li.innerHTML = `<span class="mark">…</span><span class="name"></span><span class="ms"></span>`;
  li.querySelector(".name").textContent = name;
  list.append(li);
  return li;
}
function finish(li, passed, detail, ms) {
  li.className = passed ? "pass" : "fail";
  li.querySelector(".mark").textContent = passed ? "✓" : "✗";
  if (ms != null) li.querySelector(".ms").textContent = `${ms} ms`;
  if (detail) {
    const pre = document.createElement("pre");
    pre.className = "detail";
    pre.textContent = detail;
    li.append(pre);
  }
}
function record(group, name, passed, detail) {
  state.results.push({ group, name, ok: passed, detail: detail || undefined });
  passed ? state.passed++ : state.failed++;
  summary.textContent = `${state.passed} passed, ${state.failed} failed`;
}

async function runAll() {
  Object.assign(state, { done: false, passed: 0, failed: 0, results: [] });
  main.replaceChildren();
  summary.className = "";
  rerun.disabled = true;
  const lists = new Map();
  const t0 = performance.now();
  for (const t of tests) {
    if (!lists.has(t.group)) {
      const section = document.createElement("section");
      section.innerHTML = `<h2></h2><ol></ol>`;
      section.querySelector("h2").textContent = t.group;
      main.append(section);
      lists.set(t.group, section.querySelector("ol"));
    }
    const list = lists.get(t.group);
    const li = row(list, t.name);
    const start = performance.now();
    try {
      const sub = await t.run();
      const ms = Math.round(performance.now() - start);
      if (Array.isArray(sub)) {
        li.remove();
        for (const s of sub) {
          finish(row(list, s.name), s.ok, s.detail);
          record(t.group, s.name, s.ok, s.detail);
        }
      } else {
        finish(li, true, "", ms);
        record(t.group, t.name, true);
      }
    } catch (e) {
      finish(li, false, String(e?.message ?? e), Math.round(performance.now() - start));
      record(t.group, t.name, false, String(e?.message ?? e));
    }
  }
  // Clean up this run's keys.
  await serverKv({ op: "removePrefix", prefix: RUN }).catch(() => {});
  await fn.post("sql", { op: "cleanup", run: RUN }).catch(() => {});
  await fn.post("files", { op: "cleanup", run: RUN }).catch(() => {});
  for (const k of userKeys) await user.kv.remove(k).catch(() => {});
  const secs = ((performance.now() - t0) / 1000).toFixed(1);
  summary.textContent = `${state.passed} passed, ${state.failed} failed (${secs} s)`;
  summary.className = state.failed ? "fail" : "pass";
  state.done = true;
  rerun.disabled = false;
}

rerun.addEventListener("click", runAll);
runAll();
