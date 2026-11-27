# `ctx.sql`: each site's own SQLite database

Status: built, not yet deployed. Scope is the sandbox (`crates/sandbox`), the
server (`crates/server/src/storage/app_db.rs`, `storage/migrations.rs`, the
`migrations` route and promote in `api.rs`) and the CLI (`watch`, `promote`,
`migrations`, `migrate`).

## Problem

Site code had only KV: JSON values under string keys, at most 256 KB each,
read one key at a time. Anything relational (rows to filter, sort, join or
count) had to be loaded whole and worked through in JavaScript, or kept
somewhere else through `ctx.fetch`.

## What shipped

Server and cron code get `ctx.sql`, a SQLite database that belongs to the
site: `sites/<site>/data/app.sqlite`, the third file of the split by owner
(`docs/storage.md`). Browsers have no route to it. KV stays the realtime
store: SQL writes are not broadcast on `/__events`.

```sql
-- migrations/0001_create_notes.sql
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, at INTEGER NOT NULL);
```

```js
export default (req, ctx) => {
  const { lastInsertRowid } = ctx.sql.run(
    "INSERT INTO notes (body, at) VALUES (?, ?)", req.body, Date.now());
  return ctx.sql.all("SELECT * FROM notes ORDER BY at DESC LIMIT ?", 20);
};
```

| Call | Returns |
| --- | --- |
| `ctx.sql.all(sql, ...params)` | Every row, as objects keyed by column name. |
| `ctx.sql.get(sql, ...params)` | The first row, or `null`. Stops reading after it. |
| `ctx.sql.run(sql, ...params)` | `{ changes, lastInsertRowid }`. |
| `ctx.sql.exec(script)` | Nothing. Runs several statements, without parameters, in one transaction. |
| `ctx.sql.batch([[sql, ...params], ...])` | One `{ rows, changes, lastInsertRowid }` per statement. Runs them in one transaction; a plain string is a statement without parameters. |

Parameters can be given three ways: as values after the SQL (`?`), as one
array of values, or as one plain object for `:name`, `@name` or `$name`
(the object's keys can leave out the prefix). The statement's parameters
and the values given must match exactly: a missing or extra value is an
error, never a silent `NULL`.

## Decisions

| Question | Decision | Why |
| --- | --- | --- |
| Sync or async | **Synchronous**, like `ctx.kv`. | The worker thread owns the context, and a statement is a local file read. A promise would add nothing but `await`s. |
| API shape | **`all` / `get` / `run` / `exec` / `batch`**, close to better-sqlite3 and `bun:sqlite`. | These are the names agents and people already know. A prepared-statement object would be a handle that crosses the host boundary, which every other call avoids. |
| Values in | `null`/`undefined` → NULL, booleans → 0/1, safe integers → INTEGER, other numbers → REAL, BigInt → INTEGER (64-bit or a `RangeError`), strings → TEXT, `Uint8Array` → BLOB. Anything else is a `TypeError`. | Objects, Dates and arrays are not coerced: `JSON.stringify` or `getTime()` is one call away, and silent coercion is how the wrong thing gets stored. |
| Values out | INTEGER → a number when it is a safe integer, else a **BigInt**; REAL → number; TEXT → string; BLOB → `Uint8Array`. | Never rounded. node:sqlite throws on a large integer instead, but that would throw after a write had already happened (`RETURNING`). A BigInt breaks `JSON.stringify` loudly, which is the right place to notice. |
| Transactions | **`batch` and `exec` each run in one transaction.** `BEGIN`, `COMMIT`, `SAVEPOINT` and `ROLLBACK` from site SQL are refused. | All calls of a site share one connection. A `BEGIN` left open by a call that threw would carry its writes into other calls. The common read-then-write cases fit one statement (`UPDATE ... RETURNING`, `INSERT ... ON CONFLICT`), and the rest fit a batch. An interactive transaction (a callback) is possible later; see "Later". |
| One statement per call | `all`, `get`, `run` and each batch entry take **exactly one** statement; more is an error that points to `exec` and `batch`. | Otherwise a second statement would run without its rows being seen. |
| Schema | **The site's own**, set up by migrations (below). `PRAGMA user_version` (read and write) stays the site's. | The file has no platform DDL. The role stamp is `application_id` (`SPap`), which site SQL can't change. |
| Who opens the file | **The first `ctx.sql` call.** | Sites that never use SQL have no file. `close_site` closes it with the others. |
| `lastInsertRowid` | **The connection's**, as SQLite reports it (also after a statement that inserted nothing). | Same as better-sqlite3 and D1. Read it right after the insert. |
| Previews | The preview has its own `app.sqlite` (its own `data/`). `preview reset --from-live` copies live's with `VACUUM INTO`. | The same rule as KV: a preview must never touch live data. |

## Migrations

Without them every handler would have to `CREATE TABLE IF NOT EXISTS` and
check `user_version` itself, the first visitor after a deploy would be the
one to hit a broken migration, and promote couldn't tell whether live's
schema was ready for the code. So schema changes are code: SQL files in
`migrations/<number>_<name>.sql`, synced, released and promoted like
`server/`, and run by the platform when they are deployed.

| Question | Decision | Why |
| --- | --- | --- |
| Format | **SQL files only**, `<digits>[_-<name>].sql`, one level under `migrations/`. Ordered by number (as a number), then name; two files with one number are refused. | A SQL file says exactly what changes. A data backfill is an `UPDATE`; anything needing JS can be a one-off handler. |
| When they run | **When deployed, not on first use.** `POST …/migrations?slot=` runs a slot's pending files; `watch` calls it once the migration uploads of a burst are done (its uploads run 8 at a time in any order, so uploading can't mean running). `promote` runs the preview's files on live before swapping the code in. | A failing migration is reported to the developer by `watch` or `promote`, never to a visitor. Running before the code swap means new code never meets the old schema. |
| Promote rules | Refused (409) while any of the preview's migrations is pending or changed there. A failure on live aborts the promote (400, `live: migrations/… failed: …`) and live's code stays as it was. A dry run lists what would run. | Only migrations that worked on the preview go live. |
| The record | **`_singlepage_migrations (name, sha256, applied_at)` in `app.sqlite`**, written in the same transaction as each migration. Site SQL may read it; the authorizer refuses writes, DDL and triggers on it. | In the same file, the record can't disagree with the schema, and `preview reset --from-live` copies it with the data. |
| Changing a migration | **Refused once it has run**: the upload is a 409, and a changed file blocks the run. A new file must be numbered after every file that has run. A pending file, one that failed included, can still change. | Two slots that ran the same files then have the same schema. In the preview, `preview reset --from-live` starts again from live's database. |
| Deleting one | Allowed; the record keeps it (`missing` in the status). | Code can drop old migrations once every slot has run them. |
| Rollback | **Code only.** The schema stays, like KV data. | Down migrations would have to be written and trusted for every change. Instead each migration must keep the previous release working: add first, remove in a later release. |
| Each file | One transaction, run under the `ctx.sql` authorizer and limits (no `BEGIN`, `ATTACH`, ...), no parameters, at most 30 s per request. | The same guards as site SQL. 30 s because migrations run under the lifecycle lock, which uploads also take. |

Run state per slot: `GET …/migrations?slot=` lists every file and recorded
name as `applied`, `pending`, `changed` or `missing`. `singlepage
migrations` prints it, `singlepage migrate` runs the pending ones by hand.

## Guards

Site code is semi-trusted (site creation needs the admin token), but its SQL
must not reach platform state or escape its limits.

- **Authorizer** (`authorize` in `app_db.rs`), checked as each statement is
  prepared:
  - refused: `ATTACH`, `DETACH` and `VACUUM` (which attaches a database of
    its own; free pages are reused, so the file never needs one to stay in
    its cap);
  - refused: transaction statements (above);
  - refused: temporary tables, views, triggers and indexes, which live
    outside the size cap;
  - refused: `load_extension`;
  - refused: virtual tables other than FTS3/4/5 and R*Tree;
  - pragmas: a short read-only list (`table_info`, `index_list`,
    `foreign_key_list`, `integrity_check`, `page_count`, ...) plus
    `user_version`. Everything else is refused, including through
    `pragma_*` table functions.

  SQLite's own refusal only says "not authorized", so the authorizer keeps
  its reason and the error carries that.
- **Connection settings:**
  - `SQLITE_DBCONFIG_DEFENSIVE` (no `writable_schema`, no shadow-table
    writes), untrusted schema, and double-quoted strings off;
  - attach can't create or write files, and `SQLITE_LIMIT_ATTACHED` is 0;
  - `foreign_keys` is on, and site SQL can't turn it off;
  - a statement is at most 1 MiB of SQL, and a value at most 16 MiB.
- **Size cap:** `max_page_count`, from `SINGLEPAGE_MAX_SITE_SQL_BYTES`
  (default 100 MiB). Going over is SQLite's `SQLITE_FULL`, reported as
  `site sql storage limit exceeded (<n> bytes)`, which is a 500 with that
  message from a server function, like a KV quota error. The cap counts the
  file's pages, indexes and free pages included.
- **Time:** a progress handler stops the statement at the call's deadline
  (60 s for a request, 30 s for cron; detached work after the reply stops at
  the late-job limit). The error is `sql statement stopped at the call's
  deadline`. A statement holds the site's connection while it runs, so a
  slow query delays the site's other SQL calls, never another site's.
- **Result size:** at most 8 MiB per call (8 bytes per number or NULL, the
  length of each text or blob, and 16 bytes per row). Rows become JS values
  on the context's 64 MB heap, so a larger result would only fail there.
  `get` stops at the first row, so it is never limited by the rows after it.
- After every call the connection is outside any transaction (a failed
  batch is rolled back) and the progress handler is removed.

The authorizer lets the platform's own `BEGIN IMMEDIATE`, `COMMIT` and
`ROLLBACK` through by a flag set only around them.

## Host calls

`__host_sql(statements)` takes `[{ sql, params, first }]`, where `params` is
an array, a plain object or `null`, and `first` asks for the first row only.
It returns `[{ columns, rows, changes, lastInsertRowid }]`, where each row is
an array of values in column order. `__host_sql_exec(script)` returns
nothing. The prelude (`crates/sandbox/src/js.rs`) builds row objects (with
`defineProperty`, so a column named `__proto__` is just a key) and the
`ctx.sql` methods on top of these. See `docs/host-calls.md`.

## Known limits

- Sorting or grouping a large result can use temporary files outside the size
  cap while it runs; the deadline bounds how long.
- SQLite's heap is not capped per site. The statement length, value length,
  result cap and deadline bound what one call can allocate.
- No browser access, no change events, no `singlepage sql` command yet:
  operators can open the file with `sqlite3` (back it up with `.backup`, see
  `docs/storage.md`).

## Later

- Running migrations on a large live table can take longer than 30 s;
  a background migration with progress would be the answer if that happens.
- `ctx.sql.transaction(fn)`, a synchronous callback run inside `BEGIN` /
  `COMMIT` and rolled back if it throws or returns a promise.
- A `singlepage sql "<query>"` command for owners (read-only against live,
  read-write against the preview).
- Error codes (`e.code === "SQLITE_CONSTRAINT_UNIQUE"`) next to the message.
