# Per-site storage

Each site keeps its databases in `sites/<site>/data/`, one SQLite file per
owner. The code is `crates/server/src/storage/` (`mod.rs` opens files,
`site_db.rs` and `kv_db.rs` own one file each).

| File | Tables | Owner | Reached by |
| --- | --- | --- | --- |
| `site.sqlite` | `meta` (deploy-key hash, custom domains, `deployed_at`), `logs` (last 1000 lines) | Platform | The management API, the domain index, the apex page, log appends |
| `kv.sqlite` | `kv` (key, value, class, `updated_at`), `usage` (quota counters, one row per pool) | Site, through the platform | `/__kv`, `/__me/kv`, `ctx.kv` |
| `app.sqlite` (not built yet) | Whatever the site creates | Site | `ctx.sql` |

`data/` is outside every upload path and is never served, so no client can
reach the files directly.

## Why split by owner

Site code must never reach platform state: writing `meta` could replace the
deploy-key hash or attach domains without the admin token, and raw writes to
`kv` would skip the quota, the 256 KB value cap, the visibility classes and
the change broadcast. One file per owner makes that a matter of which file a
connection opens. It also lets `kv.sqlite` be copied on its own (preview
slots' `reset --from-live`) without the deploy key or domains going with it,
and lets each file be synced according to its value.

## Opening a file

On first use the server opens both files for the site (creating `data/` but
never the site directory, so a request racing a deletion can't resurrect it)
and keeps one connection per file, each behind its own lock: a burst of log
lines never waits behind a KV write.

Every file is stamped with an `application_id` naming its role (`SPst` for
`site.sqlite`, `SPkv` for `kv.sqlite`) and a `user_version`. On open:

- an empty file (no stamp, no tables) gets the current schema, created and
  stamped in one transaction, so a crash leaves either an empty file or the
  whole schema;
- a file with the expected stamp and version is used;
- anything else (another file's role, a newer or older version, an unstamped
  database such as the old single-file `db.sqlite` copied into place) is
  refused with `StorageError::Schema` naming the path and the problem. The
  file is not modified. Requests that need it fail with 500 and the error is
  logged; other sites are unaffected.

There are no migrations yet. When a schema changes, the version goes up and
an upgrade step for the previous version is added to the open path.

Tables are `STRICT`, and `kv.class` has a `CHECK` constraint, so a value read
back always has the declared type.

## Pragmas

| Pragma | `site.sqlite` | `kv.sqlite` | Why |
| --- | --- | --- | --- |
| `journal_mode` | `WAL` | `WAL` | Readers (a backup, the operator's `sqlite3` shell) never block the server, and the server never blocks them. Persists in the file. |
| `synchronous` | `NORMAL`, `FULL` for meta writes | `FULL` | KV is the user's data: every commit is on disk before the write returns. Logs are frequent and expendable: in WAL mode `NORMAL` can lose the last commits on power loss but never corrupts the file. A meta write (rotated key, removed domain) switches the connection to `FULL` for its own commit, so it can't come back after a power loss. |
| `busy_timeout` | 5 s | 5 s | Another process holding a lock (a backup) delays a statement instead of failing it. |

## Transactions

No operation spans the two files. Every write is one statement or one
transaction inside a single file:

- **KV write.** One `IMMEDIATE` transaction in `kv.sqlite`: the per-user key
  check, the upsert, then reading back the key's `usage` pool (and, for a
  `user:<id>:` key, summing that user's rows) and rolling back if a cap is
  exceeded. Triggers on `kv` update `usage` in the same transaction, so the
  counters always equal the rows, whatever statement changed them.
- **KV delete.** One `DELETE ... RETURNING class` (its trigger adjusts
  `usage`).
- **Log append.** The insert and the trim to 1000 rows in one transaction.
- **Meta write.** One upsert.
- **Site creation.** Writes `public/index.html`, creates both files, then
  stores the deploy-key hash. A crash before the hash is stored leaves a site
  that accepts no deploy key until one is rotated in.
- **Site deletion.** Closes the connections, renames the whole site directory
  to `.deleting-<name>-...` (one atomic step), then removes it. A crash during
  the removal leaves a leftover that is not a site (site listings only see
  slug-shaped directories) instead of a site with one database gone; the next
  start removes it.

## Quotas and disk use

The KV quota counts logical data: UTF-8 bytes of keys plus values, and
keys. It has two pools, each with a byte and a key cap: the site's own keys
(`SINGLEPAGE_MAX_SITE_KV_BYTES`, `..._ROWS`) and all visitors' `user:*` keys
together (`SINGLEPAGE_MAX_USER_POOL_KV_BYTES`, `..._ROWS`). `usage` has a row
for each (`site`, `user`), so visitors' saved data can't crowd out the site's
shared data. (Browsers can still create shared keys through `/__kv`, so the
split doesn't stop someone filling the site pool.) Each visitor is also capped on its own
(`SINGLEPAGE_MAX_USER_KV_KEYS`, `SINGLEPAGE_MAX_USER_KV_BYTES`), counted
from that user's rows at write time. Identities are free to mint, so these
caps bound how much one id can hold, not how much one person can. It does not count file size, which also includes indexes, free pages
and the WAL. `logs` is bounded by row count (1000), not bytes. Neither file
has a hard size cap; `app.sqlite` will (below).

## Backups

Copy a running server's databases with SQLite, not `cp` (a plain copy of a
WAL database can miss recent commits or be torn):

```bash
sqlite3 sites/<site>/data/kv.sqlite ".backup /backup/<site>-kv.sqlite"
sqlite3 sites/<site>/data/site.sqlite ".backup /backup/<site>-site.sqlite"
```

or `VACUUM INTO '<path>'`. A copy of the whole `sites/` volume taken while the
server is stopped is also consistent.

## Adding `app.sqlite` (`ctx.sql`)

The layout already has its place: `data/app.sqlite`, a third connection in
the site's entry, opened by the same code. What differs:

- The site owns the schema, so the file gets no DDL; it is stamped with its
  own `application_id` (for example `SPap`) and refused without it, so a
  misplaced platform file is never handed to site code. `user_version` is
  left to the site for its own migrations.
- `synchronous = FULL` (user data), `max_page_count` as the size cap, and a
  per-query time limit tied to the call deadline.
- Site SQL runs behind an authorizer that blocks `ATTACH`, extension
  loading and `PRAGMA` writes (including `application_id`), so it can't open
  the other two files or restamp its own.
- Site deletion already removes it with the directory; `close_site` closes
  it with the others.
