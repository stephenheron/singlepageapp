# Plan: make the Rust port idiomatic (drop Bun-compatibility behaviour)

Status: **in progress** (started 2026-11-26; see Progress). Decisions below
are taken (2026-11-25). Follows `docs/rust-rewrite.md`.

## Progress

- [x] Step 1: the conformance suite is Rust-only.
- [x] Stage 1 (server), items 1-14.
- [x] Stage 2 (CLI), items 15-21.
- [x] Stage 3: move shared assets out of `src/` and delete the Bun server and
  CLI (design note below).
- [x] Stage 3: database split (design note: `docs/storage.md`).
- [ ] Stage 3: host-call format.
- [ ] Stage 3: native web APIs in the sandbox.
- [ ] Cutover.

The port was done at behavioural parity with the Bun server, so it reproduces a
lot of behaviour that only existed because the original was JavaScript on Bun.
We did not need exact replication. This plan removes that behaviour and the
code that imitates it, so the server and CLI behave like well-built Rust
services rather than like Bun.

## Principle

**There is nothing to stay compatible with.** Production hosts a single site,
owned by the operator, which can be deleted and redeployed. So no existing
data, cookies, deployed bundles or projects constrain the design. Follow HTTP
conventions and Rust idiom everywhere.

What we keep is the *product*, not its byte-level behaviour: sites on
subdomains, static files with the injected client, `/__kv` with visibility
classes, per-visitor identity, `/__fn` server functions with `req` / `ctx`,
cron, live reload, custom domains, deploy keys, and the `singlepage` CLI
workflow. The server, the injected client, the sandbox runtime and the CLI
ship together, so their internal protocols (frame shapes, `__host_*` calls,
file formats) can change freely as long as they change together.

## Sequencing (decided)

Clean up **before** cutover. The first Rust deploy is a fresh install: delete
the one production site, deploy, and recreate it with the new CLI. No data
migration, no production-data trial, no rollback-compatibility requirement.

Consequences:

- The Bun server and CLI stop being a reference. The conformance suite drops
  its Bun target and becomes the Rust server's own specification as the first
  step, and `src/` is deleted once the files still read from it have moved.
- Patching the path bugs in the Bun server is not worth doing; it is retired
  at cutover.
- "Who could notice" in the tables below now only matters for the operator's
  own site and for the agent guide, which must describe the new behaviour.

Order: stage 1 and stage 2 in parallel (different workspaces), then stage 3.

## Stage 1: remove JavaScript and Bun imitation

Each item lists who could notice the change.

| # | Item | Today (copied from Bun) | Target | Who could notice |
| --- | --- | --- | --- | --- |
| 1 | Config parsing | Env values parsed with JS `Number()` rules; limits held as floats so a bad value becomes `NaN` and disables the limit | Typed config (`u64`, `Duration`); refuse to start on an invalid value with a clear message | Operators with a malformed env var |
| 2 | Content types | 1,166-entry table generated from Bun, including its mistakes (`.rs`, `.xyz`, `.ts`); `content-disposition` on PDFs, zips and others | A standard MIME crate; `; charset=utf-8` on text types; no `content-disposition` | Sites serving unusual file types |
| 3 | Static files | Any method serves a file; `/dir` is 404; no ETag / Last-Modified; only lowercase `.html` is injected; `</body>` matched case-sensitively | GET / HEAD only (405 otherwise); redirect `/dir` to `/dir/`; ETag + conditional requests (304); inject `.html` and `.htm` case-insensitively | Browsers (better caching); nothing should break |
| 4 | Bad input | Malformed encoding, empty Host and similar return 500 with Bun's `Something went wrong!` | 400 with a short JSON error; one error shape across the server | Clients parsing error bodies (none known) |
| 5 | Unknown sites | Identity cookie minted and `/__events` upgraded for sites that don't exist; error pages carry no cookie | 404 before any identity work; reject the upgrade; cookie rules that don't depend on how the error was raised | Nobody |
| 6 | `/__events` limits | No per-site or per-IP socket cap, no Origin check, 16 MB inbound messages | Caps per site and per IP; small inbound message limit; decide on an Origin check | Abusive clients |
| 7 | `/__fn` responses | Status and headers coerced with JS rules; non-string body is JSON but labelled `text/plain`; a user `Content-Type` is appended to the default (`application/json, …`); `Set-Cookie` from a returned `Response` comma-joined | Typed conversion: user headers replace defaults case-insensitively; JSON bodies labelled `application/json`; every `Set-Cookie` preserved; invalid status or header is a clear 500 | Site code relying on the mislabelled content type |
| 8 | `/__fn` requests | Query and header maps ordered by JS object-key rules (integer-like keys first) | Plain maps; repeated headers joined; no ordering emulation | Nobody (key order of a JSON object) |
| 9 | KV values | Non-JSON values accepted and served as `application/json` (then `ctx.kv.get` throws); a delete of an absent key is broadcast; values re-serialised with JS key order for frames | Reject non-JSON writes with 400; no broadcast for no-op deletes; send the stored text unchanged | Clients storing non-JSON over `/__kv` |
| 10 | Per-user keys | `user:` prefix matched case-insensitively by SQL `LIKE` | Case-sensitive match | Nobody |
| 11 | Rate-limit client IP | "Internal" addresses detected by string prefix; `X-Forwarded-For` trusted even with no proxy in front | Parse addresses; trust forwarded headers only from configured proxy ranges | Operators running without a proxy |
| 12 | Custom-domain IPs | `SINGLEPAGE_PUBLIC_IPS` compared as strings | Compare parsed addresses | Operators using non-canonical IPv6 |
| 13 | Cron | Local time zone; hand-mapped JS-only expression forms | Explicit UTC, or a `timezone` field in `singlepage.json`; keep the cheap mappings, document the rest | Sites on a server with a non-UTC `TZ` |
| 14 | Site `.env` | A port of Bun's own dotenv parser | A standard dotenv crate | Sites with unusual quoting in `.env` |

Outcome: `crates/server/src/js.rs`, `mime_table.rs` and the dotenv port can be
deleted or shrunk to almost nothing.

## Stage 2: CLI

| # | Item | Today | Target |
| --- | --- | --- | --- |
| 15 | Argument parsing | Hand-written to keep Bun CLI quirks (`--help` is an unknown command; usage goes to stdout) | `clap`: real `--help` / `--version`, per-command help, errors on stderr, conventional exit codes |
| 16 | `init` re-run | Creates a second site (`<name>-1`) and drops the `cron` map | Detect the existing project; refresh the guide only; never drop config |
| 17 | Failed initial uploads | Never retried until the file changes | Retry on the next pass |
| 18 | Missing `public/` / `server/` / `cron/` | `watch` exits | Treat as "not present" without deleting remote files; keep watching |
| 19 | Admin token handling | `rotate-key` / `delete` copy a token from the environment into the credentials file | Never persist a token the user didn't ask to save |
| 20 | Endpoint given as an IP | Server builds an invalid site URL; domain commands fail | Validate at `init`; clear error |
| 21 | Output | Byte-identical to the Bun CLI | Free to improve; update the README and agent guide to match |

Outcome: the CLI's `js.rs` and its golden files against the Bun CLI go away.

## Stage 3: structural

These are larger and each needs its own design note.

- **Native web APIs in the sandbox.** Today a 258 KB bundle of JavaScript
  polyfills (core-js, whatwg-fetch, …) is evaluated into every context. Replace
  them incrementally with Rust-backed implementations (`URL`, `Headers` /
  `Request` / `Response`, `structuredClone`, `AbortController`), measuring
  context build time and idle memory. Text encoding and base64 are already done.
  Re-evaluate LLRT's module crates as a source.
- **Host-call format.** Site code and the host exchange JSON strings and
  base64 because deployed bundles call `__host_crypto` / `__host_random` that
  way. Replace them with binary-capable calls in the runtime and the bundler's
  crypto shim together; there are no deployed bundles to keep working. This also unlocks
  public-key crypto (`RS256`, `ES256`) if wanted.
- **Database split.** `site.sqlite` / `kv.sqlite` / `app.sqlite`, as already
  designed in `IDEAS.md` ("SQL access"). Done for the first two; see below.
- **Move shared assets out of `src/`.** The agent guide template, the client
  script and the crypto shim are still read from the Bun source tree. Move them
  into the crates that use them when the Bun server and CLI are deleted, and
  build the sandbox runtime with the embedded Rolldown so the build needs no Bun.
- **Sandbox isolation.** Unchanged from `docs/rust-rewrite.md`: QuickJS under
  `wasmtime` remains the hardening option behind the engine seam.

### Design note: shared assets and the sandbox runtime (done)

What lives where, now that `src/` is gone:

| Asset | Home | Used by |
| --- | --- | --- |
| Injected client | `crates/server/src/inject.js` | `include_str!` in `inject.rs` |
| Agent guide template | `cli/singlepage/skill-template.md` | `include_str!` in `docs.rs` |
| `node:crypto` and Node-globals shims | `cli/bundler/shims/` (hand-written source; no longer extracted from `bundle-shims.ts`) | `builtins.rs` |
| Sandbox runtime sources | `crates/sandbox/runtime/*.js` (the old shared modules merged with the native overrides: one copy of each) | the build below |
| Sandbox runtime npm polyfills | `crates/sandbox/runtime/package.json` + `package-lock.json` (core-js, whatwg-fetch, event-target-shim, abortcontroller-polyfill, @ungap/structured-clone; exact pins) | the build below |
| Sandbox runtime bundle | `crates/sandbox/src/js/sandbox-runtime.js` (checked in, generated) | `include_str!` in `js.rs` |
| Runtime licences | `crates/sandbox/THIRD_PARTY_NOTICES` (generated) | shipping the server |

The runtime is built the way the bundler's Node polyfills already were: a
generator in the CLI workspace (`cli/bundler/src/regen.rs`, run by `cargo run
--manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`)
bundles `runtime/index.js` with the embedded Rolldown into one IIFE and writes
the artifact and its notices. It lives in the CLI workspace because the server
workspace must never depend on Rolldown (`build_guard`). Building the server,
the CLI or the image needs only Cargo; regenerating needs `npm ci --prefix
crates/sandbox/runtime` (Node's npm and the registry) and nothing else.

Two staleness checks: the artifact's first line records a SHA-256 of the
runtime's sources, `package.json` and lockfile, which `crates/sandbox/tests/artifact.rs`
recomputes (no Rolldown or npm needed, so it always runs); and
`cli/bundler/tests/artifacts.rs` regenerates and compares the whole output when
the runtime's packages are installed (it catches a changed `node_modules`, a
generator change or a Rolldown upgrade).

The switch from `Bun.build` to Rolldown changed the bundle but not its
behaviour: the sandbox tests and conformance suite pass unchanged. It is now
minified with names kept (250 KB to 104 KB): in `tests/bench.rs` a cold context
builds in the same ~5.9 ms as before and an idle one takes ~1.02 MB instead of
~1.14 MB (unminified, Rolldown's output was ~0.8 ms slower to build). The bundler's corpus test, which compared Bun's and Rolldown's
bundles, now compares against results recorded from its last passing run
(`cli/bundler/tests/fixtures/corpus/expected.json`).

### Design note: database split (done)

Written up in `docs/storage.md`: the file layout, what lives where and why,
the schema stamps, pragmas, transactions and where `app.sqlite` fits. In
short: `sites/<site>/data/site.sqlite` (meta, logs) and `data/kv.sqlite` (kv
and a trigger-maintained `usage` row), each with its own connection and lock,
`STRICT` tables, an `application_id` + `user_version` stamp checked on open
(an unknown file is refused, not read), WAL everywhere, `synchronous = FULL`
for KV and meta writes and `NORMAL` for log appends. No operation spans the
two files; site deletion renames the directory aside before removing it so a
crash can't leave half a site. There is no migration from `data/db.sqlite`
(decision 5): the class-column upgrade, counter seeding and the Bun-written
fixture are gone, and an old `db.sqlite` is ignored.

## Tests

- The conformance suite becomes the Rust server's own specification: remove
  `CONFORMANCE_TARGET` and `perTarget`, and rewrite each `// QUIRK:` test to
  assert the new behaviour as its item lands.
- The CLI's golden files recorded from the Bun CLI are replaced by snapshot
  tests of the Rust CLI's own output.

## Decisions taken

1. Sequencing: clean up before cutover (above).
2. Item 9: non-JSON KV writes are rejected with 400.
3. Item 13: cron runs in UTC. A per-site `timezone` can be added later.
4. Item 14: use a standard dotenv crate; no audit needed.
5. Stage 3 database split happens now with no migration: `site.sqlite`
   (meta + logs) and `kv.sqlite` (kv + counters). `app.sqlite` arrives with
   `ctx.sql`, which is still a separate feature.
6. Stage 3 host-call format: replace the JSON / base64 calls outright; no
   compatibility period.
7. Tests: the conformance suite stays on `bun test` for now (Bun remains a
   dev-only tool, also used to install the bundler corpus; the sandbox runtime
   is now built with Rolldown). Porting it to Rust is optional later work.

## How to start (when picked up)

State at the time of writing: the Rust server (`crates/server`,
`crates/sandbox`) passes the conformance suite at parity with Bun; the Rust
CLI and bundler live in their own workspace under `cli/`; the Bun server and
CLI in `src/` still exist and are still what production runs. (Since then
the Bun sources have been deleted; production runs the Bun image until
cutover.)

1. **Suite first.** In `conformance/`, remove `CONFORMANCE_TARGET` and
   `perTarget`, keep the Rust side of each branch, and make Rust the default
   server. From here the suite is edited alongside each behaviour change.
2. **Stage 1 (server) and stage 2 (CLI) in parallel.** They are in separate
   Cargo workspaces and don't share files. Rewrite the README sections and
   `skill-template.md` as behaviour changes; the agent guide must describe the
   new behaviour.
3. **Stage 3**, one design note per item, in this order: move shared assets
   out of `src/` and delete the Bun server and CLI; database split; host-call
   format; native web APIs.
4. **Cutover** (phase 8 in `docs/rust-rewrite.md`): amd64 image build, delete
   the production site, deploy (Kamal builds `Dockerfile`), recreate the site
   with the Rust CLI.

Known gaps to fold in while here:

- `jsonwebtoken` fails in server code because the `node:crypto` shim has no
  `KeyObject` / `createSecretKey` (see the correction in
  `docs/rolldown-findings.md`). Fix it with the host-call work, or
  point the agent guide at `jose`.
- The third-party notices (`cli/bundler/THIRD_PARTY_NOTICES`,
  `crates/sandbox/THIRD_PARTY_NOTICES`) cover the embedded JavaScript packages
  only; Rust crate licences need `cargo-about` or similar before either binary
  is distributed.
- `Dockerfile` has only been built for arm64.

## Not in scope

Preview slots (`docs/preview-slots.md`), `ctx.sql`, `ctx.ai`, `ctx.queue`, and
QuickJS under `wasmtime`. They are easier after this cleanup, not part of it.
