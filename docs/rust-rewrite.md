# Plan: rewrite the server in Rust

Status: in progress on the `rust-rewrite` branch. Scope is the server first; the
`singlepage` CLI stays on Bun until the server has shipped.

## Decisions

1. **Sandbox engine: `rquickjs` (native QuickJS) behind a `Sandbox` trait.**
   Today QuickJS runs as WASM (`quickjs-emscripten`), so a QuickJS memory bug is
   contained by the WASM boundary. Native QuickJS gives that up. Accepted because
   site creation needs the admin token (tenants are semi-trusted); the trait
   keeps QuickJS-in-`wasmtime` open as a later hardening step.
2. **The CLI is ported to Rust with Rolldown, after the server ships.** The
   spike (`spikes/rolldown-bundler/FINDINGS.md`) showed Rolldown embedded as a
   library reproduces `Bun.build`'s results on the package corpus. Node
   polyfills come from maintained npm packages (`node-stdlib-browser`), bundled
   at compile time and embedded; nothing is vendored. The same bundler builds
   the sandbox runtime, removing Bun from the server build (`npm ci` remains a
   build step). Until then the CLI stays on Bun; the HTTP API is the boundary,
   so server and CLI migrate independently.
3. **Parity first.** Preview slots (`docs/preview-slots.md`) and `ctx.sql`
   (`IDEAS.md`) are not built during the port. Only cheap groundwork goes in: a
   `site_dir(key)` helper and write-via-rename for uploads.

## Must stay byte-compatible

- **Disk layout:** `sites/<site>/{public,server,cron,data/db.sqlite,singlepage.json,.env}`
  and the `kv` / `logs` / `meta` schema, including the lazy `class` column
  migration and the `kv_bytes` / `kv_rows` counters.
- **Secrets:** deploy-key SHA-256 hashes; the `sp_uid` cookie
  (`<uuid>.<base64url HMAC-SHA256 of "site:uuid">`, key = `SINGLEPAGE_AUTH_SECRET`
  or hex SHA-256 of `sp-identity:<admin token>`).
- **Wire protocol:** `/api/*`, `/__kv`, `/__me`, `/__fn`, `/__events` frames,
  `/internal/allow_domain`, `/up`, and their status codes.
- **Sandbox contract:** the `__host_*` function names and JSON shapes (deployed
  bundles call `__host_crypto` / `__host_random` directly), `req` / `ctx` shapes,
  limits (64 MB heap, 1 MB stack, 60 s deadline, 5 MB fetch cap, 8 contexts per
  handler).
- **Deployment:** Kamal, Caddy, env vars, the `/app/sites` volume, UID 1000.

## Stack

| Concern | Today | Rust |
| --- | --- | --- |
| HTTP + WebSocket | `Bun.serve` | `axum` on `tokio` |
| SQLite | `bun:sqlite` | `rusqlite` (bundled), one connection per site |
| Sandbox | `quickjs-emscripten` | `rquickjs` |
| Outbound fetch | `fetch` + pre-flight DNS check | `reqwest` with a resolver that pins the checked IP |
| Cron | `croner` (JS) | `croner` crate |
| DNS for domains | `node:dns` | `hickory-resolver` |
| Crypto | `node:crypto` | `sha1` / `sha2` / `hmac` / `subtle` / `rand` / `uuid` |
| Web API polyfills | `Bun.build` at startup | Same JS, bundled at build time, embedded with `include_str!` |

## Layout

```
Cargo.toml            # server workspace: crates/server + crates/sandbox
crates/server/        # the host (binary: singlepage-server)
crates/sandbox/       # QuickJS sandbox (rquickjs), used by the server
cli/Cargo.toml        # separate CLI workspace (own Cargo.lock and target/)
cli/singlepage/       # the CLI (package singlepage-cli, binary: singlepage)
cli/bundler/          # Rolldown bundler for the CLI (singlepage-bundler)
conformance/          # black-box HTTP suite (bun test), runs against either server
src/                  # the Bun server + CLI, deleted at the end (CLI moves or stays)
```

The CLI is its own Cargo workspace because Rolldown enables `serde_json`'s
`arbitrary_precision` feature, and Cargo unifies features across everything
built in one invocation: in a shared workspace, `cargo build --workspace`
would compile the server with it and change its JSON number handling. A
`build_guard` unit test in `crates/server` (and `crates/sandbox`) fails if
that ever happens. Commands, from the repo root:

```sh
cargo test --workspace                                  # server + sandbox
cargo build --release -p singlepage-server              # target/release/singlepage-server
cargo build --release --manifest-path cli/Cargo.toml    # cli/target/release/singlepage
cargo test --manifest-path cli/Cargo.toml --workspace   # CLI e2e tests use the server binary above
```

`bun run build:cli:rust` and `bun run test:cli:rust` wrap the last two.

## Phases

1. **Black-box conformance suite** (`conformance/`). Spawns a server from
   `CONFORMANCE_SERVER_CMD` and tests it over HTTP/WebSocket only. Proven against
   the Bun server first; it is the definition of parity. Run it with
   `bun run test:conformance` (add `CONFORMANCE_SERVER_CMD=...` for another
   server, `CONFORMANCE_SLOW=1` for the 60 s deadline tests,
   `CONFORMANCE_NETWORK=1` for tests needing real DNS). `// QUIRK:` comments
   mark pinned behaviour that may be a Bun accident or a bug. Where the Rust
   server deliberately differs, tests assert per `CONFORMANCE_TARGET` (`bun`,
   the default, or `rust`); `bun run test:conformance:rust` builds the release
   binary and runs the suite against it.
2. **Skeleton.** Workspace, config, host routing, `/up`, static serving with HTML
   injection, apex page, inject script.
3. **Storage.** KV with classes, quota counters, logs, meta, `/__kv`, body limits.
4. **Identity, rate limiting, events.** Cookie signing, `/__me`, token buckets,
   WebSocket subscriptions and broadcast.
5. **Management API and domains.** Auth, uploads, site deletion, domain index,
   DNS checks, sweep.
6. **Sandbox.** Context pool, generations, ref-counted detached work, timers,
   host functions, SSRF-pinned fetch. Port `sandbox.test.ts` and
   `sandbox-runtime.test.ts` scenarios before optimising.
7. **Cron and server functions.** `/__fn` (`crates/server/src/functions.rs`),
   the sandbox host over storage (`sandbox_host.rs`) and cron on the `croner`
   crate (`cron.rs`, local time like the Bun server). Deliberate differences
   are documented in those modules and pinned with `perTarget` in the suite.
8. **Cutover.** `Dockerfile.rust` (needs no Bun or npm; point Kamal's
   `builder.dockerfile` at it); run against a copy of the production volume;
   deploy. Rollback is redeploying the Bun image (data format unchanged).
9. **CLI.** Port to Rust (`cli/singlepage`, its own workspace) with the
   Rolldown bundler from the spike (`cli/bundler`); gate Rolldown upgrades
   on the spike's corpus comparison.
10. **Cleanup.** Delete the TypeScript server; update README and agent template.
    Superseded by `docs/rust-cleanup.md` (planned, deferred): since production
    has a single disposable site, the parity constraints in "Must stay
    byte-compatible" no longer bind, and that plan makes the port idiomatic
    before cutover.

## Test-support env vars (both servers)

- `SINGLEPAGE_SITES_DIR` — override the sites directory (default unchanged).
- `SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS` — comma-separated `host:port` list the
  sandbox fetch SSRF guard lets through, so the suite can fetch from a local
  server. Never set in production.

Rust server only (the Bun server ignores them; its domain tests use real DNS
under `CONFORMANCE_NETWORK=1`):

- `SINGLEPAGE_UNSAFE_TEST_DNS` — static `host=ip,ip;host=ip` map the
  custom-domain DNS check consults before real DNS (`host=` resolves to no
  records), so activation, routing, the TLS gate and canonical redirects are
  tested offline. The server logs a warning when it is set. Never set in
  production: it lets the operator's config, not DNS, decide which domains
  get certificates.
- `SINGLEPAGE_DOMAIN_SWEEP_MS` — interval of the pending-domain re-check
  (default 10 minutes), so the suite can watch the sweep activate a domain.
  Never set in production.
