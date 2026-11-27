//! The JavaScript evaluated into every context: the web-platform runtime, the
//! `ctx` prelude and the per-call driver.

/// The web-platform runtime: `runtime/index.js` and the files it imports as
/// one IIFE, checked in so building the server needs no Rolldown. Never edit
/// it by hand; after changing anything in `runtime/`, regenerate it from the
/// repo root:
///
/// ```sh
/// cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate -- --runtime
/// ```
///
/// The generator is in the CLI workspace because it uses the CLI's embedded
/// Rolldown. `tests/artifact.rs` fails when the sources no longer match the
/// digest recorded in the artifact's first line.
pub(crate) const RUNTIME: &str = include_str!("js/sandbox-runtime.js");

/// Builds `globalThis.__ctx` on top of the raw `__host_*` functions.
pub(crate) const PRELUDE: &str = r#"
globalThis.__ctx = (() => {
  // Strings as they are, errors as "Name: message", other values as JSON
  // where JSON can show them (else String(x): undefined, functions, symbols).
  const fmt = (x) => {
    if (typeof x === "string") return x;
    if (x instanceof Error) return String(x);
    try { const j = JSON.stringify(x); if (j !== undefined) return j; } catch {}
    try { return String(x); } catch { return Object.prototype.toString.call(x); }
  };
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
    keys() { return __host_kv_keys(); },
  };
  // ctx.sql: the site's own SQLite database. Parameters are given as values
  // after the SQL (`?`), as one array of them, or as one plain object
  // (`:name`, `@name`, `$name`). Rows are objects keyed by column name.
  const isPlain = (x) => {
    if (x === null || typeof x !== "object") return false;
    const p = Object.getPrototypeOf(x);
    return p === Object.prototype || p === null;
  };
  const sqlParams = (args) => {
    if (args.length === 1 && (Array.isArray(args[0]) || isPlain(args[0]))) return args[0];
    return args;
  };
  const sqlText = (sql) => {
    if (typeof sql !== "string") throw new TypeError("ctx.sql: the SQL must be a string");
    return sql;
  };
  const toRows = (r) => r.rows.map((row) => {
    const o = {};
    for (let i = 0; i < r.columns.length; i++) {
      Object.defineProperty(o, r.columns[i], {
        value: row[i], writable: true, enumerable: true, configurable: true,
      });
    }
    return o;
  });
  const summary = (r) => ({ changes: r.changes, lastInsertRowid: r.lastInsertRowid });
  const one = (sql, args, first) =>
    __host_sql([{ sql: sqlText(sql), params: sqlParams(args), first }])[0];
  const sql = {
    all(sql, ...params) { return toRows(one(sql, params, false)); },
    get(sql, ...params) { const rows = toRows(one(sql, params, true)); return rows.length ? rows[0] : null; },
    run(sql, ...params) { return summary(one(sql, params, false)); },
    exec(script) { __host_sql_exec(sqlText(script)); },
    batch(statements) {
      if (!Array.isArray(statements)) {
        throw new TypeError("ctx.sql.batch takes an array of statements: [sql, ...params] or a string");
      }
      const list = statements.map((s) => {
        if (typeof s === "string") return { sql: s, params: null, first: false };
        if (!Array.isArray(s)) throw new TypeError("ctx.sql.batch: each statement is [sql, ...params] or a string");
        return { sql: sqlText(s[0]), params: sqlParams(s.slice(1)), first: false };
      });
      return __host_sql(list).map((r) => ({ rows: toRows(r), ...summary(r) }));
    },
  };
  // Response helpers: a { status?, headers, body } descriptor. The given
  // content-type wins over the helper's (names are case-insensitive).
  const reply = (ct, encode) => (body, init) => {
    const headers = new Headers(init && init.headers);
    if (!headers.has("content-type")) headers.set("content-type", ct);
    const out = { headers: [...headers], body: encode(body) };
    if (init && init.status !== undefined) out.status = init.status;
    return out;
  };
  const asText = (body) => (typeof body === "string" ? body : JSON.stringify(body));
  // ctx.redirect(location, status = 302): a response with no body that sends
  // the visitor to `location` (a path or a URL).
  const redirect = (location, status = 302) => {
    if (![301, 302, 303, 307, 308].includes(status)) {
      throw new RangeError("ctx.redirect: the status must be 301, 302, 303, 307 or 308");
    }
    return { status, headers: [["location", String(location)]], body: null };
  };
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
        keys() { return __host_kv_keys().filter((k) => k.indexOf(p) === 0).map((k) => k.slice(p.length)); },
      },
    };
  };
  return {
    kv, sql, console, user: null, env: {},
    // The global fetch (runtime/fetch.js, SSRF-guarded on the host), read
    // when used so a context that never fetches doesn't compile it.
    get fetch() { return globalThis.fetch; },
    json: reply("application/json", (data) => JSON.stringify(data)),
    text: reply("text/plain; charset=utf-8", asText),
    html: reply("text/html; charset=utf-8", asText),
    redirect,
  };
})();
"#;

/// Per-call driver: calls the default export and resolves to `[json]` or
/// `[json, bytes]`, where `json` is the JSON text of its return value.
///
/// The input is the JSON-parsed `__input`; when the call has a body
/// (`__body`, a Uint8Array) the input also gets `body` (that body decoded as
/// UTF-8, BOM dropped, invalid sequences replaced) and `bytes` (the body).
///
/// A returned `Response`, an object with an own `body` property, or an object
/// with just `status` and `headers` (a redirect, say), becomes a
/// `{ status?, headers, body }` descriptor whose headers are a list of
/// `[name, value]` pairs when they came from a `Headers` (so every Set-Cookie
/// survives) and whose `body` is never `undefined`. A binary body (a
/// `Response` with a body, an `ArrayBuffer`, a typed array or a `DataView`) is
/// handed over as `bytes`, exactly, with the descriptor's `body` set to `null`.
pub(crate) const DRIVER: &str = r#"(async () => {
  const input = JSON.parse(globalThis.__input);
  const body = globalThis.__body;
  if (body !== undefined) {
    input.body = new TextDecoder().decode(body);
    input.bytes = body;
  }
  globalThis.__ctx.user = globalThis.__user ? globalThis.__makeUser(globalThis.__user) : null;
  globalThis.__ctx.env = Object.freeze(JSON.parse(globalThis.__env));
  let out = await globalThis.__handler(input, globalThis.__ctx);
  let bytes;
  const own = (o, key) => Object.prototype.hasOwnProperty.call(o, key);
  // { status, headers } and nothing else: a response without a body.
  const bodyless = (o) =>
    own(o, "status") && own(o, "headers") && Object.keys(o).length === 2;
  const response = globalThis.__reply.response(out);
  if (response !== undefined) {
    const { status, headers, bytes: b } = await response;
    bytes = b;
    out = { status, headers, body: null };
  } else if (out !== null && typeof out === "object" && (own(out, "body") || bodyless(out))) {
    const headers = globalThis.__reply.headers(out.headers);
    let b = out.body === undefined ? null : out.body;
    if (b instanceof ArrayBuffer || b instanceof SharedArrayBuffer) {
      bytes = new Uint8Array(b);
      b = null;
    } else if (ArrayBuffer.isView(b)) {
      bytes = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
      b = null;
    }
    out = { status: out.status, headers, body: b };
  }
  const json = JSON.stringify(out === undefined ? null : out);
  return bytes === undefined ? [json] : [json, bytes];
})()"#;
