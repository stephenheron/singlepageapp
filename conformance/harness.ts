/**
 * Black-box conformance harness.
 *
 * Starts a server process (CONFORMANCE_SERVER_CMD, default `bun src/index.ts`,
 * run from the repo root) on a free port with a fresh temp sites directory, and
 * talks to it ONLY over HTTP and WebSocket. Nothing here imports `src/`: the
 * same suite runs against the Rust server.
 *
 * CONFORMANCE_TARGET (`bun`, the default, or `rust`) names the server under
 * test. The few places where the Rust server deliberately differs from Bun
 * (bug fixes, and wire details nobody depends on) assert per target with
 * `perTarget`, each with a comment saying why; everything else is shared.
 *
 * Sites are addressed as `<site>.localhost:<port>` by connecting to 127.0.0.1 and
 * setting the Host header (Bun's fetch and WebSocket client both send a custom
 * Host header as given). `raw()` is a minimal HTTP/1.1 client for requests
 * `fetch` would normalise away (dot segments, lying Content-Length, ...).
 */
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { connect } from "node:net";
import { createHash, createHmac } from "node:crypto";
import type { Subprocess } from "bun";

export const REPO_ROOT = resolve(import.meta.dir, "..");

/** The server implementation under test. */
export type Target = "bun" | "rust";
export const TARGET: Target = (() => {
  const t = process.env.CONFORMANCE_TARGET ?? "bun";
  if (t !== "bun" && t !== "rust") throw new Error(`CONFORMANCE_TARGET must be "bun" or "rust", got ${JSON.stringify(t)}`);
  return t;
})();

/**
 * The expectation for the current target. Only for deliberate differences;
 * every call site comments why the Rust server differs.
 */
export function perTarget<T>(cases: { bun: T; rust: T }): T {
  return cases[TARGET];
}

export const DEFAULT_CMD = perTarget({ bun: "bun src/index.ts", rust: "./target/release/singlepage-server" });
export const ADMIN_TOKEN = "conformance-admin-token";

/** Opt-in suites: tests needing the full 60 s deadline, or real DNS. */
export const SLOW = process.env.CONFORMANCE_SLOW === "1";
export const NETWORK = process.env.CONFORMANCE_NETWORK === "1";

let uniqCounter = 0;
/** A unique, slug-safe name (lowercase letters, digits, hyphens). */
export function uniq(prefix = "s"): string {
  uniqCounter++;
  return `${prefix}-${process.pid.toString(36)}${uniqCounter.toString(36)}${Math.random().toString(36).slice(2, 6)}`;
}

/** Bounded poll: resolve once `fn` returns a truthy value, else throw after `timeoutMs`. */
export async function pollUntil<T>(
  fn: () => T | Promise<T>,
  { timeoutMs = 5000, intervalMs = 25, what = "condition" } = {},
): Promise<NonNullable<T>> {
  const deadline = Date.now() + timeoutMs;
  let last: unknown;
  for (;;) {
    try {
      const v = await fn();
      if (v) return v as NonNullable<T>;
    } catch (e) {
      last = e;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}${last ? `: ${(last as Error).message}` : ""}`);
    }
    await Bun.sleep(intervalMs);
  }
}

async function freePort(): Promise<number> {
  const s = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const port = s.port;
  s.stop(true);
  return port;
}

// --- identity helpers (independent re-implementation of the cookie format) ---

/** HMAC key the server derives from the admin token when SINGLEPAGE_AUTH_SECRET is unset. */
export function derivedAuthSecret(adminToken: string): string {
  return createHash("sha256").update(`sp-identity:${adminToken}`).digest("hex");
}

/** `<uuid>.<base64url HMAC-SHA256(secret, "site:uuid")>` */
export function signUid(secret: string, site: string, uuid: string): string {
  return `${uuid}.${createHmac("sha256", secret).update(`${site}:${uuid}`).digest("base64url")}`;
}

export function sha256Hex(s: string): string {
  return createHash("sha256").update(s).digest("hex");
}

// --- cookie jar ---------------------------------------------------------------

export class CookieJar {
  cookies = new Map<string, string>();
  /** Store every Set-Cookie from a response (name=value only). */
  store(res: Response | RawResponse): void {
    const list = res instanceof Response ? res.headers.getSetCookie() : res.setCookies;
    for (const c of list) {
      const [pair] = c.split(";");
      const eq = pair!.indexOf("=");
      this.cookies.set(pair!.slice(0, eq).trim(), pair!.slice(eq + 1).trim());
    }
  }
  header(): string {
    return [...this.cookies].map(([k, v]) => `${k}=${v}`).join("; ");
  }
  get(name: string): string | undefined {
    return this.cookies.get(name);
  }
}

// --- raw HTTP -----------------------------------------------------------------

export type RawResponse = {
  status: number;
  statusText: string;
  /** Lower-cased header names; repeated headers joined with ", " (except set-cookie). */
  headers: Record<string, string>;
  /** Header names exactly as sent on the wire, in order. */
  rawHeaderNames: string[];
  setCookies: string[];
  body: Buffer;
  text: string;
};

function decodeChunked(buf: Buffer): Buffer {
  const out: Buffer[] = [];
  let i = 0;
  for (;;) {
    const lineEnd = buf.indexOf("\r\n", i);
    if (lineEnd < 0) break;
    const size = parseInt(buf.subarray(i, lineEnd).toString("latin1").split(";")[0]!, 16);
    if (!size) break;
    out.push(buf.subarray(lineEnd + 2, lineEnd + 2 + size));
    i = lineEnd + 2 + size + 2;
  }
  return Buffer.concat(out);
}

/**
 * Send one raw HTTP/1.1 request (Connection: close) and parse the response.
 * `head` is the request line + headers WITHOUT the trailing blank line; pass
 * `body` separately. Nothing is normalised.
 */
export function rawRequest(port: number, head: string, body?: Buffer | string): Promise<RawResponse> {
  return new Promise((resolvePromise, reject) => {
    const sock = connect(port, "127.0.0.1");
    const chunks: Buffer[] = [];
    sock.on("connect", () => {
      sock.write(head.replace(/\r?\n/g, "\r\n").replace(/(\r\n)*$/, "") + "\r\n\r\n");
      if (body !== undefined) sock.write(body);
    });
    sock.on("data", (d) => chunks.push(d));
    // A server that answers early (e.g. 413) and closes may reset the socket
    // while we're still writing; the response already received still counts.
    let failed: Error | null = null;
    sock.on("error", (e) => {
      failed = e;
    });
    sock.on("close", () => {
      if (failed && !chunks.length) return reject(failed);
      const all = Buffer.concat(chunks);
      const sep = all.indexOf("\r\n\r\n");
      if (sep < 0) return reject(new Error(`malformed response: ${all.toString("latin1").slice(0, 200)}`));
      const lines = all.subarray(0, sep).toString("latin1").split("\r\n");
      const m = /^HTTP\/1\.[01] (\d{3}) ?(.*)$/.exec(lines[0]!);
      if (!m) return reject(new Error(`bad status line: ${lines[0]}`));
      const headers: Record<string, string> = {};
      const rawHeaderNames: string[] = [];
      const setCookies: string[] = [];
      for (const line of lines.slice(1)) {
        const c = line.indexOf(":");
        const name = line.slice(0, c);
        const value = line.slice(c + 1).trim();
        rawHeaderNames.push(name);
        const lk = name.toLowerCase();
        if (lk === "set-cookie") setCookies.push(value);
        headers[lk] = headers[lk] !== undefined ? `${headers[lk]}, ${value}` : value;
      }
      let bodyBuf = all.subarray(sep + 4);
      if ((headers["transfer-encoding"] ?? "").toLowerCase().includes("chunked")) bodyBuf = decodeChunked(bodyBuf);
      resolvePromise({
        status: Number(m[1]),
        statusText: m[2]!,
        headers,
        rawHeaderNames,
        setCookies,
        body: bodyBuf,
        text: bodyBuf.toString("utf8"),
      });
    });
  });
}

// --- events socket --------------------------------------------------------------

export type Frame = { type: string; data: any };

/**
 * A client for `/__events`. Collects every frame; `next(pred)` awaits the first
 * not-yet-consumed frame matching `pred`. `subscribe()` sends a sub message and
 * waits until the server has applied it (via a unique sentinel key).
 */
export class EventSocket {
  frames: Frame[] = [];
  /** Index of the first frame `next()` will consider. */
  cursor = 0;
  closed: { code: number; reason: string } | null = null;
  private waiters: Array<() => void> = [];
  private closeWaiters: Array<() => void> = [];
  readonly sentinel: string;

  constructor(
    readonly ws: WebSocket,
    readonly server: TestServer,
    readonly site: string,
  ) {
    this.sentinel = `__sync:${uniq("w")}`;
    ws.addEventListener("message", (e) => {
      const raw = typeof e.data === "string" ? e.data : Buffer.from(e.data as ArrayBuffer).toString();
      this.frames.push({ ...(JSON.parse(raw) as Frame), raw } as Frame & { raw: string });
      this.wake();
    });
    ws.addEventListener("close", (e) => {
      this.closed = { code: e.code, reason: e.reason };
      this.wake();
      for (const w of this.closeWaiters.splice(0)) w();
    });
  }

  private wake(): void {
    for (const w of this.waiters.splice(0)) w();
  }

  /** Await (and consume up to) the first unconsumed frame matching `pred`. */
  async next(pred: (f: Frame) => boolean = () => true, timeoutMs = 5000): Promise<Frame> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      for (let i = this.cursor; i < this.frames.length; i++) {
        if (pred(this.frames[i]!)) {
          this.cursor = i + 1;
          return this.frames[i]!;
        }
      }
      if (this.closed) throw new Error(`socket closed (${this.closed.code}) while waiting for a frame`);
      const left = deadline - Date.now();
      if (left <= 0) {
        throw new Error(`timed out waiting for frame; got: ${JSON.stringify(this.frames.slice(this.cursor))}`);
      }
      await new Promise<void>((r) => {
        const t = setTimeout(r, left);
        this.waiters.push(() => (clearTimeout(t), r()));
      });
    }
  }

  /** Frames received since the cursor (does not consume). */
  pending(): Frame[] {
    return this.frames.slice(this.cursor);
  }

  /** Skip everything received so far. */
  drain(): void {
    this.cursor = this.frames.length;
  }

  send(msg: unknown): void {
    this.ws.send(typeof msg === "string" ? msg : JSON.stringify(msg));
  }

  /**
   * Replace the socket's subscription with `patterns` (plus this socket's sentinel)
   * and wait until the server has applied it: writes the sentinel key until its
   * kv frame arrives. Consumes frames up to and including the sentinel frame.
   */
  async subscribe(patterns: string[]): Promise<void> {
    this.send({ type: "sub", patterns: [...patterns, this.sentinel] });
    await this.sync();
  }

  /**
   * Barrier: write this socket's sentinel key and wait for its frame. Every
   * frame the server sent before it has then arrived; consumes up to the sentinel.
   * Requires the sentinel to be in the current subscription.
   */
  async sync(): Promise<Frame[]> {
    const start = this.cursor;
    const deadline = Date.now() + 5000;
    let n = 0;
    for (;;) {
      const tag = `${this.sentinel}#${n++}`;
      const r = await this.server.fetch(this.site, `/__kv/${encodeURIComponent(this.sentinel)}`, {
        method: "PUT",
        body: JSON.stringify(tag),
      });
      if (r.status !== 200) throw new Error(`sentinel write failed: ${r.status} ${await r.text()}`);
      try {
        await this.next((f) => f.type === "kv" && f.data?.key === this.sentinel && f.data?.value === tag, 250);
        // frames between start and the sentinel, excluding older sentinel frames
        return this.frames
          .slice(start, this.cursor - 1)
          .filter((f) => !(f.type === "kv" && f.data?.key === this.sentinel));
      } catch (e) {
        if (Date.now() > deadline) throw e;
      }
    }
  }

  /**
   * Barrier that needs no subscription: upload a public marker file and wait
   * for its "change" frame (change frames go to every socket). Returns the
   * frames that arrived before the marker. Requires the site's deploy key.
   */
  async barrier(deployKey: string): Promise<Frame[]> {
    const start = this.cursor;
    const marker = `/__barrier-${uniq("b")}.txt`;
    const r = await this.server.putFile(this.site, deployKey, `public${marker}`, "x");
    if (r.status !== 200) throw new Error(`barrier upload failed: ${r.status}`);
    await this.next((f) => f.type === "change" && f.data === marker);
    return this.frames.slice(start, this.cursor - 1);
  }

  waitClosed(timeoutMs = 5000): Promise<{ code: number; reason: string }> {
    if (this.closed) return Promise.resolve(this.closed);
    return new Promise((res, rej) => {
      const t = setTimeout(() => rej(new Error("socket did not close")), timeoutMs);
      this.closeWaiters.push(() => (clearTimeout(t), res(this.closed!)));
    });
  }

  close(): void {
    try {
      this.ws.close();
    } catch {
      /* already closed */
    }
  }
}

// --- server -----------------------------------------------------------------------

export type ServerOptions = {
  /** Extra env for the server process (merged over the defaults). */
  env?: Record<string, string>;
  /** Reuse an existing sites dir (e.g. pre-seeded, or for restarts). */
  sitesDir?: string;
  /** Admin token (default ADMIN_TOKEN). */
  token?: string;
};

export type CreatedSite = { name: string; url: string; deployKey: string };

type FetchInit = RequestInit & { headers?: Record<string, string>; jar?: CookieJar };

export class TestServer {
  proc!: Subprocess;
  port = 0;
  readonly sitesDir: string;
  readonly token: string;
  output = "";
  private ownsDir: boolean;
  private sockets = new Set<EventSocket>();

  constructor(readonly opts: ServerOptions = {}) {
    this.ownsDir = !opts.sitesDir;
    this.sitesDir = opts.sitesDir ?? realpathSync(mkdtempSync(join(tmpdir(), "sp-conformance-")));
    this.token = opts.token ?? ADMIN_TOKEN;
  }

  get baseUrl(): string {
    return `http://127.0.0.1:${this.port}`;
  }

  /** Host header for a site (`null` = the bare base domain). */
  host(site: string | null): string {
    return site === null ? `localhost:${this.port}` : `${site}.localhost:${this.port}`;
  }

  async start(): Promise<void> {
    const cmd = process.env.CONFORMANCE_SERVER_CMD ?? DEFAULT_CMD;
    for (let attempt = 0; ; attempt++) {
      this.port = await freePort();
      this.output = "";
      const env: Record<string, string> = {
        ...(process.env as Record<string, string>),
        PORT: String(this.port),
        BASE_DOMAIN: "localhost",
        SINGLEPAGE_APP_TOKEN: this.token,
        SINGLEPAGE_SITES_DIR: this.sitesDir,
        // Generous rate limits by default so ordinary tests never trip them;
        // the rate-limit suite overrides these.
        SINGLEPAGE_RL_FN_RPS: "100000",
        SINGLEPAGE_RL_FN_BURST: "100000",
        SINGLEPAGE_RL_WRITE_RPS: "100000",
        SINGLEPAGE_RL_WRITE_BURST: "100000",
        // What the Dockerfile runs. Among other things it makes Bun answer an
        // unhandled exception with a short text/plain 500, not its HTML error
        // page. (The Rust server ignores it.)
        NODE_ENV: "production",
        ...(this.opts.env ?? {}),
      };
      // Don't leak the test runner's own suite-control vars into the server.
      delete env.CONFORMANCE_SERVER_CMD;
      delete env.CONFORMANCE_TARGET;
      // Bun auto-loads a .env from the cwd; the repo has none today, but a
      // developer's local .env must not change server behaviour under test.
      this.proc = Bun.spawn(["sh", "-c", `exec ${cmd}`], {
        cwd: REPO_ROOT,
        env,
        stdout: "pipe",
        stderr: "pipe",
      });
      void this.collect(this.proc.stdout as ReadableStream<Uint8Array>);
      void this.collect(this.proc.stderr as ReadableStream<Uint8Array>);
      try {
        await pollUntil(
          async () => {
            if (this.proc.exitCode !== null) throw new Error(`server exited (${this.proc.exitCode}):\n${this.output}`);
            const r = await fetch(`${this.baseUrl}/up`, { signal: AbortSignal.timeout(1000) });
            return r.status === 200;
          },
          { timeoutMs: 20_000, intervalMs: 50, what: "GET /up" },
        );
        return;
      } catch (e) {
        this.proc.kill();
        await this.proc.exited;
        if (attempt >= 2 || !/EADDRINUSE|address (already )?in use/i.test(this.output)) throw e;
      }
    }
  }

  private async collect(stream: ReadableStream<Uint8Array>): Promise<void> {
    const dec = new TextDecoder();
    for await (const chunk of stream) this.output += dec.decode(chunk);
  }

  /** Kill the process (keeping the sites dir) and start it again. */
  async restart(): Promise<void> {
    for (const s of this.sockets) s.close();
    this.sockets.clear();
    this.proc.kill();
    await this.proc.exited;
    await this.start();
  }

  async stop(): Promise<void> {
    for (const s of this.sockets) s.close();
    this.sockets.clear();
    if (this.proc) {
      this.proc.kill();
      await this.proc.exited;
    }
    if (this.ownsDir) rmSync(this.sitesDir, { recursive: true, force: true });
  }

  /** Absolute path of a file inside a site's directory. */
  sitePath(site: string, ...rel: string[]): string {
    return join(this.sitesDir, site, ...rel);
  }

  /**
   * fetch() against the server with the Host header for `site` (`null` = base
   * domain, or pass `headers.host` yourself). Redirects are never followed.
   */
  async fetch(site: string | null, path: string, init: FetchInit = {}): Promise<Response> {
    const { jar, ...rest } = init;
    const headers: Record<string, string> = { host: this.host(site), ...(init.headers ?? {}) };
    if (jar && jar.cookies.size && !Object.keys(headers).some((k) => k.toLowerCase() === "cookie")) {
      headers.cookie = jar.header();
    }
    const res = await fetch(`${this.baseUrl}${path}`, { redirect: "manual", ...rest, headers });
    jar?.store(res);
    return res;
  }

  /** Raw HTTP/1.1 request with an exact request target. */
  raw(
    site: string | null,
    method: string,
    target: string,
    { headers = {}, body }: { headers?: Record<string, string>; body?: Buffer | string } = {},
  ): Promise<RawResponse> {
    const h: Record<string, string> = { Host: this.host(site), Connection: "close", ...headers };
    if (body !== undefined && !Object.keys(h).some((k) => /^(content-length|transfer-encoding)$/i.test(k))) {
      h["Content-Length"] = String(Buffer.byteLength(body));
    }
    const head = [`${method} ${target} HTTP/1.1`, ...Object.entries(h).map(([k, v]) => `${k}: ${v}`)].join("\r\n");
    return rawRequest(this.port, head, body);
  }

  /** Management API call (host-agnostic; sent with the base-domain Host). */
  api(
    method: string,
    path: string,
    opts: { token?: string; json?: unknown; body?: BodyInit; headers?: Record<string, string> } = {},
  ): Promise<Response> {
    const headers: Record<string, string> = { ...(opts.headers ?? {}) };
    if (opts.token !== undefined) headers.authorization = `Bearer ${opts.token}`;
    let body: BodyInit | undefined = opts.body;
    if (opts.json !== undefined) {
      headers["content-type"] = "application/json";
      body = JSON.stringify(opts.json);
    }
    return this.fetch(null, path, { method, headers, body });
  }

  async createSite(name = uniq("site")): Promise<CreatedSite> {
    const res = await this.api("POST", "/api/sites", { token: this.token, json: { name } });
    if (res.status !== 201) throw new Error(`createSite(${name}): ${res.status} ${await res.text()}`);
    return (await res.json()) as CreatedSite;
  }

  async deleteSite(name: string): Promise<Response> {
    return this.api("DELETE", `/api/sites/${name}`, { token: this.token });
  }

  putFile(site: string, key: string, relpath: string, body: BodyInit): Promise<Response> {
    return this.api("PUT", `/api/sites/${site}/files?path=${encodeURIComponent(relpath)}`, { token: key, body });
  }

  /** Upload and assert success. */
  async upload(site: string, key: string, relpath: string, body: BodyInit): Promise<void> {
    const r = await this.putFile(site, key, relpath, body);
    if (r.status !== 200) throw new Error(`upload ${relpath}: ${r.status} ${await r.text()}`);
  }

  deleteFile(site: string, key: string, relpath: string): Promise<Response> {
    return this.api("DELETE", `/api/sites/${site}/files?path=${encodeURIComponent(relpath)}`, { token: key });
  }

  /** Open `/__events` for a site and wait for the socket to open. */
  async events(site: string, headers: Record<string, string> = {}): Promise<EventSocket> {
    const ws = new WebSocket(`ws://127.0.0.1:${this.port}/__events`, {
      headers: { host: this.host(site), ...headers },
    } as unknown as string[]);
    const es = new EventSocket(ws, this, site);
    await new Promise<void>((res, rej) => {
      ws.addEventListener("open", () => res(), { once: true });
      ws.addEventListener("error", () => rej(new Error("websocket failed to open")), { once: true });
    });
    this.sockets.add(es);
    return es;
  }

  /** Call a server function. */
  fn(site: string, path: string, init: FetchInit = {}): Promise<Response> {
    return this.fetch(site, `/__fn${path}`, init);
  }
}

/** Start a server for a test file. Call `stop()` in afterAll. */
export async function startServer(opts: ServerOptions = {}): Promise<TestServer> {
  const s = new TestServer(opts);
  await s.start();
  return s;
}
