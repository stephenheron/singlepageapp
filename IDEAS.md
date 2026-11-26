# Future ideas

A running list of things we want to improve. Each entry notes how it works today
(with file pointers) and the direction we're leaning — not a committed design.

---

## Abuse & resource limits (shared-host hardening)

The shared-host hardening theme is now covered end to end (per-context
heap/stack/deadline in `crates/sandbox`, SSRF + 5 MB response cap on `ctx.fetch`,
hashed deploy keys, signed identity, inbound body-size caps, per-site storage
quotas, and per-client rate limiting — all in Recently shipped). Nothing queued
here right now; possible follow-ups if abuse patterns show up in practice:

- **Distributed / shared rate-limit state.** The token bucket is per-process
  (`crates/server/src/ratelimit.rs`), so it resets on redeploy and wouldn't coordinate across
  multiple app instances. Fine for a single droplet; revisit if we scale out.
- **Edge rate limiting.** A coarse per-IP cap in Caddy (needs the third-party
  `caddy-ratelimit` module + a custom image) would reject floods before they
  reach the app at all — defense-in-depth on top of the in-process limiter.

## Capability primitives (batteries for real apps)

Server/cron handlers get a fixed `ctx` (`kv`, `console`, `fetch`, `json`, `text`,
`html`, `user`, `env`) built in `crates/sandbox/src/js.rs`. These two extend that surface so sites can
do useful work without leaving the sandbox or managing their own secrets.

### AI primitive (`ctx.ai`)

Today a handler that wants an LLM has to call out through `ctx.fetch` with its own
provider key — which means the site has to store a secret (private KV at best) and
we have no visibility or metering. Given the project is already agent-oriented
(`init` installs a Claude skill + `AGENTS.md`), a first-class AI call is a natural
differentiator: "the host where agents build AI-native apps without juggling API
keys."

Leaning toward: a `ctx.ai` helper (e.g. `ctx.ai.generate({ prompt })` /
`ctx.ai.embed(...)`) where the **host** holds the provider key, calls go through the
existing SSRF-safe fetch path, and usage is metered per site. Default to the latest
Claude models. Open questions: per-site budgets/quotas (ties into the abuse-limits
work above), streaming vs. single-shot from inside a sandboxed run, and whether the
host key is shared or per-site-configurable.

### Background jobs / queue (`ctx.queue`)

Cron exists (`crates/server/src/cron.rs`, scheduled from the `cron` map in `singlepage.json`), but
there is no on-demand async work: a server function must do everything within its
60 s request deadline (`crates/server/src/functions.rs`), so anything slow or flaky (sending email,
calling a model, hitting a third-party API) blocks the response and dies with it.

Leaning toward: a per-site queue — `ctx.queue.enqueue(job, payload)` from a server
function, with workers running the same `cron/`-style sandboxed handlers, plus
retries with backoff and a dead-letter view. Reuses the existing sandbox + per-site
SQLite (`crates/server/src/kv.rs`) for durable job state; needs a concurrency cap that respects the
global sandbox budget (see abuse-limits #1, rate limiting). Pairs naturally with the AI primitive
(offload slow generations) and any future email helper (magic links, notifications).

### SQL access (`ctx.sql`) and splitting the per-site database

Today each site has one SQLite file, `sites/<site>/data/db.sqlite` (`crates/server/src/kv.rs`),
holding three tables: `kv`, `logs` and `meta` (deploy key hash, custom domains,
deploy timestamps, KV quota counters). Site code only reaches it through
`ctx.kv`; there is no relational store.

Leaning toward: give server/cron code raw SQL (`ctx.sql`) over its **own** file,
and split the current file by owner at the same time:

| File | Contents | Who can touch it |
| --- | --- | --- |
| `site.sqlite` | `meta` + `logs` | Platform only |
| `kv.sqlite` | `kv` + its quota counters | Site code, only via `ctx.kv` / `/__kv` |
| `app.sqlite` | Whatever tables the site creates | Site code, raw SQL via `ctx.sql` |

Why site SQL must not reach the existing tables: writing `meta` could replace
the deploy key hash, attach domains without the admin token, or reset quota
counters; raw writes to `kv` would skip the quota, the 256 KB value cap, the
visibility classes and the change broadcast; `logs` could be rewritten.

`ctx.sql` rules: backend only (no browser route), `ATTACH` and extension loading
blocked, a file-size cap (`max_page_count`), and a per-query time limit tied to
the call deadline. No live browser subscriptions on SQL tables at first; KV
stays the realtime store.

Things to get right:

- **Quota counters move with KV.** `kv_bytes` / `kv_rows` are updated in the same
  transaction as the KV write (`kvSet`), so they belong in a small table inside
  `kv.sqlite`, not in `meta`.
- **Don't reuse the name `db.sqlite` for the user database.** Every existing
  site's `db.sqlite` holds its deploy key hash; a skipped or half-finished
  migration, or a restored backup, would hand it to site code. Use `app.sqlite`,
  or stamp user files with `application_id` and refuse any file without it.
- **Migrate eagerly at startup.** `domains.rs` skips sites whose database file is
  missing when it builds the routing index, so a lazy migration would drop
  custom domains. Per site: checkpoint the WAL, rename `db.sqlite` →
  `site.sqlite`, copy `kv` rows + counters into a new `kv.sqlite`, drop `kv`
  from `site.sqlite`.
- Site deletion must close all three handles.

The change is small in code: every caller goes through the helpers in `kv.rs`,
and only `domains.rs` and a few test files name the file. It also helps the
preview-slots plan (`docs/preview-slots.md`): `preview reset --from-live` can
copy `kv.sqlite` alone, leaving the deploy key hash and domains behind.

<!--
Recently shipped (in the Bun implementation, since ported to `crates/server`;
the .ts file names are from then):
- Per-client rate limiting: an in-process token bucket (`ratelimit.ts`, limits in
  `rateLimits()`, env-overridable) gates the expensive/writable routes — every
  `/__fn/*` request and `/__kv` + `/__me/kv` mutations — keyed by client IP + site,
  returning 429 on a sustained flood. Client IP is the rightmost non-internal
  `X-Forwarded-For` entry (spoof-resistant behind Caddy/kamal-proxy). See
  index.ts, ratelimit.ts, config.ts, ratelimit.test.ts.
- Per-site storage quota: `kvSet` enforces per-site byte + key caps and a per-user
  `user:<id>:*` key cap (`kvQuota()` in config.ts, env-overridable), throwing
  `KvQuotaError` → 507 at the `/__kv` and `/__me/kv` boundaries. Byte/row totals
  are kept as running counters in the `meta` table (seeded once in `ensureDb`) so
  writes stay O(log n) instead of scanning every value. See config.ts, kv.ts,
  identity.ts, quota.test.ts.
- Inbound body-size caps: a global `maxRequestBodySize` on `Bun.serve`
  (`MAX_REQUEST_BODY_BYTES`, env-overridable) as a host-memory backstop, plus a
  256 KB `MAX_KV_VALUE_BYTES` cap on `/__kv` and `/__me/kv` PUTs via
  `readLimitedBody` (checks Content-Length then actual byte length). See
  config.ts, index.ts, kv.ts, identity.ts.
- Anonymous end-user identity (signed sp_uid cookie): per-visitor `ctx.user` in
  server functions, `user.id()` + private `user.kv` on the page, `/__me` endpoint.
  See identity.ts.
-->
