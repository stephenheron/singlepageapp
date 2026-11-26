# Plan: preview slots and releases (preview → promote → live, with history)

Status: done (rollout steps 1–7). README.md describes what shipped. Scope is the server (`crates/server`, `crates/sandbox`)
and the `singlepage` CLI (`cli/singlepage`).

## Problem

`singlepage watch` pushes each save straight to `sites/<name>/`, which is what
`<name>.<BASE_DOMAIN>` serves. Nobody can see a change before it goes live,
nothing can be rolled back, and there is no record of what was live when.

## Goal

Each site gets one **preview slot**:

```
<name>.<BASE_DOMAIN>            ->  sites/<name>/            (live, unchanged)
preview--<name>.<BASE_DOMAIN>   ->  sites/<name>/preview/    (preview)
```

- `watch` deploys to preview by default. Live reload works there the same way.
- Previews are private: a visitor needs a cookie that a link minted by the CLI
  sets.
- `singlepage promote` copies preview to live in one step and records it as a
  numbered **release** (`v1`, `v2`, …).
- `singlepage releases` lists the history. `singlepage rollback` goes back to
  the previous release, and `singlepage rollback --to 7` goes to any retained
  one. `singlepage diff 6 7` shows which files changed between two releases.

Releases are versions of **code only**: `public/`, `server/`, `cron/` and
`singlepage.json`. KV data in `data/` and the site's `.env` are never
versioned or rolled back.

Out of scope: several named previews per site, per-branch previews.

## Decisions

| Question | Decision | Why |
| --- | --- | --- |
| Who can see a preview | **Only holders of a preview link.** `GET <preview>/?__preview=<token>` sets the HttpOnly cookie `sp_preview` and redirects to the same URL without the parameter; any other request without a valid cookie gets 401. | A preview is unfinished work, and its server functions run with the live `.env`. |
| Preview KV and logs | **Separate databases** at `sites/<name>/preview/data/` (falls out of `site_dir`). `preview reset --from-live` seeds them from a copy of live's KV. | A preview must never corrupt live data. |
| Promoting KV | **Never.** KV belongs to live and only moves forward. | — |
| `.env` | **One per site**, at `sites/<name>/.env`. The preview reads live's file; `ctx.env.SINGLEPAGE_PREVIEW` is `"1"` in a preview so code can pick test keys or skip side effects. Uploading `.env` with `slot=preview` is a 400. Releases don't include it. | A preview-only `.env` would be copied over live's on promote. Secrets change on their own schedule: rolling back code must not bring back a revoked key. |
| Preview cron | **Off.** Rescheduling skips preview keys. | Otherwise jobs run twice (duplicate emails and API calls). |
| Custom domains | Never served on a preview. Already true: the domain index is keyed by real site name. | — |
| TLS | Nothing to do: `is_known_host` → `site_exists("preview--x")` is true once the preview dir exists. | — |
| Indexing | `X-Robots-Tag: noindex` on every preview response. Previews aren't on the apex page. | — |
| Who can promote | **The deploy key**, the same key that can already write live. | Doesn't widen any permission. |
| What `watch` targets | **Preview by default**, `--live` for the old behaviour. | The point of the feature. A breaking change: the CLI and README say so. |
| Retention | **The 10 most recent releases**, fixed. Every promote, rollback and snapshot appends, so the current release is always among them. | — |
| KV snapshots per release | **No.** | Expensive and surprising. |
| Git metadata | The CLI sends `git: { commit, dirty }` with promote and release when it runs inside a work tree and `git` is installed; otherwise it sends nothing and the release has no `git` field. | Cheap, and makes `releases` far more useful. |
| Quotas | A preview gets its own KV quota (a site can use up to 2× storage). Releases count against a per-site release storage cap. | — |

## Site keys

Every subsystem keys its state on a site string and reaches the disk through
`sites::site_dir`: storage, `/__events` sockets, sandbox pools, cron, `.env`,
identity (HMAC input) and rate-limit buckets. The preview's key is its host
label, `preview--<name>`:

- **It can't collide with a real site.** `slugify` collapses runs of `-`, so no
  real site name contains `--`. `sites::is_site_name` (slug-shaped, no `--`)
  is what the management API accepts as a name.
- **`site_from_host` needs no change.** It already returns the single label.
- **`sites::site_dir` maps the key** to `sites/<name>/preview/`, so a preview
  gets its own sockets, pools, rate-limit buckets, `sp_uid` identities and
  databases without any new argument.
- **Name length.** A DNS label is at most 63 characters and `preview--` adds
  9, so `POST /api/sites` caps names at 54.

## Server changes

1. **`sites.rs`**: `PREVIEW_PREFIX`, `SiteKey::parse`, `preview_key`,
   `is_site_name`; `site_dir` maps preview keys. `list` returns real sites only.
2. **Sandbox confinement** (`crates/sandbox/src/paths.rs`): a script or import
   may not resolve into the root's `data/`, `preview/` or `.releases/`. In a
   preview root those don't exist (except `data/`), so the same rule works for
   both slots.
3. **`app.rs`**: the preview gate (token link → cookie → 401) and
   `X-Robots-Tag: noindex`, before identity and site routes.
4. **`env.rs`**: a preview key reads the parent's `.env` and gets
   `SINGLEPAGE_PREVIEW=1`.
5. **`state.rs`**: `hook_cron_reschedule` returns early for preview keys.
6. **API** (`api.rs`; all deploy key unless noted; key checks always run
   against the parent site, after checking it exists):

| Method & path | Purpose |
| --- | --- |
| `PUT/DELETE /api/sites/<name>/files?path=<rel>&slot=preview` | Same as today, under `sites/<name>/preview/`. Creates the preview on first write. `.env` is refused. |
| `POST /api/sites/<name>/preview/link` `{ rotate?: true }` | `{ url }`: the preview URL with its access token. `rotate` invalidates every earlier link and cookie. |
| `DELETE /api/sites/<name>/preview` | Wipe the preview (files, databases, sockets, pools). |
| `POST /api/sites/<name>/preview/reset` `{ fromLive?: true }` | Wipe the preview, then optionally copy live's code and KV into it. |
| `POST /api/sites/<name>/promote` `{ message?, git?, dryRun? }` | Preview → live as a new release. `dryRun` returns the file changes without doing anything. |
| `POST /api/sites/<name>/rollback` `{ to?, dryRun? }` | Restore a release (default: the newest one before current). |
| `GET /api/sites/<name>/releases` | `{ current, liveDirty, releases }`, newest first. |
| `GET /api/sites/<name>/releases/<id>` | One release's manifest. |
| `POST /api/sites/<name>/releases` `{ message?, git? }` | Snapshot current live as a release without changing it. |

   Preview uploads reload only preview tabs and invalidate only preview pools.
   `preview_deployed_at` goes on the parent's meta. Site deletion tears down
   the preview key's sockets, pools and databases before removing the
   directory, which already removes `preview/` and `.releases/`.

### Preview access tokens

The token is `base64url(HMAC-SHA256(auth_secret, "preview\0" + name + "\0" +
generation))`, where `generation` is a counter in the parent's meta
(`preview_generation`, default 0). Nothing secret is stored; `rotate` bumps the
counter. The cookie holds the token itself (host-only, `HttpOnly`,
`SameSite=Lax`, `Secure` on HTTPS, 30 days), so it's checked the same way.
WebSockets, `/__fn` and `/__kv` from the preview's own pages carry it.

### Releases

#### Layout

```
sites/<name>/
  public/ server/ cron/ singlepage.json     # live, unchanged
  .env                                      # site secrets, not versioned
  data/                                     # KV, not versioned
  preview/                                  # preview slot
  .releases/
    objects/ab/cdef…                        # content-addressed blobs (sha256), 0444
    manifests/1.json 2.json …               # one per release
```

Live stays a plain directory, so no resolver reads a pointer. A manifest is
small and immutable:

```json
{
  "id": 7,
  "createdAt": 1795000000000,
  "source": "promote",          // "baseline" | "promote" | "rollback" | "snapshot"
  "restoredFrom": null,         // set when source = "rollback"
  "message": "new pricing page",
  "git": { "commit": "334484d…", "dirty": false },
  "files": { "public/index.html": { "sha256": "ab…", "size": 5120 } }
}
```

- **Objects are deduplicated**: each file is stored once, named by its hash.
- **Materialising uses hard links** (copy if `link` fails), so promote and
  rollback cost a few syscalls per file. Everything is under `sites/<name>/`,
  so it's one filesystem.
- **History is append-only.** Rolling back to `v4` while on `v7` writes `v8`
  with `source: "rollback", restoredFrom: 4`. Rolling back again goes to `v7`.
- **IDs are per-site integers**, `max + 1`. Manifests are written to a temp
  file and renamed.
- **Baseline.** The first promote on a site with no releases first snapshots
  live as `v1` (`source: "baseline"`), so it can be rolled back too.
- **The current release is the newest one.** Promote, rollback and snapshot
  all append, so no pointer is stored.

#### Promote and rollback

1. Take the lifecycle lock exclusively (as site deletion does), so no upload
   changes a slot while it is hashed, linked or swapped. Uploads to every
   site wait for the length of a promote; on a host this size that is fine.
2. Baseline if needed, then snapshot the source (preview code for promote; an
   existing manifest for rollback) and write the next manifest.
3. Materialise the manifest into `sites/<name>/.next/`.
4. For each code entry, rename live → `.old/<entry>` and `.next/<entry>` →
   live, then remove `.old/` and `.next/`. The window where live is mixed is
   milliseconds.
5. Invalidate the site's sandbox pools, reschedule cron, broadcast a reload of
   `/`, and set `deployed_at`.
6. Prune to 10 manifests and sweep unreferenced objects.

#### Hard-link hazard

Once live files are hard links into `objects/`, writing one in place would
rewrite the blob under every release that shares it. Every write under a site
root already goes to a temp file and is renamed over the target
(`api::write_atomic`), which replaces the directory entry and leaves the blob
alone. Objects are also `0444` as a backstop. A test uploads to live after a
promote and checks the old release's object.

#### Live edits outside promote

`watch --live` still changes live without a release. `GET …/releases` reports
`liveDirty: true` when live's code no longer matches the current manifest
(a file still hard-linked to its object is unchanged; anything else is
hashed). The CLI warns before a rollback would discard such changes, and
`singlepage release -m "…"` snapshots live for people who stay on `--live`.

#### Storage cap

`.releases/objects/` counts against `SINGLEPAGE_RELEASE_STORAGE_BYTES` (default
200 MB). A promote or snapshot that would exceed it is a 507 before live is
touched.

## CLI changes

| Command | Behaviour |
| --- | --- |
| `singlepage watch` | Uploads to the preview and prints its link. `.env` goes to the site as before. `--live` gets the old behaviour. |
| `singlepage promote [-m <msg>] [-y]` | Shows the file changes (a dry run), asks, promotes, prints the release. |
| `singlepage rollback [--to <id>] [-y]` | Shows the target and its changes, warns about unreleased live changes, asks, rolls back. |
| `singlepage releases [show <id>]` | The history (id, age, source, message, commit, `*` on current), or one release's files. |
| `singlepage diff <a> [<b>]` | Added / removed / changed files between two releases, or a release and the current one. Computed from manifests. |
| `singlepage release -m <msg>` | Snapshot live as a release. |
| `singlepage preview url [--rotate]` | Prints the preview link. |
| `singlepage preview reset [--from-live]` / `preview delete` | Wipe the preview. |

The agent guide (`cli/singlepage` docs) and README describe the preview →
promote flow, so agents deploy to preview and ask before promoting.

## Rollout order

1. Site keys and `site_dir` mapping, name rules. No behaviour change.
2. Sandbox confinement, with a test.
3. Preview serving: uploads with `slot=preview`, the gate, noindex, cron skip,
   `.env` sharing, delete / reset teardown.
4. Release store: objects, manifests, baseline, retention, cap, listing.
5. Promote and rollback.
6. CLI.
7. Docs: README, agent guide.
