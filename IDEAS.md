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
`html`, `user`, `env`) built in `crates/sandbox/src/js.rs`. These extend that surface so sites can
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
SQLite (`crates/server/src/storage/`) for durable job state; needs a concurrency cap that respects the
global sandbox budget (see abuse-limits #1, rate limiting). Pairs naturally with the AI primitive
(offload slow generations) and any future email helper (magic links, notifications).

### SQL access (`ctx.sql`)

Each site already has two SQLite files split by owner (`docs/storage.md`):
`sites/<site>/data/site.sqlite` (`meta` + `logs`, platform only) and
`data/kv.sqlite` (`kv` + its quota counters, reached only through `ctx.kv` /
`/__kv`). Site code has no relational store.

Leaning toward: give server/cron code raw SQL (`ctx.sql`) over a third file,
`data/app.sqlite`, holding whatever tables the site creates.

Why site SQL must not reach the other two files: writing `meta` could replace
the deploy key hash or attach domains without the admin token; raw writes to
`kv` would skip the quota, the 256 KB value cap, the visibility classes and
the change broadcast, or reset the counters; `logs` could be rewritten.

`ctx.sql` rules: backend only (no browser route), `ATTACH`, extension loading
and `PRAGMA` writes blocked (an authorizer), a file-size cap
(`max_page_count`), and a per-query time limit tied to the call deadline. No
live browser subscriptions on SQL tables at first; KV stays the realtime
store.

Things to get right (the storage side is sketched in `docs/storage.md`,
"Adding `app.sqlite`"):

- **Stamp the file.** `app.sqlite` gets its own `application_id` and is
  refused without it, so a platform file in its place is never handed to site
  code. `user_version` stays the site's, for its own migrations.
- **One more connection.** A third handle in the site's entry in
  `crates/server/src/storage/`, synced at `FULL`; `close_site` and site
  deletion already cover it.

### File uploads (`ctx.files`)

Today a site has nowhere to put a file a visitor hands it. KV values are JSON
text capped at 256 KB (`MAX_KV_VALUE_BYTES`), and `public/` is written only by
the deploy key (`files` in `crates/server/src/api.rs`). An avatar, an
attachment or a photo has to go to a third party through `ctx.fetch`.

Leaning toward: a per-site blob store next to KV.

- **Bytes on disk, metadata in SQLite.** One file per object under
  `sites/<site>/data/blobs/<id>`, and a third database, `data/files.sqlite`,
  with its own `application_id` (the split-by-owner rule in `docs/storage.md`).
  A row holds the id, size, content type, SHA-256, class, owner (`sp_uid`),
  scan state and created time; usage counters are kept by triggers, as in
  `kv.sqlite`. Bytes stay out of SQLite so a large read never holds the
  connection lock, and so the `Range` / `ETag` streaming in `static_files.rs`
  can serve them.
- **Random ids, no caller-chosen keys.** The id is 32 hex characters from the
  OS; the filename is display-only metadata. No overwrite races and no path
  handling. Site code that wants names keeps a KV key pointing at the id.
- **Routes.** `POST /__files` streams the body to disk and answers with the
  id; `GET /__files/<id>` serves it; `DELETE /__files/<id>` removes it. In the
  sandbox: `ctx.files.get / put / delete / list / setClass`. Classes are KV's
  (`private` / `readonly` / `readwrite`), and a new object is `private` until
  site code says otherwise.

Who may upload is the open question. Two modes, not exclusive:

- **Open, but small.** Any visitor can upload from the browser, bounded by a
  per-site anonymous budget far below the site quota (Spacefast does this:
  5 MiB per file, 200 MiB per site for all anonymous uploaders together). Simple
  for site authors; the caps are the only defence.
- **Tickets.** `ctx.files.createUpload({ maxBytes, contentTypes, expiresIn })`
  returns a URL signed with `auth_secret` (HMAC, as the identity cookie is)
  and bound to the site, the limits and the requesting `sp_uid`, single use.
  Site code decides who gets one. The bytes never pass through QuickJS, so
  the heap cap and the 60 s deadline don't limit file size.

Either way a visitor is anonymous: a fresh cookie is a fresh `sp_uid` and IPs
rotate, so per-visitor limits only slow abuse down. The per-site quota is the
cap that holds.

Things to get right:

- **Write path.** Require `Content-Length` and reserve it against the quota in
  memory, so concurrent uploads can't each pass the check. Stream to
  `data/blobs/tmp/` with the cap enforced frame by frame, hashing as it goes,
  then fsync, rename, and insert the row in one transaction that re-checks
  the quota. A periodic sweep removes blob files with no row (a crash between
  rename and commit). Take the lifecycle lock (`lifecycle_lock` in `api.rs`)
  shared around the commit only, not the whole stream, re-checking that the
  site still exists.
- **Uploaded files are served from the site's own origin.** An uploaded HTML
  or SVG page would run there and could read `/__me/kv`. Refuse active
  content at upload (declared type plus the first 512 bytes: HTML, SVG,
  scripts, PE / ELF / Mach-O), and serve every object with
  `X-Content-Type-Options: nosniff`, `Content-Security-Policy: sandbox;
  default-src 'none'`, and `Content-Disposition: attachment` outside a small
  allowlist (raster images, audio, video). The Content-Type is the one stored
  at upload, never sniffed at serve time.
- **Limits.** Per-file cap, per-site bytes and count, per-user count (507, as
  KV), the `write` rate bucket, a cap on concurrent uploads per site and per
  IP, and an idle timeout on the body. Unlike the KV quota these count real
  file bytes.
- **Revocable public links.** A public URL carries a per-site read key
  (`?k=`) that the owner can rotate, so a link that is being abused can be
  killed without deleting the object.
- **Scanning as a state, not a vendor.** An object lands `pending` and is not
  served until a scan marks it `clean`; a hit deletes the bytes and blocks
  the id. The scanner sits behind one function. Start with ClamAV (`clamd`
  sidecar; nothing leaves the box, but the signatures want about 1 GB of RAM).
  Hosted alternatives: MetaDefender Cloud, Cloudmersive, Scanii, attachmentAV;
  not VirusTotal (no commercial use on the free API, and it shares uploads).
  CSAM matching needs a vetted hash service (PhotoDNA Cloud Service, Thorn
  Safer, or Cloudflare's tool if traffic ever goes through Cloudflare) and a
  legal reporting duty; decide that before allowing public image hosting.
- **Events and deletion.** Broadcast changes on `/__events` like KV. The
  store lives under `data/`, so site deletion already removes it;
  `close_site` needs the extra handle.

Not at first: resumable or multipart uploads, image transforms, dedupe, an
S3 backend (tickets map onto presigned URLs if that day comes).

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
