# Plan: rewrite the server in Rust

Status: phases 1-9 done; production runs the Rust server (cutover
2026-11-26), and the Bun server and CLI are deleted. The cleanup that
followed the port is in `docs/rust-cleanup.md`. The sections below record the
plan as made; "Must stay byte-compatible" no longer binds (see that plan).

## Decisions

1. **Sandbox engine: `rquickjs` (native QuickJS) behind a `Sandbox` trait.**
   Today QuickJS runs as WASM (`quickjs-emscripten`), so a QuickJS memory bug is
   contained by the WASM boundary. Native QuickJS gives that up. Accepted because
   site creation needs the admin token (tenants are semi-trusted); the trait
   keeps QuickJS-in-`wasmtime` open as a later hardening step.
2. **The CLI is ported to Rust with Rolldown, after the server ships.** The
   spike (`docs/rolldown-findings.md`) showed Rolldown embedded as a
   library reproduces `Bun.build`'s results on the package corpus. Node
   polyfills come from maintained npm packages (`node-stdlib-browser`), bundled
   at compile time and embedded; nothing is vendored. The same bundler builds
   the sandbox runtime, removing Bun from the server build. (Done: the runtime
   is a checked-in artifact the CLI workspace's Rolldown regenerates, so `npm ci`
   is needed only to regenerate it, not to build.)
3. **Parity first.** Preview slots (`docs/preview-slots.md`) and `ctx.sql`
   (`IDEAS.md`) are not built during the port. Only cheap groundwork goes in: a
   `site_dir(key)` helper and write-via-rename for uploads.

## Must stay byte-compatible

- **Disk layout:** `sites/<site>/{public,server,cron,data/db.sqlite,singlepage.json,.env}`
  and the `kv` / `logs` / `meta` schema, including the lazy `class` column
  migration and the `kv_bytes` / `kv_rows` counters. (Since replaced by
  `data/site.sqlite` + `data/kv.sqlite` with no migration; see
  `docs/storage.md`.)
- **Secrets:** deploy-key SHA-256 hashes; the `sp_uid` cookie
  (`<uuid>.<base64url HMAC-SHA256 of "site:uuid">`, key = `SINGLEPAGE_AUTH_SECRET`
  or hex SHA-256 of `sp-identity:<admin token>`).
- **Wire protocol:** `/api/*`, `/__kv`, `/__me`, `/__fn`, `/__events` frames,
  `/internal/allow_domain`, `/up`, and their status codes.
- **Sandbox contract:** the `__host_*` function names and JSON shapes (deployed
  bundles call `__host_crypto` / `__host_random` directly; since replaced by
  binary calls, see `docs/host-calls.md`), `req` / `ctx` shapes,
  limits (64 MB heap, 1 MB stack, 60 s deadline, 5 MB fetch cap, 8 contexts per
  handler).
- **Deployment:** Kamal, Caddy, env vars, the `/app/sites` volume, UID 1000.

## Stack

| Concern | Today | Rust |
| --- | --- | --- |
| HTTP + WebSocket | `Bun.serve` | `axum` on `tokio` |
| SQLite | `bun:sqlite` | `rusqlite` (bundled), one connection per file, two files per site (`docs/storage.md`) |
| Sandbox | `quickjs-emscripten` | `rquickjs` |
| Outbound fetch | `fetch` + pre-flight DNS check | `reqwest` with a resolver that pins the checked IP |
| Cron | `croner` (JS) | `croner` crate |
| DNS for domains | `node:dns` | `hickory-resolver` |
| Crypto | `node:crypto` | `sha1` / `sha2` / `hmac` / `subtle` / `rand` / `uuid` |
| Web APIs in the sandbox | npm polyfills, `Bun.build` at startup | Written for the runtime over host calls (no npm packages), bundled ahead of time with Rolldown, checked in, embedded with `include_str!` (`docs/sandbox-web-apis.md`) |

## Layout

```
Cargo.toml            # server workspace: crates/server + crates/sandbox
Dockerfile            # the server image (no Bun or npm)
crates/server/        # the host (binary: singlepage-server); src/inject.js is /__inject.js
crates/sandbox/       # QuickJS sandbox (rquickjs), used by the server
  runtime/            #   web-API runtime sources (no npm packages)
  src/js/             #   the runtime bundled into one checked-in script
cli/Cargo.toml        # separate CLI workspace (own Cargo.lock and target/)
cli/singlepage/       # the CLI (package singlepage-cli, binary: singlepage)
                      #   skill-template.md is the agent guide init installs
cli/bundler/          # Rolldown bundler for the CLI (singlepage-bundler); also
                      #   regenerates the sandbox runtime (examples/regenerate.rs)
conformance/          # black-box HTTP suite (bun test), runs against the Rust server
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

`bun run build:cli` and `bun run test:cli` wrap the last two. Regenerating
the checked-in JavaScript (sandbox runtime, bundler polyfills) is described
in `cli/bundler/README.md` ("Checked-in artifacts").

## Phases

1. **Black-box conformance suite** (`conformance/`). Spawns a server and tests
   it over HTTP/WebSocket only. It was proven against the Bun server first and
   defined parity; it now targets only the Rust server and is its
   specification. `bun run test:conformance` builds the release binary and runs
   the suite against `./target/release/singlepage-server` (override with
   `CONFORMANCE_SERVER_CMD=...`; add `CONFORMANCE_SLOW=1` for the 60 s deadline
   tests, `CONFORMANCE_NETWORK=1` for tests needing real DNS). The last
   `// QUIRK:` comment (sandbox.test.ts, a TextEncoder performance limit) went
   with the binary host calls (`docs/host-calls.md`).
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
   crate (`cron.rs`, in UTC). Deliberate differences
   are documented in those modules and pinned in the suite.
8. **Cutover.** Done 2026-11-26. Production turned out to host 13 sites,
   not one; with no migration from `data/db.sqlite`, they were snapshotted
   (`VACUUM INTO`) and the volume tarred to an offline backup, moved off the
   volume to `/root/single-page-bun-sites-2026-11-26` on the droplet, and the
   Rust image deployed to an empty volume. Sites are recreated with the Rust
   CLI as needed. Images are now built by CI (`.github/workflows/image.yml`)
   and deployed with `kamal release`; building on the droplet needs 2 GB of RAM.
9. **CLI.** Done: `cli/singlepage`, its own workspace, with the Rolldown
   bundler from the spike (`cli/bundler`); Rolldown upgrades are gated on the
   corpus test's recorded results (`cli/bundler/README.md`).
10. **Cleanup.** Superseded by `docs/rust-cleanup.md` (in progress): since
    production has a single disposable site, the parity constraints in "Must
    stay byte-compatible" no longer bind, and that plan makes the port
    idiomatic before cutover. The TypeScript server and CLI are deleted.

## Test-support env vars

- `SINGLEPAGE_SITES_DIR` — override the sites directory (default unchanged).
- `SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS` — comma-separated `host:port` list the
  sandbox fetch SSRF guard lets through, so the suite can fetch from a local
  server. Never set in production.

- `SINGLEPAGE_UNSAFE_TEST_DNS` — static `host=ip,ip;host=ip` map the
  custom-domain DNS check consults before real DNS (`host=` resolves to no
  records), so activation, routing, the TLS gate and canonical redirects are
  tested offline. The server logs a warning when it is set. Never set in
  production: it lets the operator's config, not DNS, decide which domains
  get certificates.
- `SINGLEPAGE_DOMAIN_SWEEP_MS` — interval of the pending-domain re-check
  (default 10 minutes), so the suite can watch the sweep activate a domain.
  Never set in production.
