# Plan: preview slots and releases (preview → promote → live, with history)

Status: proposal, not started. Scope is the platform and the `singlepage`
CLI only. Written against the Bun implementation (`src/*.ts`), since deleted:
the module names below map onto `crates/server/src/` (`sites.rs`, `storage/`,
`env.rs`, `functions.rs`, `identity.rs`, `cron.rs`, `api.rs`), the sandbox
onto `crates/sandbox/`, and `src/cli.ts` onto `cli/singlepage/`.

## Problem

Today `singlepage watch` pushes each save straight to `sites/<name>/`, which is
what `<name>.<BASE_DOMAIN>` serves. Nobody can see a change before it goes live,
nothing can be rolled back, and there is no record of what was live when.

## Goal

Each site gets one **preview slot**:

```
<name>.<BASE_DOMAIN>            ->  sites/<name>/            (live, unchanged)
preview--<name>.<BASE_DOMAIN>   ->  sites/<name>/preview/    (preview)
```

- `watch` deploys to preview by default. Live reload works there the same way.
- `singlepage promote` copies preview to live in one step, and records it as a
  numbered **release** (`v1`, `v2`, …).
- `singlepage releases` lists the history. `singlepage rollback` goes back to the
  previous release, and `singlepage rollback --to v7` goes to any retained one.
- `singlepage diff v6 v7` shows which files changed between two releases.

Releases are versions of **code only**: `public/`, `server/`, `cron/`,
`singlepage.json`, `.env`. KV data in `data/` is never versioned or rolled back
(see "Releases" below).

Out of scope for v1: several named previews per site, per-branch previews,
access control on previews (see open questions).

## Core idea: a preview is a "site key"

Almost every module keys its state on a `site` string and builds paths as
`join(SITES_DIR, site, …)`. That includes `kv.ts` (db cache), `events.ts`
(sockets), `sandbox.ts` (module pools), `cron.ts`, `env.ts`, `identity.ts` (HMAC
input) and `index.ts` (rate-limit buckets). The plan doesn't thread a new
`slot` argument through all of them. Instead, it uses the hostname label itself
as the key:

- `preview--foo` is the site key for foo's preview.
- **It can't collide with a real site.** `slugify` (`src/api.ts`) collapses `-{2,}`
  to `-`, so no real site name ever contains `--`.
- **`siteFromHost` needs no change.** It already returns the single label
  `preview--foo` (`src/sites.ts`).
- **One new helper resolves keys to directories.** Every
  `join(SITES_DIR, site, …)` is replaced with it:

```ts
// src/slots.ts
export const PREVIEW_PREFIX = "preview--";
export function parseSiteKey(key: string): { name: string; preview: boolean } {
  return key.startsWith(PREVIEW_PREFIX)
    ? { name: key.slice(PREVIEW_PREFIX.length), preview: true }
    : { name: key, preview: false };
}
export const previewKey = (name: string) => PREVIEW_PREFIX + name;
export function siteDir(key: string): string {
  const { name, preview } = parseSiteKey(key);
  return preview ? join(SITES_DIR, name, "preview") : join(SITES_DIR, name);
}
```

With this, a preview automatically gets separate sockets, sandbox pools, rate-limit
buckets, `sp_uid` identities and its own SQLite DB at
`sites/<name>/preview/data/` (`site.sqlite` and `kv.sqlite`).

## Decisions (with recommendations)

| Question | Recommendation | Why |
| --- | --- | --- |
| Preview KV/logs | **Separate DB** (falls out of `siteDir`). Add `preview reset --from-live` to seed it with a copy of live KV. | A preview must never corrupt live data. |
| Preview `.env` | Separate file at `sites/<name>/preview/.env`. CLI uploads `.env.preview` if present, else `.env`. | Lets you point preview at test API keys. |
| Preview cron | **Off.** `startCron`/`rescheduleSite` skip preview keys. Add a manual `singlepage cron run <job> --preview` later. | Otherwise jobs run twice (duplicate emails and API calls). |
| Custom domains | Never served on a preview. Already true: the domain index is keyed by real site name, so `primaryDomain("preview--x")` is null and there's no redirect. | — |
| TLS | Nothing to do. `isKnownHost` → `siteExists(previewKey)` → true once the preview dir exists, so Caddy issues a cert on first visit. | — |
| Indexing | Add `X-Robots-Tag: noindex` to every preview response. Don't list previews on the apex page. | Unlisted, not secret. |
| Auth for promote | Deploy key (the same key that can already write live today). | Doesn't widen any permission. |
| What `watch` targets | **Preview by default**, with `--live` to keep the old behaviour. | This is the point of the feature. It's a breaking change for existing users, so call it out in the CLI output and README. |
| Quotas | A preview gets its own KV quota (so a site can use up to 2× storage). Acceptable for v1. | — |

## Server changes

### 1. `src/slots.ts` (new)
`parseSiteKey`, `previewKey`, `siteDir` (above), plus
`siteExists(key)`. For a preview, that means the parent exists **and**
`sites/<name>/preview/` exists.

### 2. Replace path joins with `siteDir(key)`
Every runtime `join(SITES_DIR, site, …)`:
- `src/sites.ts`: `serveStatic`, `siteExists`
- `src/kv.ts`: `ensureDb`, `handleKv` existence check
- `src/env.ts`: `readSiteEnv`
- `src/server.ts`: `handleServer` existence check
- `src/identity.ts`: `handleMe` existence check
- `src/sandbox.ts`: `resolveScript`, and the relative-path calculation at ~L483
- `src/cron.ts`: `readCronConfig`

Leave these as they are (they enumerate real sites at the top level): `startCron`,
`apexResponse`, `uniqueSiteName`, and the domain index in `domains.ts`.

### 3. Sandbox confinement (security)
`sites/<name>/preview/` sits **inside** the live site root. Without a fix, live
server code could `import "../preview/server/x.js"`. Tighten `resolveScript`
(and module import resolution) so that for a live key it rejects anything under
`preview/` or `data/`. Add a test.

### 4. `src/index.ts`
- Add `X-Robots-Tag: noindex` when `parseSiteKey(site).preview`.
- Nothing else changes. Routing, reserved routes and rate limits already work
  per key.

### 5. `src/cron.ts`
`rescheduleSite(key)` returns early for preview keys. `onSourceChange` in
`api.ts` therefore never schedules preview cron.

### 6. API (`src/api.ts`)

| Method & path | Auth | Purpose |
| --- | --- | --- |
| `PUT/DELETE /api/sites/<name>/files?path=<rel>&slot=preview` | deploy key | Same as today, written under `sites/<name>/preview/`. Creates the preview dir on first write. |
| `POST /api/sites/<name>/promote` | deploy key | Preview → live (below). |
| `POST /api/sites/<name>/rollback` `{ to?: number }` | deploy key | Restore a release (default: the one before current). See "Releases". |
| `GET /api/sites/<name>/releases` | deploy key | List retained releases, newest first, plus `current` and `liveDirty`. |
| `GET /api/sites/<name>/releases/<id>` | deploy key | One release's manifest (file paths, hashes, sizes). |
| `POST /api/sites/<name>/releases` `{ message?: string }` | deploy key | Snapshot current live as a release without changing it. |
| `DELETE /api/sites/<name>/preview` | deploy key | Wipe the preview (files + DB + sockets + pools). |
| `POST /api/sites/<name>/preview/reset` `{ fromLive?: true, fromRelease?: number }` | deploy key | Wipe the preview, then optionally copy live's code and KV into it, or materialise a release's code into it (KV stays empty). |

Implementation notes:
- **Key checks always run against the parent site.** `verifyDeployKey(name)` reads the
  hash from the **live** meta table. Keep the existing order: check the site
  exists first, then the key, so a check never creates a DB as a side effect.
- **One code path for both slots.** `resolveSiteFile(key, rel)` takes the slot's root
  from `siteDir`, so the allow-list and traversal guard are identical in both.
  Uploads to live can never touch `preview/`, because `preview/` isn't in `WRITABLE_ROOTS`.
- **Upload side effects use the preview key.** `notifyReloadForPath` and
  `onSourceChange` get the preview key, so only preview tabs reload.
- **`metaSet(name, "preview_deployed_at", …)`** goes on the parent, so the apex
  page or CLI can show "preview updated 2 min ago".
- **Site deletion also tears down the preview.** It stops cron, invalidates sandbox
  pools, closes sockets and closes the DB for `previewKey(name)` as well as the
  live key, **before** the `rm -rf`, which already removes the preview dir.

### 7. Promote (`src/slots.ts` → `promote(name)`)
"Code" means `public/`, `server/`, `cron/`, `singlepage.json`, `.env`. Live
`data/` and `preview/` are never touched.

1. Take a per-site promote lock (an in-memory `Set<string>`). Reject concurrent
   promote/rollback with 409.
2. **Baseline.** If the site has no releases yet (every existing site at rollout),
   snapshot current live as `v1`, tagged `source: "baseline"`, so the first
   promote can be rolled back too.
3. Snapshot the preview's code into the object store and write the next release
   manifest (below).
4. Materialise that manifest into `sites/<name>/.next/` with hard links.
5. For each code entry, `rename` live → `.old/<entry>` and `.next/<entry>` → live,
   then `rm -rf .old/`. Renames on one filesystem are near-instant, so the
   window where live is mixed is milliseconds. Leave out `.env` if the release has none.
6. `invalidateSite(name)`, `await rescheduleSite(name)`, then
   `broadcast(name, "change", "/")`. The client reloads on any non-CSS change, so
   no client change is needed.
7. `metaSet(name, "deployed_at", now)`, `metaSet(name, "promoted_at", now)` and
   `metaSet(name, "current_release", id)`.

**Rollback** is steps 4–7 with an existing manifest as the source. There is no
`.prev/` directory: history lives in the release store (next section).

### 8. Releases (version history)

**Why not the `releases/<id>/` + pointer layout.** It would make every resolver
(`serveStatic`, `resolveScript`, `readCronConfig`, …) read a pointer, and `data/`
would have to live outside the release dir. Instead, live stays a plain
directory exactly as today, and releases are an **archive beside it** that
promote and rollback copy *from*. No resolver changes beyond `siteDir`.

#### Layout

```
sites/<name>/
  public/ server/ cron/ singlepage.json .env   # live, unchanged
  data/                                         # KV, never versioned
  preview/                                      # preview slot
  .releases/
    objects/ab/cdef…                            # content-addressed blobs (sha256)
    manifests/1.json 2.json …                   # one per release
```

A manifest is small and immutable:

```json
{
  "id": 7,
  "createdAt": 1795000000000,
  "source": "promote",          // "baseline" | "promote" | "rollback" | "snapshot"
  "restoredFrom": null,         // set when source = "rollback"
  "message": "new pricing page",
  "files": { "public/index.html": { "sha256": "ab…", "size": 5120, "mode": 420 } }
}
```

- **Objects are deduplicated.** Each file is stored once, named by hash. Ten
  releases of a site that changes one file each time cost about one copy of the
  site plus ten changed files. Snapshotting hashes each file; anything already in
  `objects/` is skipped.
- **Materialising uses `link()`**, not copies, so a promote or rollback costs a
  few syscalls per file whatever the file sizes. Everything is under
  `sites/<name>/`, so it's always the same filesystem. Fall back to copy if
  `link` fails (`EXDEV`/`EPERM`).
- **History is append-only.** Rolling back to `v4` while on `v7` writes a new
  `v8` with `source: "rollback", restoredFrom: 4`, pointing at the same objects.
  Nothing is rewritten, `releases` shows exactly what was live when, and
  "rollback the rollback" is just `rollback` again (to `v7`).
- **IDs are per-site integers**, allocated as `max(existing) + 1` under the
  promote lock. Manifests are written to a temp file and renamed, so a crash
  never leaves a half-written release.
- **`current_release`** in meta is for display only. Nothing resolves files
  through it.

#### Hard-link hazard: never write in place

Once live files are hard links into `objects/`, writing a live file in place
would silently rewrite the blob and corrupt every release that shares it.
Today the upload handler does exactly that (`Bun.write(abs, …)` in `src/api.ts`,
`PUT …/files`), and `watch --live` still uses it.

**Fix (must ship with releases):** every write under a site root goes to a temp
file in the same directory, then `rename`s over the target. That replaces the
directory entry and breaks the link, leaving the blob intact. The same applies to
`preview/reset` and `.env` sync. Object files are also made read-only (`0444`)
as a backstop. Add a test that does a live upload after a promote and checks the
previous release's object hash is unchanged.

#### Live edits outside promote

`watch --live` and direct uploads still change live without creating a release.
That's deliberate: a release per save would be noisy. Instead, `GET …/releases`
returns `liveDirty: true` when live's files no longer match the current
manifest (compare sizes and mtimes first, hash only on mismatch). The CLI shows
"live has unreleased changes" and `rollback` warns that those changes will be
lost unless you `promote` or `release` first.

`singlepage release -m "…"` (`POST /api/sites/<name>/releases`) snapshots
current live as a new release with `source: "snapshot"`, for people who stay on
`--live`.

#### Retention and quota

- Keep the **20 most recent releases** (constant `RELEASE_RETENTION`). The current
  release and the baseline are never pruned.
- Pruning runs at the end of promote/rollback, under the lock: delete old
  manifests, then mark-and-sweep `objects/` against the remaining ones.
- `.releases/objects/` counts toward a new per-site **release storage cap**
  (e.g. 200 MB, alongside the KV quota in `kv.ts`). Promote returns 507 if
  snapshotting would exceed it, before touching live.

#### KV is not versioned

Restoring `v3` code against today's `data/` is the expected behaviour: data is
live-owned and moves forward only. If old code can't read newer data, that's on
the site, same as any app rollback. The CLI rollback prompt says so in one line.
Versioning KV (snapshotting `kv.sqlite` per release) is out of scope; see open
questions.

#### Confinement

Add `.releases/` to the paths live server code can't import or read (section 3),
next to `preview/` and `data/`. `serveStatic` only serves `public/`, so nothing
is exposed over HTTP. Site deletion already removes it with the `rm -rf`.

## CLI changes (`src/cli.ts`)

| Command | Behaviour |
| --- | --- |
| `singlepage watch` | Uploads to **preview** (`&slot=preview`). Prints the preview URL. `--live` gets the old behaviour. |
| `singlepage promote [-m <msg>]` | Prints a short diff summary (files changed since live). Asks for confirmation (`-y` skips it), then calls promote and prints the new release id. |
| `singlepage rollback [--to <id>]` | Shows the target release and the file diff, warns if live has unreleased changes, asks for confirmation, then calls rollback. Default target is the release before current. |
| `singlepage releases` | Table of id, age, source (`promote`/`rollback ← v4`/`snapshot`/`baseline`), message, file count, and a `*` on current. |
| `singlepage releases show <id>` | That release's file list with sizes. |
| `singlepage diff <a> [<b>]` | File-level diff (added / removed / changed) between two releases, or between a release and current live. Computed in the CLI from the two manifests, so no diff endpoint is needed. |
| `singlepage release -m <msg>` | Snapshot current live as a release (for `--live` users). |
| `singlepage preview reset [--from-live]` | Wipes the preview, optionally reseeded from live. |
| `singlepage preview url` | Prints the preview URL. |

- **`.env` handling.** In preview mode, `watch` uploads `.env.preview` when it exists, falling back to `.env`.
  The same `envSyncBlocked` check applies to both, and `init` gitignores
  `.env.preview`.
- **Preview URL.** Built from `singlepage.json`'s `url` by prefixing the host label with
  `preview--`. No server call is needed.
- **Agent guide.** Update `src/skill-template.md` and the README to describe the
  preview → promote flow, so agents deploy to preview and ask before promoting.

## Constraints to remember

- **Name length.** A DNS label is at most 63 chars, and `preview--` adds 9, so site names must be
  ≤ 54 chars. `slugify` doesn't cap length today, so add a cap in `POST /api/sites`.
- **Local dev just works.** `preview--foo.localhost` resolves to 127.0.0.1 like any
  `*.localhost`.
- **Wildcard DNS covers it.** `preview--foo` is a single label, so `*.BASE_DOMAIN` already matches it.

## Rollout order

1. **`slots.ts` and the path refactor.** No behaviour change on its own. The existing
   tests must stay green.
2. **Sandbox confinement fix**, with a test (worth doing on its own anyway).
3. **Preview serving and uploads.** `slot=preview`, noindex, cron skip,
   delete/reset teardown.
4. **Write-via-rename for all site file writes.** No behaviour change on its own,
   but releases depend on it.
5. **Release store.** Object store, manifests, baseline snapshot, retention/GC,
   storage cap, `GET …/releases`.
6. **Promote and rollback.** Built on the release store, plus the lock.
7. **CLI.** `watch` defaults to preview, plus `promote`, `rollback`, `releases`,
   `diff`, `release` and `preview` commands.
8. **Docs.** README, agent template, IDEAS.md "Recently shipped".

## Tests

- **`slots.test.ts`:** `parseSiteKey`/`siteDir`, and confirm `slugify` can never
  produce `--`.
- **`sites.test.ts`:** `siteFromHost("preview--foo.<base>")`, and
  `isKnownHost` is false until the preview dir exists.
- **`auth.test.ts`:** slot uploads use the parent's deploy key, another site's key
  is rejected, and a preview upload to a missing site returns 404 without creating a DB.
- **`sandbox.test.ts`:** live code can't import from `preview/` or `data/`, and
  preview code can't escape `preview/`.
- **Promote/rollback:** live serves the new content, KV `data/` is untouched,
  server-fn pools are invalidated, cron is rescheduled, and a concurrent promote
  gets 409.
- **`releases.test.ts`:**
  - The first promote on an existing site creates a `baseline` v1 and a v2.
  - Identical files share one object.
  - `rollback --to` appends a new release with `restoredFrom` and serves the old content.
  - A live upload after a promote leaves every object's hash unchanged (the hard-link hazard).
  - Retention prunes manifests past 20 but never the current or baseline, and GC
    removes only unreferenced objects.
  - `liveDirty` flips after a `--live` upload.
  - The storage cap returns 507 without touching live.
  - A crash between manifest write and swap leaves live serving the old release.
- **`sandbox.test.ts`:** live code can't import from `.releases/`.
- **Cron:** a preview `singlepage.json` with a `cron` map schedules nothing.
- **Delete:** removes the preview and closes its sockets, pools and DB.

## Open questions

1. **Gating previews.** Should they be public-but-unlisted (v1), or need a cookie
   set via a `?token=` link minted by the CLI?
2. **Promoting KV.** Should promote ever copy KV (e.g. `readonly` config keys)
   from preview to live, or is KV always live-owned?
3. **Who can promote.** Is the deploy key right, or should promote be split into
   its own key so a CI/agent can deploy previews but not go live?
4. **KV snapshots per release.** Worth offering an opt-in `promote --with-data`
   that copies `kv.sqlite` (via `VACUUM INTO`) into the release, so a rollback can
   restore data too? It's expensive and surprising by default, so it's left out of v1.
5. **Retention knob.** Is a fixed 20 releases / 200 MB fine, or should it be
   per-site config in `singlepage.json`?
6. **Release from git.** Should `promote` record the local git commit SHA (and
   dirty flag) in the manifest when the CLI runs inside a repo? It's cheap and makes
   `releases` far more useful.
