# Plan: per-site analytics (page loads and function calls)

Status: built (server and CLI: rollout steps 1 and 3–7), not yet deployed.
Neither deploy below has happened: deploy 1 (a server that accepts versions 1
and 2) must ship first. Scope is the server (`crates/server`) and the
`singlepage` CLI (`cli/singlepage`).

## Problem

A site owner can't tell whether anyone visits their site, which pages are
read, which server functions are called, or whether those functions are
failing or slow. The only signal today is the last 1000 log lines.

## Goal

The server keeps hourly counters per site:

- for every HTML page: how many times it was loaded;
- for every server function: how many times it was called, how many of those
  calls failed, and the total time they took.

`singlepage stats` shows them. There is no event log, no per-visitor data and
no cookie involved: a row says "`index.html` was loaded 41 times between
14:00 and 15:00 UTC on 2026-11-26" and nothing more.

Out of scope: unique visitors, referrers, user agents, bot filtering, cron job
counts, an operator view across all sites, charts on the
apex page.

## Decisions

| Question | Decision | Why |
| --- | --- | --- |
| Where the counters live | **`site.sqlite`**, a new `stats` table. | Platform-owned data that site code must never reach, next to `logs`, which is the same kind of frequent, expendable write. No new file per site. |
| Bucket size | **One hour.** | Shows the shape of a day and what happened in the last few hours (a launch, a function that started failing at 14:00). Rows exist only for hours with traffic, so a quiet site stays small. Daily totals are a `SUM` away. |
| What a page load is | A `GET` answered **200 or 304** by the HTML branch of `serve_static`, named by the resolved file under `public/` (`index.html`, `about/index.html`). | A revalidated page was still viewed. `HEAD`, redirects, 404s and non-HTML assets are not page loads. |
| What a function call is | A `/__fn` request whose module **exists**, named by the `relpath` from `fn_relpath` (the string logs already use as `source`). | A 404 for a missing module ran nothing. |
| What an error is | The function call's response status is **5xx**: a throw, a timeout (504), an invalid response descriptor, or a handler that returned 5xx itself. | One rule, read off the response. A handler returning 4xx is doing its job. |
| What `total_ms` measures | Wall time around `run_module`: the wait for a sandbox, the run, and its outbound fetches. Body reading is excluded. | It is what the caller waited for the function. Average is `total_ms / calls`. |
| Rate-limited requests | **Not counted.** | The 429 is answered before the handler runs. |
| Names that don't exist | **Never create a row.** Only resolved files and existing modules are counted. | A scanner requesting random paths must not be able to grow the table. |
| Many names | At most **500 names per kind per hour**; calls to further names are added to the row `(other)`. | Bounds the table for a site with thousands of pages. The worst case (500 pages and 500 functions all hit every hour for 90 days) is about 2.2 M rows, roughly 100 MB; a ten-page site with steady traffic is about 20,000 rows, around 1 MB. |
| Previews | **Not counted.** | Preview traffic is the owner testing; it would only add a second set of numbers to explain. |
| Writing | Counted **in memory**, flushed every **10 s** and on shutdown, one transaction per site. | No database write on the request path, on a one-core droplet. A crash loses at most the last 10 s of counts. |
| Retention | **90 days** of hourly rows, pruned in the flush transaction. No roll-up into daily rows. | One table and one rule. If the worst case above ever shows up on the volume, shorten the hourly window and add a roll-up then. |
| Who can read | **The deploy key**, through the management API. | Same audience as logs and releases. |
| Bots | **Counted.** | Server-side counting can't tell them apart without user-agent heuristics. Page counts mean "pages served", and the README says so. A browser beacon from `inject.js` is the later fix if it matters. |

## Schema

`site.sqlite` goes from version 1 to version 2:

```sql
CREATE TABLE stats (
    hour     INTEGER NOT NULL,   -- hours since 1970-01-01T00:00Z
    kind     TEXT NOT NULL CHECK (kind IN ('page', 'fn', 'cron')),
    name     TEXT NOT NULL,
    calls    INTEGER NOT NULL,
    errors   INTEGER NOT NULL,
    total_ms INTEGER NOT NULL,
    PRIMARY KEY (hour, kind, name)
) STRICT, WITHOUT ROWID;
```

- `hour` is an integer so the server needs no calendar arithmetic
  (`now_ms() / 3_600_000`); SQLite formats it on the way out with
  `strftime('%Y-%m-%dT%H:00Z', hour * 3600, 'unixepoch')`, which also works in
  the operator's shell. A day is `hour / 24`.
- Hours are absolute, not tied to a time zone, so a client can group them
  into days in whatever zone it likes (exact for whole-hour offsets).
- Page rows carry `errors = 0` and `total_ms = 0`.
- `'cron'` is accepted by the `CHECK` but nothing writes it yet, so counting
  cron runs later needs no table rebuild.

## The first migration

`open_file` (`storage/mod.rs`) refuses any file whose `user_version` is not
the current one. `docs/storage.md` already says what comes next: "the version
goes up and an upgrade step for the previous version is added to the open
path". This is that step, and the first one.

- `Schema` gains a list of upgrade steps, one per earlier version (`from`,
  DDL). `ddl` stays the full current schema for fresh files.
- On open, a file with the right `application_id` and an older version runs
  each step it is missing, in order, **each in one transaction together with
  its `user_version` bump**. A crash leaves the file at a whole version.
- A file with a *newer* version, or an older one with no step, is still
  refused untouched.
- Upgrading is lazy, like opening: each site (and each preview, which has its
  own `site.sqlite`) is upgraded on its first request after the deploy.

### Rollback hazard

Once a site's file is at version 2, the previous server image refuses it, and
every request that needs `site.sqlite` fails with 500. `kamal rollback` after
this change would take down every site that had been visited in between.

So the change ships as **two deploys**:

1. A server that **accepts versions 1 and 2** of `site.sqlite`, upgrades
   nothing and records nothing.
2. A server that upgrades to version 2 and records stats.

Rolling back from 2 to 1 is then safe. No backup is taken before deploy 2:
the step only adds a table, in one transaction, and what `site.sqlite` holds
(deploy-key hash, domains, logs) can be set again.

## Server changes

### `stats.rs` (new): the in-memory counters

```rust
pub enum Kind { Page, Fn }

impl Stats {
    /// Count one page load or function call. No I/O: one lock, one map entry.
    pub fn record(&self, site: &str, kind: Kind, name: &str, elapsed: Duration, error: bool);
    /// Write everything recorded so far and empty the map.
    pub fn flush(&self, storage: &Storage);
}
```

- State is a `Mutex<HashMap<(site, hour, kind, name), Counts>>` held by
  `AppState`. The hour is taken when the request is recorded, so a flush that
  runs just after the hour still credits the right one.
- `flush` swaps the map for an empty one under the lock, then writes outside
  it, grouped by site.
- A task started with the server calls `flush` every 10 s through
  `spawn_blocking` (as the cron runner does). `serve` (`lib.rs`) calls it once
  more after requests have drained.
- A site whose database can't be opened (deleted meanwhile, schema refused)
  has its pending counts dropped and the error printed once per flush.
  Flushing never creates a site directory; `Storage` already guarantees that.

### `storage/site_db.rs`

- `Storage::add_stats(site, rows)`: one transaction that
  - upserts each row with
    `ON CONFLICT DO UPDATE SET calls = calls + excluded.calls, …`;
  - for a name with no row in that hour, checks the hour's row count for that
    kind first and writes to `(other)` when it has reached 500;
  - deletes rows with `hour < now - 90 * 24`.
- `Storage::stats(site, from_hour, by)`: the rows since an hour, either as
  stored (`hour` formatted as `YYYY-MM-DDTHH:00Z`) or summed per UTC day in
  SQL (`GROUP BY hour / 24, kind, name`, `day` formatted as `YYYY-MM-DD`).
- The connection stays at `synchronous = NORMAL`, like log appends.

### Recording

- **Pages**: in `serve_static` (`static_files.rs`), in the `mime::is_html`
  branch, when the method is `GET` and the response is 200 or 304. The name is
  `rel`, the path already resolved under `public/`.
- **Functions**: in `handle_fn` (`functions.rs`), around `run_module`. Skip
  `RunResult::NotFound`; otherwise record the elapsed time and
  `res.status().is_server_error()` from the response `response_for` built.
- Both skip preview site keys (`SiteKey::parse(site).preview`).

### API

`GET /api/sites/<name>/stats?days=30&by=day`, authorised with the deploy key
(`deploy_auth`). `days` is 1–90, default 30. `by` is `day` (default: rows
summed per UTC day) or `hour` (rows as stored, with `"hour":
"2026-11-26T14:00Z"` in place of `"day"`). The handler flushes pending counts
first, so the answer is current.

```json
{
  "from": "2026-10-28",
  "to": "2026-11-26",
  "rows": [
    { "day": "2026-11-26", "kind": "page", "name": "index.html", "calls": 412, "errors": 0, "total_ms": 0 },
    { "day": "2026-11-26", "kind": "fn", "name": "api/checkout.js", "calls": 37, "errors": 2, "total_ms": 5180 }
  ]
}
```

Rows are flat; the client sums them however it wants to show them. Summing
per day on the server keeps the default response small: 90 days by hour is 24
times the rows.

## CLI changes

`singlepage stats [--days N] [--hourly] [--json]`
(`cli/singlepage/src/commands.rs`):

```
Last 30 days (UTC)

Pages                     loads
  index.html              8,412
  about/index.html          960

Functions                 calls   errors   avg
  api/checkout.js         1,102   14 (1.3%)   140 ms
  api/search.js             655    0          22 ms
```

`--hourly` asks for `by=hour` and prints one line per hour, in the local time
zone, for the window (default the last 24 hours when `--days` isn't given):

```
Last 24 hours (Europe/London)

              loads   calls   errors
Thu 14:00       212      41        0
Thu 15:00       388      97        6
```

`--json` prints the API response unchanged.

## Tests

- **Migration** (`crates/server/tests/storage.rs`): a version-1 `site.sqlite`
  built from the version-1 DDL frozen in the test, holding meta and log rows.
  After opening: version 2, the rows intact, `stats` present. A newer version
  and a foreign `application_id` are still refused untouched.
- **Counting** (unit): pages count on 200 and 304 and not on `HEAD`, 404 or
  assets; functions count calls, 5xx as errors, and nothing for a missing
  module or a 429; previews count nothing; the 500-name cap spills into
  `(other)`; rows older than 90 days go on the next flush; a record made
  just before the hour and flushed after it lands on the earlier hour; `by=day`
  sums equal the hourly rows.
- **Conformance** (`bun run test:conformance`): load a page and call a
  function, then read `/api/sites/<name>/stats` and see both; the endpoint
  refuses a wrong deploy key.
- **CLI** (`bun run test:cli`): `stats` output and `--json`.

## Rollout order

1. Upgrade steps in `Schema` and `open_file`, with the migration test. No
   schema change yet.
2. `site.sqlite` accepts versions 1 and 2 without upgrading. **Deploy.**
3. Version 2 with the `stats` table, `add_stats` and `stats`.
4. `stats.rs`, the flush task and the shutdown flush.
5. Recording in `serve_static` and `handle_fn`.
6. The API route and conformance tests.
7. `singlepage stats`, README and `docs/storage.md` (the `stats` table, the
   first upgrade step).
8. **Deploy.**
