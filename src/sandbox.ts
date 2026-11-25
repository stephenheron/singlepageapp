import { readFileSync, statSync } from "node:fs";
import { createHash, createHmac, randomBytes, randomUUID } from "node:crypto";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { lookup } from "node:dns/promises";
import {
  getQuickJS,
  shouldInterruptAfterDeadline,
  type QuickJSContext,
  type QuickJSWASMModule,
  type QuickJSHandle,
} from "quickjs-emscripten";
import { SITES_DIR } from "./config.ts";
import { kvGet, kvSet, kvRemove, kvKeys, kvSetClass, appendLog, type KvClass } from "./kv.ts";
import { readSiteEnv } from "./env.ts";

/**
 * The single boundary to the QuickJS WASM sandbox. Nothing else in the codebase
 * imports quickjs-emscripten, so the engine can be swapped without touching the
 * server/cron layers.
 *
 * Async host calls (notably `fetch`) use the *deferred promise* model: a host
 * function returns a QuickJS promise that the host settles once the real work
 * finishes, scheduling `executePendingJobs` so the VM's awaiting code resumes.
 * This drives `await` correctly even when the async call sits after another
 * `await` in user code — unlike the asyncify model, which cannot unwind a
 * suspended stack from inside a continuation job. See the experiments in the
 * commit that introduced this file.
 *
 * User code is untrusted: it gets a small, explicit host API (kv, console,
 * fetch) and nothing else — no filesystem, process, sockets, or raw fetch.
 */

// --- Limits ------------------------------------------------------------------

const MEMORY_LIMIT_BYTES = 64 * 1024 * 1024; // 64 MB heap per context
const MAX_STACK_BYTES = 1024 * 1024; // 1 MB stack
const FETCH_TIMEOUT_MS = 55_000; // per outbound request (must fit within a run's deadline)
const FETCH_MAX_BODY_BYTES = 5 * 1024 * 1024; // cap response size
// Async work that resumes after a call has returned (an un-awaited fetch, a
// timer) may run this long past the call's deadline before it's interrupted.
const LATE_JOB_GRACE_MS = 1_000;

// --- One-time WASM module init ----------------------------------------------

let modulePromise: Promise<QuickJSWASMModule> | null = null;
function getModule(): Promise<QuickJSWASMModule> {
  if (!modulePromise) modulePromise = getQuickJS();
  return modulePromise;
}

// --- SSRF guard --------------------------------------------------------------

/** Block loopback, link-local, and private destinations for sandbox fetch. */
export function isBlockedHost(hostname: string): boolean {
  const h = hostname.toLowerCase().replace(/^\[|\]$/g, ""); // strip IPv6 brackets
  if (h === "localhost" || h.endsWith(".localhost")) return true;
  if (h === "" || h === "0.0.0.0" || h === "::" || h === "::1") return true;
  if (h.startsWith("fe80:") || h.startsWith("fc") || h.startsWith("fd")) return true; // IPv6 link-local/ULA
  // IPv4-mapped IPv6 (e.g. ::ffff:127.0.0.1) -> evaluate the embedded IPv4.
  const mapped = h.match(/^::ffff:(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})$/);
  if (mapped) return isBlockedHost(mapped[1]!);
  // IPv4 literals: loopback / private / link-local ranges.
  const m = h.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (m) {
    const [a, b] = [Number(m[1]), Number(m[2])];
    if (a === 127 || a === 10 || a === 0) return true;
    if (a === 192 && b === 168) return true;
    if (a === 169 && b === 254) return true; // includes cloud metadata 169.254.169.254
    if (a === 172 && b >= 16 && b <= 31) return true;
  }
  return false;
}

const MAX_REDIRECTS = 5;

/** Resolve a hostname to its IP addresses. Injectable so the SSRF check is testable. */
export type HostResolver = (hostname: string) => Promise<string[]>;
const dnsResolver: HostResolver = async (hostname) =>
  (await lookup(hostname, { all: true })).map((a) => a.address);

/**
 * SSRF host check. Rejects blocked literals up front, then resolves the hostname
 * and rejects it if ANY resolved address is blocked — this is what catches a
 * public name with a private/loopback/metadata A-record (DNS rebinding) and
 * non-dotted-decimal encodings (e.g. 0x7f000001) that slip past the literal
 * check but resolve to a blocked IP. Returns an error string, or null if allowed.
 *
 * Note: there's still a narrow TOCTOU window — `fetch` does its own resolution
 * after this check, so a sub-second-rebinding resolver could differ. Closing
 * that fully needs connect-time pinning, which Bun's fetch doesn't expose; this
 * shuts the practical doors (redirects, static private records, encodings).
 */
export async function blockedHostReason(
  hostname: string,
  resolver: HostResolver = dnsResolver,
): Promise<string | null> {
  if (isBlockedHost(hostname)) return "host not allowed";
  let addrs: string[];
  try {
    addrs = await resolver(hostname);
  } catch {
    return "host did not resolve";
  }
  if (!addrs.length) return "host did not resolve";
  for (const address of addrs) {
    if (isBlockedHost(address)) return "host resolves to a blocked address";
  }
  return null;
}

// Test-only: hosts (host:port) the SSRF guard lets through, so tests can fetch
// from a local server. Empty in production. Seeded from
// SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS (comma-separated host:port) so the black-box
// conformance suite can reach a local test server; never set it in production.
const testFetchHosts = new Set<string>(
  (process.env.SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS ?? "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean),
);
export function __allowFetchHostsForTests(hosts: string[]): void {
  testFetchHosts.clear();
  for (const h of hosts) testFetchHosts.add(h);
}

type FetchRequest = {
  url: string;
  method?: string;
  headers?: [string, string][];
  body?: string;
  bodyB64?: string;
  redirect?: "follow" | "manual" | "error";
};

/**
 * Host side of the VM's `fetch` (sandbox-runtime/fetch.js), JSON-in / JSON-out, with
 * protocol + SSRF + size guards. Redirects are followed MANUALLY so every hop's
 * destination is re-validated — `redirect: "follow"` on the real fetch would let
 * a public URL bounce to a private/metadata address unchecked. The response
 * body comes back as text when it's valid UTF-8, otherwise as base64.
 */
async function hostFetch(argsJson: string): Promise<string> {
  const fail = (error: string) => JSON.stringify({ error });
  try {
    const req = JSON.parse(argsJson) as FetchRequest;
    let currentUrl = req.url;
    let method = req.method ?? "GET";
    let body: string | Uint8Array | undefined =
      req.bodyB64 !== undefined ? Buffer.from(req.bodyB64, "base64") : req.body;
    const headers = new Headers(req.headers ?? []);
    const redirectMode = req.redirect ?? "follow";

    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), FETCH_TIMEOUT_MS);
    try {
      for (let hop = 0; ; hop++) {
        let u: URL;
        try {
          u = new URL(currentUrl);
        } catch {
          return fail(`invalid url: ${currentUrl}`);
        }
        if (u.protocol !== "http:" && u.protocol !== "https:") return fail("protocol not allowed");
        if (!testFetchHosts.has(u.host)) {
          const reason = await blockedHostReason(u.hostname);
          if (reason) return fail(`${reason} (${u.hostname})`);
        }

        const res = await fetch(u, { method, headers, body, redirect: "manual", signal: ctrl.signal });

        // Follow redirects ourselves, re-validating each destination.
        const isRedirect = res.status >= 300 && res.status < 400 && res.headers.has("location");
        if (isRedirect && redirectMode === "error") return fail("redirect not allowed (redirect: \"error\")");
        if (isRedirect && redirectMode === "follow") {
          if (hop >= MAX_REDIRECTS) return fail("too many redirects");
          try {
            currentUrl = new URL(res.headers.get("location")!, u).href; // resolve relative
          } catch {
            return fail("invalid redirect location");
          }
          // 307/308 preserve method + body; 301/302/303 drop to GET with no body
          // so a sensitive request body is never replayed to a redirect target.
          if (res.status !== 307 && res.status !== 308) {
            method = "GET";
            body = undefined;
            headers.delete("content-type");
            headers.delete("content-length");
          }
          continue;
        }

        const declared = Number(res.headers.get("content-length"));
        if (Number.isFinite(declared) && declared > FETCH_MAX_BODY_BYTES) return fail("response too large");
        const buf = new Uint8Array(await res.arrayBuffer());
        if (buf.byteLength > FETCH_MAX_BODY_BYTES) return fail("response too large");

        // fetch already decoded the body, so the encoding/length headers no
        // longer describe it.
        // set-cookie can't be comma-joined, so it's sent as one entry per cookie.
        const outHeaders: [string, string][] = [];
        res.headers.forEach((v, k) => {
          if (k !== "content-encoding" && k !== "content-length" && k !== "set-cookie") outHeaders.push([k, v]);
        });
        for (const c of res.headers.getSetCookie()) outHeaders.push(["set-cookie", c]);

        const out: Record<string, unknown> = {
          status: res.status,
          statusText: res.statusText,
          url: u.href,
          redirected: hop > 0,
          headers: outHeaders,
        };
        const nullBody = res.status === 204 || res.status === 205 || res.status === 304 || method === "HEAD";
        if (nullBody) out.body = null;
        else {
          try {
            out.body = new TextDecoder("utf-8", { fatal: true }).decode(buf);
          } catch {
            out.bodyB64 = Buffer.from(buf).toString("base64");
          }
        }
        return JSON.stringify(out);
      }
    } finally {
      clearTimeout(timer);
    }
  } catch (e) {
    return fail((e as Error).message ?? String(e));
  }
}

// --- Host-backed web APIs (sync) -----------------------------------------------
// The VM-side halves live in sandbox-runtime/host-bridges.js.

/** digest / HMAC for the VM's crypto.subtle. */
function hostCrypto(argsJson: string): string {
  try {
    const req = JSON.parse(argsJson) as { op: "digest" | "hmac"; hash: string; dataB64: string; keyB64?: string };
    if (!["sha1", "sha256", "sha384", "sha512"].includes(req.hash)) return JSON.stringify({ error: `unsupported hash ${req.hash}` });
    const data = Buffer.from(req.dataB64, "base64");
    const out =
      req.op === "digest"
        ? createHash(req.hash).update(data).digest()
        : createHmac(req.hash, Buffer.from(req.keyB64 ?? "", "base64")).update(data).digest();
    return JSON.stringify({ b64: out.toString("base64") });
  } catch (e) {
    return JSON.stringify({ error: (e as Error).message });
  }
}

// The web-platform runtime (sandbox-runtime/: npm polyfills + host bridges),
// bundled once at startup and evaluated into every context before the prelude.
async function buildRuntime(): Promise<string> {
  const result = await Bun.build({
    entrypoints: [join(import.meta.dir, "sandbox-runtime", "index.js")],
    target: "browser",
    format: "iife",
    define: { "process.env.NODE_ENV": '"production"' },
  });
  if (!result.success || !result.outputs[0]) {
    throw new AggregateError(result.logs, "the sandbox runtime failed to build");
  }
  return result.outputs[0].text();
}
const RUNTIME = await buildRuntime();

// --- VM prelude --------------------------------------------------------------
// Plain JS evaluated inside the VM after the sandbox runtime. Builds the friendly
// `globalThis.__ctx` API on top of the raw __host_* functions the host installs
// on the global object.

const PRELUDE = `
globalThis.__ctx = (() => {
  const fmt = (x) => { try { return typeof x === "string" ? x : JSON.stringify(x); } catch { return String(x); } };
  const line = (args) => Array.prototype.map.call(args, fmt).join(" ");
  const console = {
    log: function () { __host_log("log", line(arguments)); },
    info: function () { __host_log("log", line(arguments)); },
    warn: function () { __host_log("warn", line(arguments)); },
    error: function () { __host_log("error", line(arguments)); },
  };
  globalThis.console = console;
  const kv = {
    get(key) { const v = __host_kv_get(String(key)); return v === null ? null : JSON.parse(v); },
    set(key, value, options) {
      __host_kv_set(
        String(key),
        JSON.stringify(value === undefined ? null : value),
        options && options.class ? String(options.class) : "",
      );
    },
    setClass(key, cls) { __host_kv_set_class(String(key), String(cls)); },
    remove(key) { __host_kv_remove(String(key)); },
    keys() { return JSON.parse(__host_kv_keys()); },
  };
  // fetch is the standard one from sandbox-runtime/fetch.js (SSRF-guarded on the host).
  const fetch = globalThis.fetch;
  const resp = (ct) => (body, init) => ({
    status: (init && init.status) || 200,
    headers: Object.assign({ "content-type": ct }, (init && init.headers) || {}),
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
  // Per-user kv sugar, namespaced under user:<id>:* and always stored "private"
  // so it never broadcasts or leaks over /__kv. Built from the same host kv calls.
  // The driver assigns ctx.user per call (null for cron / no caller).
  globalThis.__makeUser = (id) => {
    const p = "user:" + id + ":";
    return {
      id,
      kv: {
        get(key) { const v = __host_kv_get(p + String(key)); return v === null ? null : JSON.parse(v); },
        set(key, value) { __host_kv_set(p + String(key), JSON.stringify(value === undefined ? null : value), "private"); },
        remove(key) { __host_kv_remove(p + String(key)); },
        keys() { return JSON.parse(__host_kv_keys()).filter((k) => k.indexOf(p) === 0).map((k) => k.slice(p.length)); },
      },
    };
  };
  return {
    kv, console, fetch, user: null, env: {},
    json: (data, init) => ({
      status: (init && init.status) || 200,
      headers: Object.assign({ "content-type": "application/json" }, (init && init.headers) || {}),
      body: JSON.stringify(data),
    }),
    text: resp("text/plain; charset=utf-8"),
    html: resp("text/html; charset=utf-8"),
  };
})();
`;

// Per-invocation driver: an async IIFE that calls the user's default export and
// resolves to the JSON-serialized return value. We resolvePromise + pump jobs.
// __user is set per call (a verified id, or "" for cron / no caller); rebuild
// ctx.user each call since contexts are pooled and reused across requests.
// __env (the site's .env, a JSON object) is likewise re-read per call so an
// updated .env takes effect without rebuilding the context; frozen so handler
// code can't mutate the shared ctx object between calls.
const DRIVER = `(async () => {
  const input = JSON.parse(globalThis.__input);
  globalThis.__ctx.user = globalThis.__user ? globalThis.__makeUser(globalThis.__user) : null;
  globalThis.__ctx.env = Object.freeze(JSON.parse(globalThis.__env));
  let out = await globalThis.__handler(input, globalThis.__ctx);
  if (out instanceof Response) {
    const headers = {};
    out.headers.forEach((v, k) => { headers[k] = v; });
    out = { status: out.status, headers, body: await out.text() };
  }
  return JSON.stringify(out === undefined ? null : out);
})()`;

// --- Context pool ------------------------------------------------------------
// One QuickJS context runs a single call at a time, so per-call deadlines and
// interrupts stay clean. To serve concurrent requests to the SAME handler, we
// keep a small pool of contexts per (site, file): a request reuses an idle
// context or builds a new one up to a cap, so requests overlap during I/O (fetch)
// waits instead of serializing. Different handlers/sites use independent pools.
// NOTE: this is all on Bun's single JS thread — CPU-bound handler code still
// can't run in true parallel; only I/O waits overlap.

const MAX_CONTEXTS_PER_HANDLER = 8;

type Entry = {
  context: QuickJSContext;
  hostHandles: QuickJSHandle[];
  site: string;
  source: string;
  pool: Pool;
  generation: number; // the pool generation this context was built for
  counted: boolean; // currently counts against the pool's live cap
  refs: number; // active run + in-flight fetches keeping this context alive
  retired: boolean; // no longer reusable; dispose once `refs` hits 0
  running: boolean; // a runModule call is executing on this context right now
  runDeadline: number; // the current/last call's deadline; caps timers and late jobs
  sleeps: Map<number, (outcome: "fired" | "cancelled") => void>; // pending timers
};

type Pool = {
  mtimeMs: number; // last-seen source mtime (auto-reload detection)
  dependencies: Map<string, number>; // imported absolute path -> last-seen mtime
  generation: number; // bumped when the source changes; older entries are stale
  idle: Entry[]; // built contexts not currently running a call
  live: number; // total non-disposed contexts (idle + checked out)
  waiters: Array<() => void>; // requests parked until a slot frees
};

const pools = new Map<string, Pool>();
const poolKey = (site: string, relpath: string) => `${site} ${relpath}`;

/** Absolute path for a site-relative script, guarded against traversal. */
function resolveScript(site: string, relpath: string): string | null {
  const siteRoot = join(SITES_DIR, site);
  const abs = resolve(siteRoot, relpath.replace(/^\/+/, ""));
  if (abs !== siteRoot && !abs.startsWith(siteRoot + sep)) return null;
  return abs;
}

function dependenciesChanged(pool: Pool): boolean {
  for (const [path, mtimeMs] of pool.dependencies) {
    try {
      if (statSync(path).mtimeMs !== mtimeMs) return true;
    } catch {
      return true;
    }
  }
  return false;
}

/** Wake one parked request to retry acquisition now that a slot may be free. */
function wakeWaiter(pool: Pool): void {
  pool.waiters.shift()?.();
}

function disposeEntry(entry: Entry): void {
  if (!entry.context.alive) return; // already disposed
  for (const h of entry.hostHandles) {
    try {
      h.dispose();
    } catch {
      /* already disposed */
    }
  }
  try {
    entry.context.dispose();
  } catch {
    /* already disposed */
  }
  if (entry.counted) {
    entry.counted = false;
    entry.pool.live--;
    wakeWaiter(entry.pool); // a slot opened up
  }
}

/**
 * Dispose a retired context, but only once nothing is touching it (`refs === 0`).
 * Disposing while a run is executing or a fetch is in flight would free handles
 * those still use — a use-after-free that crashes the shared QuickJS runtime. So
 * runs and fetches hold a ref and call this on release; the last one disposes.
 */
function disposeIfIdle(entry: Entry): void {
  if (entry.retired && entry.refs === 0) disposeEntry(entry);
}

/**
 * Decide the fate of a context that is no longer checked out for a run. Called
 * when a run releases it AND when each background async call settles, because a
 * context is reusable only once nothing is touching it (`refs === 0`).
 *
 * If `refs > 0`, detached async work (e.g. a fetch the handler kicked off but did
 * not await) is still in flight — do nothing now and revisit when it settles.
 * Returning such a context to the idle pool would let the next request check it
 * out while the old request's continuation can still resume inside the same VM,
 * clobbering shared globals/module state. Once `refs` reaches 0, reuse it if it
 * is still healthy, otherwise dispose it.
 */
function settleEntry(entry: Entry): void {
  if (entry.refs > 0) return; // background async still draining; settle on its completion
  const pool = entry.pool;
  const reusable = !entry.retired && entry.generation === pool.generation && entry.context.alive;
  if (reusable) {
    pool.idle.push(entry);
    wakeWaiter(pool);
  } else {
    entry.retired = true;
    disposeIfIdle(entry); // refs === 0 here, so this disposes now
  }
}

/** Discard every idle context in a pool (e.g. after the source changed). */
function flushIdle(pool: Pool): void {
  const idle = pool.idle;
  pool.idle = [];
  for (const e of idle) {
    e.retired = true;
    disposeEntry(e); // idle -> refs 0 -> disposes now
  }
}

/**
 * Drop cached contexts for a changed/removed script. Idle contexts are disposed
 * now; checked-out ones become stale (older generation) and are disposed when
 * their current call finishes. New requests build fresh contexts.
 */
export function invalidate(site: string, relpath: string): void {
  const pool = pools.get(poolKey(site, relpath));
  if (!pool) return;
  pool.generation++;
  pool.mtimeMs = -1; // force a re-stat on the next acquire
  flushIdle(pool);
}

/**
 * Drop every cached context pool for a site (site deletion). Idle contexts are
 * disposed now; checked-out ones are stale-generation and get disposed when
 * their current call finishes. The pools are forgotten entirely so a later site
 * with the same name starts from scratch.
 */
export function invalidateSite(site: string): void {
  const prefix = `${site} `;
  for (const [key, pool] of pools) {
    if (!key.startsWith(prefix)) continue;
    pool.generation++;
    flushIdle(pool);
    pools.delete(key);
  }
}

/**
 * Test-only: snapshot a handler's context pool. `idleInflight` counts idle
 * contexts that still have in-flight refs — which must always be 0, since a
 * context with detached async work pending is not safe to reuse.
 */
export function __poolSnapshot(
  site: string,
  relpath: string,
): { idle: number; live: number; idleInflight: number } | null {
  const pool = pools.get(poolKey(site, relpath));
  if (!pool) return null;
  return {
    idle: pool.idle.length,
    live: pool.live,
    idleInflight: pool.idle.filter((e) => e.refs > 0).length,
  };
}

/** Build a fresh context: install host functions, run the prelude, load user code. */
async function loadEntry(
  site: string,
  relpath: string,
  abs: string,
  source: string,
  pool: Pool,
  generation: number,
): Promise<Entry> {
  const mod = await getModule();
  const context = mod.newContext();
  context.runtime.setMemoryLimit(MEMORY_LIMIT_BYTES);
  context.runtime.setMaxStackSize(MAX_STACK_BYTES);

  const dependencies = new Map<string, number>();
  const importError = (message: string) => `singlepage:import-error:${encodeURIComponent(message)}`;
  context.runtime.setModuleLoader(
    (moduleName) => {
      if (moduleName.startsWith("singlepage:import-error:")) {
        return { error: new Error(decodeURIComponent(moduleName.slice(24))) };
      }
      const modulePath = resolveScript(site, moduleName);
      if (!modulePath) throw new Error(`module path not allowed: ${moduleName}`);
      try {
        const source = readFileSync(modulePath, "utf8");
        dependencies.set(modulePath, statSync(modulePath).mtimeMs);
        return source;
      } catch (error) {
        return { error: new Error(`could not load module ${moduleName}: ${(error as Error).message}`) };
      }
    },
    (baseModuleName, requestedName) => {
      if (
        isAbsolute(requestedName) ||
        (!requestedName.startsWith("./") && !requestedName.startsWith("../"))
      ) {
        return importError(`only relative module imports are allowed: ${requestedName}`);
      }
      const modulePath = resolveScript(site, join(dirname(baseModuleName), requestedName));
      if (!modulePath) return importError(`module path not allowed: ${requestedName}`);
      return relative(join(SITES_DIR, site), modulePath);
    },
  );

  const hostHandles: QuickJSHandle[] = [];
  // The entry is referenced by the async __host_fetch callback (below), so build
  // it now; it's populated/returned by the end of this function.
  const entry: Entry = {
    context,
    hostHandles,
    site,
    source,
    pool,
    generation,
    counted: true,
    refs: 0,
    retired: false,
    running: false,
    runDeadline: Date.now(),
    sleeps: new Map(),
  };
  const install = (name: string, handle: QuickJSHandle) => {
    context.setProp(context.global, name, handle);
    hostHandles.push(handle);
  };

  /**
   * Install an async host function using the deferred-promise model. `impl` takes
   * the single JSON-string argument and resolves to a JSON string; the wrapper
   * returns a VM promise the host settles when `impl` finishes. This bakes in the
   * four invariants every async host call needs: hold a ref across the work, guard
   * `context.alive`, dispose the result handle, and pump pending jobs to resume the
   * awaiting VM code. Add new async capabilities here instead of hand-rolling them.
   */
  const installAsync = (name: string, impl: (argsJson: string) => Promise<string>) => {
    install(
      name,
      context.newFunction(name, (argsH) => {
        const argsJson = context.getString(argsH);
        const deferred = context.newPromise();
        entry.refs++; // keep the context alive until this call settles
        impl(argsJson).then((out) => {
          // The context stays alive while refs > 0, so it is always alive here.
          if (context.alive) {
            const h = context.newString(out);
            deferred.resolve(h);
            h.dispose();
            // Resume the awaiting VM code. This can run after the call itself has
            // returned (detached work, timers), when runModule's interrupt handler
            // is gone — so bound it by the call's deadline here too, and retire a
            // context that had to be interrupted.
            const limit = entry.running ? entry.runDeadline : entry.runDeadline + LATE_JOB_GRACE_MS;
            context.runtime.setInterruptHandler(shouldInterruptAfterDeadline(limit));
            const jobs = context.runtime.executePendingJobs();
            if (jobs.error) {
              const msg = String(context.dump(jobs.error)?.message ?? context.dump(jobs.error));
              jobs.error.dispose();
              if (/interrupt/i.test(msg)) entry.retired = true;
            }
            if (!entry.running) context.runtime.removeInterruptHandler(); // a live call keeps its own
          }
          entry.refs--;
          settleEntry(entry); // last ref out -> reuse if healthy, else dispose
        });
        return deferred.handle;
      }),
    );
  };

  install(
    "__host_kv_get",
    context.newFunction("__host_kv_get", (keyH) => {
      const v = kvGet(site, context.getString(keyH));
      return v === null ? context.null : context.newString(v);
    }),
  );
  install(
    "__host_kv_set",
    context.newFunction("__host_kv_set", (keyH, valH, clsH) => {
      const cls = clsH ? context.getString(clsH) : "";
      kvSet(
        site,
        context.getString(keyH),
        context.getString(valH),
        cls ? (cls as KvClass) : undefined,
      );
      return context.undefined;
    }),
  );
  install(
    "__host_kv_set_class",
    context.newFunction("__host_kv_set_class", (keyH, clsH) => {
      kvSetClass(site, context.getString(keyH), context.getString(clsH) as KvClass);
      return context.undefined;
    }),
  );
  install(
    "__host_kv_remove",
    context.newFunction("__host_kv_remove", (keyH) => {
      kvRemove(site, context.getString(keyH));
      return context.undefined;
    }),
  );
  install(
    "__host_kv_keys",
    context.newFunction("__host_kv_keys", () => context.newString(JSON.stringify(kvKeys(site)))),
  );
  install(
    "__host_log",
    context.newFunction("__host_log", (levelH, msgH) => {
      appendLog(site, source, context.getString(levelH), context.getString(msgH));
      return context.undefined;
    }),
  );
  // Async fetch via the deferred-promise model: return a promise the host settles.
  installAsync("__host_fetch", hostFetch);

  // Host halves of the runtime's bridges (sandbox-runtime/host-bridges.js).
  install(
    "__host_crypto",
    context.newFunction("__host_crypto", (argsH) => context.newString(hostCrypto(context.getString(argsH)))),
  );
  install(
    "__host_random",
    context.newFunction("__host_random", (nH) => {
      const n = Math.min(65536, Math.max(0, Math.floor(context.getNumber(nH))));
      return context.newString(randomBytes(n).toString("base64"));
    }),
  );
  install("__host_uuid", context.newFunction("__host_uuid", () => context.newString(randomUUID())));

  // Timers: each sleep is capped at the current call's deadline and reports
  // "cancelled" when cut short, so a forgotten setInterval can't hold a pooled
  // context forever. Every pending sleep holds a ref (via installAsync).
  installAsync(
    "__host_sleep",
    (argsJson) =>
      new Promise<string>((resolveSleep) => {
        const { id, ms } = JSON.parse(argsJson) as { id: number; ms: number };
        const untilDeadline = Math.max(0, entry.runDeadline - Date.now());
        const wait = Math.min(Math.max(0, ms), untilDeadline);
        const settle = (outcome: "fired" | "cancelled") => {
          if (!entry.sleeps.delete(id)) return; // already settled
          clearTimeout(timer);
          resolveSleep(outcome);
        };
        const timer = setTimeout(() => settle(ms <= untilDeadline ? "fired" : "cancelled"), wait);
        entry.sleeps.set(id, settle);
      }),
  );
  install(
    "__host_clear_sleep",
    context.newFunction("__host_clear_sleep", (idH) => {
      entry.sleeps.get(context.getNumber(idH))?.("cancelled");
      return context.undefined;
    }),
  );

  // Build the ctx API, then load the user's module and pin its default export.
  // Dispose the eval result — the prelude's last expression is the assignment
  // `globalThis.__ctx = (...)`, so its value handle pins the whole ctx graph.
  try {
    context.unwrapResult(context.evalCode(RUNTIME, "sandbox-runtime.js")).dispose();
    context.unwrapResult(context.evalCode(PRELUDE, "prelude.js")).dispose();

    const userSource = await Bun.file(abs).text();
    const ns = context.unwrapResult(context.evalCode(userSource, relpath, { type: "module" }));
    const handler = context.getProp(ns, "default");
    if (context.typeof(handler) !== "function") {
      handler.dispose();
      ns.dispose();
      throw new Error(`${relpath} must \`export default\` a function`);
    }
    context.setProp(context.global, "__handler", handler);
    handler.dispose();
    ns.dispose();
    pool.dependencies = dependencies;
  } catch (error) {
    // acquireEntry owns the reserved pool slot until this function succeeds.
    entry.counted = false;
    disposeEntry(entry);
    throw error;
  }

  return entry;
}

/** Check out a context for one call: reuse an idle one, build one, or wait for a slot. */
async function acquireEntry(
  site: string,
  relpath: string,
  source: string,
): Promise<Entry | { error: string }> {
  const abs = resolveScript(site, relpath);
  if (!abs) return { error: "path not allowed" };
  const file = Bun.file(abs);
  if (!(await file.exists())) return { error: "not found" };
  const mtimeMs = (await file.stat()).mtimeMs;

  const key = poolKey(site, relpath);
  let pool = pools.get(key);
  if (!pool) {
    pool = { mtimeMs, dependencies: new Map(), generation: 0, idle: [], live: 0, waiters: [] };
    pools.set(key, pool);
  }
  // Source changed on disk -> bump generation and drop stale idle contexts.
  if (mtimeMs !== pool.mtimeMs || dependenciesChanged(pool)) {
    pool.mtimeMs = mtimeMs;
    pool.dependencies.clear();
    pool.generation++;
    flushIdle(pool);
  }

  for (;;) {
    // Reuse a current-generation idle context if there is one.
    while (pool.idle.length) {
      const e = pool.idle.pop()!;
      if (e.generation === pool.generation && e.context.alive) return e;
      e.retired = true;
      disposeEntry(e); // stale idle context
    }
    // Otherwise build one, up to the per-handler cap.
    if (pool.live < MAX_CONTEXTS_PER_HANDLER) {
      pool.live++; // reserve the slot before the async build
      try {
        return await loadEntry(site, relpath, abs, source, pool, pool.generation);
      } catch (e) {
        pool.live--;
        wakeWaiter(pool);
        return { error: (e as Error).message ?? String(e) };
      }
    }
    // At capacity: park until a slot frees, then retry.
    await new Promise<void>((res) => pool!.waiters.push(res));
  }
}

/** Return a context after a call: reuse it if healthy, otherwise discard it. */
function releaseEntry(entry: Entry, timedOut: boolean): void {
  // A timed-out (or interrupted) run can leave a draining fetch / pending promise,
  // so that context is not safe to reuse — retire it. `settleEntry` then disposes
  // it (now if refs 0, else once the draining work finishes) and never reuses it.
  if (timedOut || entry.generation !== entry.pool.generation || !entry.context.alive) {
    entry.retired = true;
  }
  // settleEntry handles the rest: reuse if healthy and fully idle, park if detached
  // async work is still in flight (refs > 0), otherwise dispose.
  settleEntry(entry);
}

// --- Public run API ----------------------------------------------------------

export type RunResult =
  | { ok: true; value: unknown }
  | { ok: false; error: string; timeout?: boolean; notFound?: boolean };

/**
 * Execute the default export of sites/<site>/<relpath> with `input`, enforcing
 * a wall-clock deadline. `input` must be JSON-serializable; the resolved value
 * is the parsed JSON of whatever the handler returns.
 */
export async function runModule(
  site: string,
  relpath: string,
  input: unknown,
  opts: { deadlineMs: number; source?: string; user?: { id: string } | null },
): Promise<RunResult> {
  const source = opts.source ?? "server";
  const entry = await acquireEntry(site, relpath, source);
  if ("error" in entry) {
    return { ok: false, error: entry.error, notFound: entry.error === "not found" };
  }

  const { context } = entry;
  entry.refs++; // keep this checked-out context alive for the duration of the run
  const deadline = Date.now() + opts.deadlineMs;
  entry.runDeadline = deadline;
  entry.running = true;
  let timedOut = false; // a timed-out/interrupted context is discarded, not reused
  try {
    context.runtime.setInterruptHandler(shouldInterruptAfterDeadline(deadline));

    const inputH = context.newString(JSON.stringify(input ?? null));
    context.setProp(context.global, "__input", inputH);
    inputH.dispose();

    // The verified caller id ("" for cron / no caller); the driver builds ctx.user
    // from it. Set every call so a pooled context never reuses a prior caller's id.
    const userH = context.newString(opts.user ? opts.user.id : "");
    context.setProp(context.global, "__user", userH);
    userH.dispose();

    // The site's .env, parsed fresh (mtime-cached) each call so ctx.env reflects
    // the latest uploaded values and a pooled context never serves stale env.
    const envH = context.newString(JSON.stringify(readSiteEnv(site)));
    context.setProp(context.global, "__env", envH);
    envH.dispose();

    // Throws (e.g. interrupt or syntax error) propagate to the outer catch.
    const resultH = context.unwrapResult(context.evalCode(DRIVER, "driver.js"));

    // Drive the returned promise to settlement, bounded by the wall-clock deadline.
    const native = context.resolvePromise(resultH);
    native.catch(() => {}); // a timed-out run discards the context; swallow the late rejection
    context.runtime.executePendingJobs();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<"__timeout">((r) => {
      timer = setTimeout(() => r("__timeout"), Math.max(0, deadline - Date.now()));
    });
    try {
      const settled = await Promise.race([native, timeout]);
      if (settled === "__timeout") {
        // This context is discarded on release (a fetch may still be draining);
        // resultH is freed when the context is finally disposed.
        timedOut = true;
        resultH.dispose();
        return { ok: false, error: "deadline exceeded", timeout: true };
      }
      resultH.dispose();
      const valH = context.unwrapResult(settled);
      const outStr = context.getString(valH);
      valH.dispose();
      return { ok: true, value: JSON.parse(outStr) };
    } catch (e) {
      const r = errorResult(e);
      if (r.timeout) timedOut = true; // interrupted mid-run -> don't reuse this context
      return r;
    } finally {
      clearTimeout(timer);
    }
  } catch (e) {
    const r = errorResult(e);
    if (r.timeout) timedOut = true;
    return r;
  } finally {
    entry.running = false;
    if (context.alive) context.runtime.removeInterruptHandler();
    entry.refs--; // drop the run ref
    releaseEntry(entry, timedOut); // reuse if healthy, else discard
  }
}

function errorResult(e: unknown): { ok: false; error: string; timeout: boolean } {
  const msg = (e as Error).message ?? String(e);
  const timeout = /interrupt/i.test(msg);
  return { ok: false, error: msg, timeout };
}
