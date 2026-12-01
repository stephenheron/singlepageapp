# Per-site storage

Each site keeps its databases in `sites/<site>/data/`, one SQLite file per
owner. The code is `crates/server/src/storage/` (`mod.rs` opens files,
`site_db.rs`, `kv_db.rs`, `app_db.rs` and `files_db.rs` own one file each).

| File | Tables | Owner | Reached by |
| --- | --- | --- | --- |
| `site.sqlite` | `meta` (deploy-key hash, custom domains, `deployed_at`), `logs` (last 1000 lines), `stats` (hourly page-load and function-call counters, 90 days) | Platform | The management API (including `GET …/logs`), the domain index, the apex page, log appends, the stats flush |
| `kv.sqlite` | `kv` (key, value, class, `updated_at`), `usage` (quota counters, one row per pool) | Site, through the platform | `/__kv`, `/__me/kv`, `ctx.kv` |
| `app.sqlite` | Whatever the site's migrations and `ctx.sql` create, plus `_singlepage_migrations` (what has run; site SQL can only read it); created on first use | Site | `ctx.sql`, migrations (`docs/sql.md`) |
| `files.sqlite` | `objects` (key, blob name, size, SHA-256, type, public flag, times), `garbage` (blobs no row names any more, with their size and when), `usage` (one row: bytes, objects and garbage bytes); created on the first write | Site, through the platform | `ctx.files`, `/__files`, the objects API (`docs/file-storage.md`) |

Stored files' bytes are not in SQLite: each object is an immutable blob
under `data/objects/<2 hex>/<32 hex>-<label>` that `files.sqlite` names.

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

On first use the server opens `site.sqlite` and `kv.sqlite` for the site (creating `data/` but
never the site directory, so a request racing a deletion can't resurrect it)
and keeps one connection per file, each behind its own lock: a burst of log
lines never waits behind a KV write.

Every file is stamped with an `application_id` naming its role (`SPst` for
`site.sqlite`, `SPkv` for `kv.sqlite`, `SPap` for `app.sqlite`) and a
`user_version`. In `app.sqlite` the `user_version` and the schema are the
site's own: a new file is only stamped, and an existing one is checked only
for its stamp. On open:

- an empty file (no stamp, no tables) gets the current schema, created and
  stamped in one transaction, so a crash leaves either an empty file or the
  whole schema;
- a file with the expected stamp and version is used;
- a file with the expected stamp and an earlier version is upgraded: each
  missing step runs, in order, in one transaction together with its
  `user_version` bump, so a crash leaves the file at a whole version and the
  next open carries on;
- a file at a later version the schema lists in `also_reads` is used as it
  is (see below);
- anything else (another file's role, a newer version, an older one with no
  upgrade step, an unstamped database such as the old single-file
  `db.sqlite` copied into place) is refused with `StorageError::Schema`
  naming the path and the problem. The file is not modified. Requests that
  need it fail with 500 and the error is logged; other sites are unaffected.

Upgrading is lazy, like opening: each site (and each preview, which has its
own `site.sqlite`) is upgraded on its first use after a deploy.

| File | Version | Step from the previous version |
| --- | --- | --- |
| `site.sqlite` | 2 | 1 → 2 adds `stats` |
| `kv.sqlite` | 2 | none (a version-1 file is refused) |
| `app.sqlite` | the site's | none: the site migrates its own tables |

### Changing a schema

`Schema` (`storage/mod.rs`) holds the whole current `ddl` for new files and
one `Upgrade { from, ddl }` per earlier version. A schema change bumps
`version`, adds the new table or column to `ddl`, and adds the step; the
storage tests check that an upgraded file ends up with the same schema as a
new one.

An image from before the change refuses upgraded files, so rolling back over
it would break every site visited in between. A change therefore ships in two
deploys: first a server that lists the new version in `also_reads` (it uses
such files without upgrading or touching what's new), then the server that
upgrades. Rolling back from the second to the first is safe. This only works
for additive changes (a new table, a new nullable column) that the older
server can ignore. Back up the files before the second deploy (below).

### `stats`

```sql
CREATE TABLE stats (
    hour     INTEGER NOT NULL,   -- hours since 1970-01-01T00:00Z
    kind     TEXT NOT NULL CHECK (kind IN ('page', 'fn', 'cron')),
    name     TEXT NOT NULL,      -- index.html, server/api/x.js
    calls    INTEGER NOT NULL,
    errors   INTEGER NOT NULL,   -- function calls answered 5xx
    total_ms INTEGER NOT NULL,   -- function wall time
    PRIMARY KEY (hour, kind, name)
) STRICT, WITHOUT ROWID;
```

Rows exist only for hours with traffic. `strftime('%Y-%m-%dT%H:00Z', hour *
3600, 'unixepoch')` formats an hour, and works in the operator's shell. Each
kind has at most 500 names per hour; further names add to the row `(other)`.
`'cron'` is allowed but not written yet. What is counted, and why, is in
`docs/analytics.md`.

Tables are `STRICT`, and `kv.class` has a `CHECK` constraint, so a value read
back always has the declared type.

## Pragmas

| Pragma | `site.sqlite` | `kv.sqlite` | `app.sqlite` | Why |
| --- | --- | --- | --- | --- |
| `journal_mode` | `WAL` | `WAL` | `WAL` | Readers (a backup, the operator's `sqlite3` shell) never block the server, and the server never blocks them. Persists in the file. |
| `synchronous` | `NORMAL`, `FULL` for meta writes | `FULL` | `FULL` | KV and SQL are the user's data: every commit is on disk before the write returns. Logs and stats are frequent and expendable: in WAL mode `NORMAL` can lose the last commits on power loss but never corrupts the file. A meta write (rotated key, removed domain) switches the connection to `FULL` for its own commit, so it can't come back after a power loss. |
| `busy_timeout` | 5 s | 5 s | 5 s | Another process holding a lock (a backup) delays a statement instead of failing it. |
| `foreign_keys` | | | `ON` | Site tables' `REFERENCES` are enforced. |
| `max_page_count` | | | `SINGLEPAGE_MAX_SITE_SQL_BYTES` / page size | The size cap; see `docs/sql.md` for the rest of `app.sqlite`'s guards. |

`files.sqlite` is opened as `kv.sqlite` is: `WAL`, `synchronous = FULL`
(a stored file is the user's data), 5 s `busy_timeout`.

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
- **SQL.** A single `ctx.sql` statement is its own transaction; `batch` and
  `exec` wrap theirs in one `IMMEDIATE` transaction. Site SQL can't open or
  end transactions itself, and a failed call is rolled back before the
  connection is used again (`docs/sql.md`).
- **Log append.** The insert and the trim to 1000 rows in one transaction.
- **Stats flush.** Every 10 s (and on shutdown, and before the stats API
  reads), one transaction per site with pending counts: an upsert per
  (hour, kind, name), the 500-name check, and the delete of rows older than
  90 days. Requests only touch an in-memory map, so a crash loses at most the
  last 10 s of counts. A site whose file can't be opened loses its pending
  counts, with a line in the server log.
- **Schema upgrade.** One transaction per step, with its version bump.
- **Meta write.** One upsert.
- **Site creation.** Writes `public/index.html`, creates `site.sqlite` and
  `kv.sqlite`, then stores the deploy-key hash. A crash before the hash is
  stored leaves a site that accepts no deploy key until one is rotated in.
- **Site deletion.** Closes the connections, renames the whole site directory
  to `.deleting-<name>-...` (one atomic step), then removes it. A crash during
  the removal leaves a leftover that is not a site (site listings only see
  slug-shaped directories) instead of a site with one database gone; the next
  start removes it.
- **Stored file write.** The bytes are streamed to `data/objects/tmp/`,
  fsynced and renamed to their blob name first; then one `IMMEDIATE`
  transaction in `files.sqlite` checks the preconditions, upserts the row
  and re-checks the quota (triggers keep `usage` equal to the rows and put
  the replaced blob in `garbage`). A rolled-back write puts its own new blob
  in `garbage`. The commit holds the lifecycle lock shared and re-checks
  that the slot still exists. A sweep every minute unlinks `garbage`
  blobs once they are 15 minutes old; an hourly one (and one at startup)
  also removes temp files and blobs no row names after an hour.
- **Preview reset from live.** Under the lifecycle lock (exclusive), the
  old preview is renamed aside and `VACUUM INTO` copies live's `kv.sqlite`
  and, if the site has them, `app.sqlite` and `files.sqlite` (without its
  `garbage`) into a staging directory. Without the lock, live's blobs are
  hard-linked into the staging `data/objects/` (each shard directory
  fsynced once), and a row whose blob turns out to be missing is dropped
  from the copy. Under the lock again, the staging directory is renamed
  into place. The old preview's tree is removed outside the lock. A
  failure part-way leaves no preview, never one whose rows name missing
  blobs.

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
and the WAL. `logs` is bounded by row count (1000), not bytes; `stats` by
names, hours and retention (at most about 2.2 M rows, ~100 MB, for a site
with 500 pages and 500 functions all hit every hour; around 1 MB for a
ten-page site). Neither file
has a hard size cap. `app.sqlite` has one, counting real file pages
(`SINGLEPAGE_MAX_SITE_SQL_BYTES`, default 100 MiB, enforced with
`max_page_count`).

Stored files count real bytes: per slot `SINGLEPAGE_MAX_SITE_FILES_BYTES`
(1 GiB) and `SINGLEPAGE_MAX_SITE_FILES_OBJECTS` (100 000), per object
`SINGLEPAGE_MAX_FILE_OBJECT_BYTES` (256 MiB). An upload reserves its
`Content-Length` in memory before its body is read, so concurrent uploads
can't each pass the check. A copy is a hard link, costing no disk, but it
counts against the quota like any object. Writes are also refused while the
sites volume would have less than `SINGLEPAGE_MIN_FREE_DISK_BYTES` (2 GiB)
free. Replaced and deleted blobs waiting for the sweep (`garbage`) are on
disk but not in the quota; `usage.garbage_bytes` counts them, and a write
that would take them past the slot's byte quota (the garbage allowance) is
refused after the slot's expired garbage is swept, so overwriting in a loop
can't fill the disk. A slot's disk use is thus at most about three times
its quota: the objects, the allowance, and what deletes (never refused)
add on top.

## Backups

Copy a running server's databases with SQLite, not `cp` (a plain copy of a
WAL database can miss recent commits or be torn):

```bash
sqlite3 sites/<site>/data/kv.sqlite ".backup /backup/<site>-kv.sqlite"
sqlite3 sites/<site>/data/site.sqlite ".backup /backup/<site>-site.sqlite"
sqlite3 sites/<site>/data/app.sqlite ".backup /backup/<site>-app.sqlite"   # if the site uses ctx.sql
sqlite3 sites/<site>/data/files.sqlite ".backup /backup/<site>-files.sqlite" # if the site stores files
rsync -a sites/<site>/data/objects/ /backup/<site>-objects/                 # within 15 min of the .backup
```

Blobs are immutable and are unlinked only 15 minutes after no row names
them, so every blob the backed-up `files.sqlite` names still exists while
an `rsync` that starts right after the `.backup` runs. Anything newer is an
unreferenced extra that the sweep removes after a restore.

or `VACUUM INTO '<path>'`. A copy of the whole `sites/` volume taken while the
server is stopped is also consistent.
