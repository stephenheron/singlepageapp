# Plan: per-site file storage (`ctx.files` and `singlepage files`)

Status: built, not yet deployed (rollout steps 1 to 6). Not built: step 7,
the proxy tuning, which waits for the deploy; and the 200 MiB `files put`
against production in "Tests". Scope is the server (`crates/server`), the
sandbox (`crates/sandbox`) and the `singlepage` CLI (`cli/singlepage`).
"As built" lists where the code differs from the plan below.
This plan replaces the "File uploads (`ctx.files`)" sketch in IDEAS.md;
"What changes from IDEAS.md" below says which parts of it still hold.

## As built

Where the code differs from the plan below, or settles what it left open:

- **Modules.** The objects API is `crates/server/src/objects_api.rs`, not
  part of `api.rs` (which only routes to it: `ApiRoute::Objects`). The
  write pipeline is `FileStore::put`, not `write`.
- **Lifecycle lock.** It moved to `sites::lifecycle_lock()` and became a
  `tokio::sync::RwLock`, so a commit can hold it across `.await`; the
  synchronous callers in `api.rs` use `blocking_read` / `blocking_write`
  inside `spawn_blocking`.
- **The blob store trait.** `BlobReader` is `{ len, reader }` with an
  `AsyncRead`, not a stream of `Bytes` (callers wrap it in `ReaderStream`).
  The trait has one more method, `remove_stale(slot, older_than)`, for the
  sweep's `tmp/` cleanup, which `list` (blobs only) doesn't cover.
- **Orphan age** is the blob's inode change time (ctime), not its mtime: a
  rename or a hard link refreshes ctime, so a copy or a preview link is
  never mistaken for an hour-old orphan before its row commits.
- **Admission** subtracts the size of the object being replaced, so
  replacing a large object near the quota isn't refused. It also checks
  the garbage allowance (the Quotas row), which the original plan didn't
  have: `garbage` gained a `size` column and `usage` a `garbage_bytes`
  column in version 1's schema (no file had shipped, so no upgrade step).
  Expired garbage is swept every minute; the tmp/orphan scan stays hourly.
- **Content type on overwrite.** A write without a type keeps the stored
  object's type, as the public flag does; a new key gets a guess from its
  extension (`ctx.files.put` of a string: `text/plain; charset=utf-8`, sent
  to the host as `defaultType`). The API can tell "no `Content-Type`" from a
  default: the CLI's reqwest `RequestBuilder::body` sets none (checked in
  reqwest 0.13.5's source, and by an e2e test that a re-upload keeps a type).
- **The disk floor** refuses a write when the free space is less than the
  floor plus the declared length (a copy is exempt: it uses no new disk).
  `SINGLEPAGE_MIN_FREE_DISK_BYTES=0` turns it off. Reads are never refused.
- **`copy`** also takes `ifMatch` / `ifNoneMatch` (checked against the
  destination), counts against the quota like any object, keeps the
  source's content type unless one is given, and sets the public flag as a
  put does (the destination's existing flag, else private).
- **`ctx.files.response`.** The descriptor is
  `{ key, status, headers, download }`, recognised by a private `WeakSet`
  in the prelude (not a `__file` field), so a handler can't forge one by
  returning a look-alike object. Its headers replace defaults such as
  `Cache-Control`, but can't replace `Content-Type`, `Content-Length`,
  `Content-Range`, `Content-Disposition`, `Content-Security-Policy`,
  `X-Content-Type-Options`, `ETag`, `Last-Modified`, `Accept-Ranges` or
  `Transfer-Encoding`. A status other than 200 sends the whole object
  without range or conditional handling. A stored file served this way
  (or from `/__files`) never gets the injected client tag.
- **`Representation`** (`static_files.rs`) gained `precondition_failed`
  (`If-Match`, else `If-Unmodified-Since`; only the object routes call it)
  and `respond_with`, which streams from a callback instead of a path.
- **The global body cap** is now checked after the URL is parsed, on the
  normalised path, so the `PUT …/objects/object` exemption can't be reached
  through dot segments. A request with an oversized `Content-Length` and a
  bad `Host` now gets 400 for the `Host` rather than 413; the existing
  conformance tests are unchanged and pass.
- **Errors on a `PUT`** that leave the body unread close the connection
  (`Connection: close`), as the global cap does, rather than drain it.
  503 carries `Retry-After: 5`.
- **No preview from the objects routes.** Every objects route answers 409
  for `slot=preview` on a site without a preview, instead of the plan's
  "created by the first `PUT`"; the CLI says to run `singlepage watch` (or
  `preview reset --from-live`) or pass `--live`. `ctx.files` can't create
  a slot either (it only runs in one, and the store never creates a slot's
  directory).
- **Preview reset** (and delete) hold the exclusive lifecycle lock only
  for two short steps. Under it: rename the old preview aside and, for
  `--from-live`, copy live's databases (`files.sqlite` without its
  `garbage`) into a staging directory named like a deletion leftover
  (`.deleting-…`, so a crash's leftover is purged at the next start).
  Without it: hard-link the blobs the copy names into the staging
  `data/objects/` (`BlobStore::seed`: all links first, then one fsync per
  shard directory and one of `objects/`), and remove the old preview's
  tree. Under it again: rename the staging directory into place (anything
  created at the preview's path meanwhile is moved aside and removed).
  The lock isn't needed for the links: the copy names only live objects,
  and live unlinks a blob no sooner than 15 minutes after it stops naming
  it. **Failure state:** if any step fails, the staging directory is
  removed and there is no preview, as after `preview delete` (the old one
  is already gone); a preview whose rows name missing blobs can't arise.
  A blob live's row names but that is missing anyway (a store
  inconsistency) has its row dropped from the copy, with a server log line.
- **A row whose blob is missing** answers 404 `no such object` on the API
  (`not found` on `/__files`, the same as an absent object), and is logged.
- **Keys in `/__files`** that fail the key rules are a 404, not a 400.
- **`ctx.files` errors**: an offset past the end, or a range over 16 MiB,
  is a `RangeError`; so is a `put` or `copy` over the per-object cap, with
  its own message (`ctx.files.put: the object is larger than the
  per-object limit (<n> bytes)`); `setPublic` and `copy` of a missing key throw
  `Error("no such object: <key>")`. A `ctx.files` call made by a server
  built outside a Tokio runtime throws (only some unit tests do that).
- **CLI.** `singlepage files` also gained `base64` (for `Content-Digest`;
  it was already in `cli/Cargo.lock`) and tokio's `fs` and `io-util`
  features. `put` waits out 503s as `sync` does. `usage` also shows the
  bytes of old versions waiting to be removed. `rm -r` deletes one object at a time. `put` prints the slot
  it wrote to; `get` writes to `.<name>.<pid>.part` beside the target and
  renames. reqwest's `stream` feature (0.13.5: `impl From<tokio::fs::File>
  for Body`) streams uploads; the CLI sets `Content-Length` itself.
- **`MemoryHost`** (sandbox tests) keeps files in memory with a simplified
  precondition check; with no type, an existing object's or the default
  type is kept, else `application/octet-stream` (the server guesses from
  the key).

## Problem

A site has nowhere to keep a file. KV values are JSON text capped at 256 KB
(`MAX_KV_VALUE_BYTES`), `app.sqlite` is capped at 100 MiB and holds rows,
and `public/` is code: it is written by the deploy key, versioned by
releases and replaced by `promote`. A photo archive, a PDF a server
function generates, an export a cron job writes, or a folder of media the
owner wants to push from their laptop has to go to a third party through
`ctx.fetch`, with its own credentials in `.env`.

Owners also have no way to move files in and out of a site's data: no
seed, no sync, no copy for a backup.

## Goal

Each site slot (live, preview) gets one store of objects, named by keys
the caller chooses, reachable two ways:

- **Server code**: `ctx.files` in server functions and cron, a host call
  into the store.
- **The owner**: management API routes under `/api/sites/<name>/objects`,
  authenticated with the deploy key, and `singlepage files` commands on top
  of them.

```sh
singlepage files sync ./photos photos/ --live    # upload new and changed files
singlepage files ls photos/ --live
singlepage files get photos/2026/beach.jpg --live
```

```js
// server/avatar.js
export default (req, ctx) => {
  const info = ctx.files.put(`avatars/${ctx.user.id}.png`, req.bytes, {
    contentType: "image/png",
    public: true,
  });
  return { url: ctx.files.url(info.key) };   // "/__files/avatars/<id>.png"
};
```

Bytes stay on the droplet's sites volume, behind a blob-store trait, so a
remote bucket (DigitalOcean Spaces, R2) could replace the disk later. The
key model (flat UTF-8 keys, listing by prefix and delimiter) is S3's, so
an S3-compatible front could be added later without changing the store.

Not in v1: visitor uploads, an S3-compatible endpoint, resumable uploads
(see "Later").

## Decisions

| Question | Decision | Why |
| --- | --- | --- |
| Keys | **Caller-chosen**, 1 to 1024 bytes of UTF-8, no C0 control characters or DEL. Slashes and dot segments are allowed: keys never become paths. | Site code and owners think in names (`avatars/<id>.png`, `photos/2026/x.jpg`); a random-id store makes every site keep its own name index in KV. The limits are S3's, so the key space fits an S3 front later. |
| Layout | `data/files.sqlite` (metadata) and `data/objects/<2 hex>/<32 hex>-<label>` (bytes), temp files in `data/objects/tmp/`. One immutable blob per object version, named by a random id followed by a readable label cut from the key's file name (see "Blob names"). | The fourth file of the split by owner (`docs/storage.md`). The random id alone makes the name unique and safe, so nothing depends on the label: it is there so an operator looking at `objects/` or a backup can tell what a blob is without opening `files.sqlite`. Only a fixed safe alphabet of the key reaches the filesystem, never the key itself. |
| Metadata database | `files.sqlite`, `application_id` `SPfi` (`0x5350_6669`), version 1, `synchronous = FULL`, opened on first use like `app.sqlite`. | Same rules as the other three files: the user's data is synced on every commit, and sites that never store a file have no file. |
| Overwrite and delete | A put writes a new blob and swaps the row's blob id in one transaction; a delete removes the row. A trigger moves the old blob id into a `garbage` table, and the sweep unlinks it after 15 minutes. | A reader that already opened the old file keeps reading it; a delete never fails half-way; a backup that copies `objects/` within 15 minutes of `.backup`-ing `files.sqlite` is consistent. |
| ETag | **The SHA-256 of the content**, hex, as a strong ETag (`"<64 hex>"`), computed while the body streams. Stored as `sha256`. | `sha2` is already a dependency. It is a real content hash, so `singlepage files sync` can skip unchanged files by comparing it with the local file's, and `If-None-Match` / `If-Range` in the `static_files.rs` code work unchanged. An MD5 ETag would only matter to S3 clients. |
| Blob store trait | **Bytes only**: create (stream in, commit, abort), open (range), delete, link, list ids. Keys, listing, the public flag and quotas stay in `files.sqlite`. | A remote backend then only has to hold blobs by id, and `ctx.files`, the API and `/__files` behave the same on every backend. |
| Owner access | **Management API routes**, deploy key, `?slot=` like `files`, `logs` and `eval`. | The owner already holds the deploy key, and the CLI already speaks this API. No new credentials, host or certificate. |
| Route name | **`/api/sites/<name>/objects`**. The existing `/api/sites/<name>/files?path=` keeps uploading site code. | "files" is taken by code uploads, and mixing the two would invite an agent to put a photo in `public/` or a script in the store. "Objects" is also what the stored things are called everywhere below; the CLI command stays `singlepage files` because that is what people will type, and its help says it is the site's stored files, not its code. |
| Key in the URL | **In the query**: `?key=<percent-encoded>`, as `files` takes `?path=`. | The path goes through `url::Url`, which removes dot segments (also `%2E%2E`) and would turn `a/../b` into `b`. The query is never normalised. `query_pairs` decodes `+` as a space, so clients encode a literal `+` as `%2B`; the CLI uses `form_urlencoded`. |
| Upload size | **One streamed `PUT` per object, up to `SINGLEPAGE_MAX_FILE_OBJECT_BYTES` (256 MiB)**, exempt from the 25 MiB global body cap for this route only. No multipart, no resumable upload in v1. | 256 MiB uploads in a few minutes on a home connection, and the CLI retries a failed file from the start. Resumable upload is a protocol of its own (see "Later"). |
| Quotas | Per slot: `SINGLEPAGE_MAX_SITE_FILES_BYTES` (1 GiB), `SINGLEPAGE_MAX_SITE_FILES_OBJECTS` (100 000); per object 256 MiB. Real object bytes, counted by triggers. Over a cap: **507**, as for KV; over the per-object cap: **413**. Replaced and deleted blobs waiting out the grace period (`garbage`) are counted too (`usage.garbage_bytes`), against an **allowance equal to the byte quota**: a write that would take them past it sweeps the slot's expired garbage, then is refused (507, "old versions … are still being cleaned up; retry in a few minutes"). Deletes are never refused. | Sized so one site can't fill a disk shared by every site, kamal-proxy and the image store. The preview has its own quota, as for KV. Without the allowance, overwriting one object in a loop would pile up garbage without bound for 15 minutes plus a sweep interval. An allowance of one quota means re-uploading everything a slot holds once never hits it, and a slot's disk stays within about three quotas (objects, allowance, and what deletes add). |
| `ctx.files` | **Synchronous**, like `ctx.kv` and `ctx.sql`, at most 16 MiB per call; `ctx.files.response(key)` streams a whole object without it entering the heap. | Each context has its own worker thread (`pool.rs`), so blocking file IO blocks only the calling context. 16 MiB fits the 64 MB heap with the copies the boundary makes (below). |
| Public reads | **Objects are private unless marked public.** Public objects are served on the site's own hosts at `GET /__files/<key>`, behind the preview and access gates, with the IDEAS.md serving rules (stored type, `nosniff`, CSP `sandbox`, `attachment` outside an allowlist). | A site has to be able to show what it stores. Owner uploads are trusted about as much as `public/`, but `ctx.files` may be storing bytes a visitor sent to a server function, and the store can't tell the two apart, so every object is served as if it might be hostile. Active content that is meant to run belongs in `public/`. |
| Metadata | Content type and the public flag only. No user metadata, `Cache-Control` or `Content-Disposition` per object in v1. | Nothing in v1 needs them, and the schema holds only what v1 uses. Adding a nullable column later is an additive change. |
| API version | **No bump.** `API_VERSION` and `MIN_CLIENT_API_VERSION` stay. | New routes don't change any existing request (`api.rs`'s rule for bumping), and older CLIs never call them. A new CLI against an older server gets the router's `404 {"error":"not found"}`, which the `files` commands turn into "this server has no file storage yet"; an object that doesn't exist is a different 404 (`no such object`). |
| Events | **None in v1.** File changes are not broadcast on `/__events`. | Like `ctx.sql`. An event is easy to add when a site needs one. |
| Stats | **None in v1.** `/__files` reads are not counted. | `stats.kind` has a `CHECK` constraint, so a new kind is a schema step; not worth it before anyone asks. |

## Storage

### Layout

```
sites/<name>/data/                       # and sites/<name>/preview/data/
  site.sqlite  kv.sqlite  app.sqlite
  files.sqlite                           # object metadata and quota counters
  objects/
    tmp/<random>.part                    # uploads in progress
    3f/3f9c…e1-summer-2026.jpg           # one immutable blob per object version, 0444
```

`data/` is never served (`docs/storage.md`), and the sandbox may not read
it (`crates/sandbox/src/paths.rs`), so blobs are only reachable through the
store.

### Blob names

A blob's file name is `<id>-<label>`: 32 random hex characters, a hyphen,
and a label made from the key when the blob is written. The row's `blob`
column holds the whole name, so the store never has to rebuild it.

The label is the key's last segment (what follows the final `/`), made
safe:

- ASCII letters and digits, `.`, `_` and `-` are kept, letters lowercased;
  every other run of bytes becomes one `-`;
- leading dots and hyphens are dropped, so a label is never hidden and
  never `.` or `..`;
- the stem is cut to 40 characters and the extension (after the last `.`)
  to 8, so `.jpg` survives a long name;
- a key with nothing left (`照片/`, `...`) gets the label `file`.

`photos/2026/Summer 2026.JPG` is stored as `3f/3f9c…e1-summer-2026.jpg`.

The label is a hint and nothing reads it back: lookups go from key to row
to the stored name, and the sweep recognises a blob by its whole name.
Blobs are immutable, so the label is the key's name at write time;
`ctx.files.copy` links the bytes under a new id with the new key's label.
Two keys with the same file name get the same label and different ids.
Labels do put part of each key in directory listings and backups, which
only the operator can read.

### `files.sqlite`

```sql
CREATE TABLE objects (
    key          TEXT PRIMARY KEY,      -- BINARY collation: UTF-8 byte order
    blob         TEXT NOT NULL UNIQUE,  -- file name: <32 hex>-<label>
    size         INTEGER NOT NULL,
    sha256       TEXT NOT NULL,         -- 64 hex characters; the ETag
    content_type TEXT NOT NULL,
    public       INTEGER NOT NULL DEFAULT 0 CHECK (public IN (0, 1)),
    modified     INTEGER NOT NULL       -- ms since the epoch
) STRICT;
CREATE TABLE garbage (
    blob  TEXT PRIMARY KEY,
    size  INTEGER NOT NULL,             -- bytes on disk until unlinked
    since INTEGER NOT NULL              -- ms; unlinked 15 minutes later
) STRICT, WITHOUT ROWID;
CREATE TABLE usage (
    bytes         INTEGER NOT NULL,
    objects       INTEGER NOT NULL,
    garbage_bytes INTEGER NOT NULL
) STRICT;
INSERT INTO usage VALUES (0, 0, 0);
-- objects_insert, objects_update (OF blob, size), objects_delete keep
-- usage equal to the rows, as kv_db.rs does; objects_update and
-- objects_delete also insert OLD.blob (with OLD.size) into garbage, so no
-- statement can forget a replaced or deleted blob; garbage_insert and
-- garbage_delete keep usage.garbage_bytes equal to garbage's rows.
```

`usage` has one row. When visitor uploads come (see "Later"), a pool
column on `objects` and a row per pool in `usage` arrive with them as a
schema step, under the two-deploy rule in `docs/storage.md`.

### Write path

The same pipeline (`files/mod.rs`, `FileStore::write`) serves the API's
`PUT` and `ctx.files.put` / `copy`:

1. **Declared size.** The API's `PUT` must carry `Content-Length` (411
   otherwise; a chunked body is refused). Over the per-object cap is a
   413 before any byte is read.
2. **Admission.** Reserve the declared size against the slot's quota in
   memory (`usage.bytes` plus outstanding reservations), so concurrent
   uploads can't each pass the check; 507 if it doesn't fit. Take a
   permit from a per-slot semaphore (4) and a global one (8), waiting up to
   10 s, else 503 with `Retry-After`.
3. **Stream** frames into `objects/tmp/<random>.part` through a 64 KiB
   `BufWriter`, feeding SHA-256 as bytes pass. More bytes than declared
   stop the read at once; fewer, or 30 s without a frame, abort the upload
   (400 / 408). Memory per upload is one frame, the buffer and the hasher,
   whatever the object's size.
4. **Verify** the `Content-Digest: sha-256=:<base64>:` the client may send
   (RFC 9530); a mismatch is a 400 and deletes the temp file.
5. **Commit**, under the lifecycle lock taken **shared** (only for this
   step, not the stream), after re-checking that the slot's directory
   still exists: fsync the file, rename it to `objects/<aa>/<id>-<label>`, fsync
   the directory, then one `IMMEDIATE` transaction that evaluates
   `If-Match` / `If-None-Match` against the current row (412), upserts the
   row (the trigger moves a replaced blob to `garbage`), reads `usage` back
   and rolls back past a cap (507). A rollback puts the new blob in
   `garbage` too.
6. Release the reservation and the permit, on every path.

A crash between rename and commit leaves a blob with no row; a crash
before the rename leaves a file in `tmp/`. The sweep removes both.

`lifecycle_lock` moves out of `api.rs` into `sites.rs`, which both
`api.rs` and `files/` use.

### Reads

A read looks up the row, opens the blob and streams it with the `Range`,
`ETag` and `Last-Modified` code in `static_files.rs` (`Representation`,
`respond_file`), extended with `If-Match` and `If-Unmodified-Since` for the
API. The sweep never unlinks a blob that became garbage less than 15
minutes ago, so a read that found the row always finds the file.

### Sweep

Every minute, for each slot that has a `files.sqlite` (`files/sweep.rs`,
started with cron at boot), and whenever a write finds the slot over its
garbage allowance:

- unlink blobs in `garbage` older than 15 minutes and delete their rows;

and every hour, and at startup, that and:

- remove `tmp/` files older than one hour;
- remove blobs older than one hour that no row of `objects` or `garbage`
  names (a crash between rename and commit).

### The blob store trait

```rust
/// Where object bytes live. Keys, listing, the public flag and quotas
/// are files.sqlite's; a backend only holds blobs by id.
pub trait BlobStore: Send + Sync + 'static {
    /// A writer for a new blob in `slot`; nothing is visible until `commit`.
    /// `label` is the readable part of its name ("Blob names"), already safe.
    fn create(&self, slot: &str, label: &str)
        -> BoxFuture<'_, io::Result<Box<dyn BlobWriter>>>;
    /// `len` bytes from `offset` (the whole blob for `None`).
    fn open(&self, slot: &str, blob: &BlobId, range: Option<(u64, u64)>)
        -> BoxFuture<'_, io::Result<BlobReader>>;   // { len, reader: AsyncRead }
    fn delete(&self, slot: &str, blob: &BlobId) -> BoxFuture<'_, io::Result<()>>;
    /// The same bytes under `to` in `to_slot` (a hard link on disk). `to`
    /// is the same name for a preview reset, a new one for a copy.
    fn link(&self, from_slot: &str, blob: &BlobId, to_slot: &str, to: &BlobId)
        -> BoxFuture<'_, io::Result<()>>;
    /// Every blob id with its age, for the sweep.
    fn list(&self, slot: &str) -> BoxFuture<'_, io::Result<Vec<(BlobId, Duration)>>>;
}

pub trait BlobWriter: Send {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, io::Result<()>>;
    /// Durable and visible under the returned id.
    fn commit(self: Box<Self>) -> BoxFuture<'static, io::Result<BlobId>>;
    fn abort(self: Box<Self>) -> BoxFuture<'static, ()>;
}
```

A `BlobId` is the blob's whole name, id and label; `BlobId::new(label)`
draws the random part. Boxed futures keep the trait object-safe
(`Arc<dyn BlobStore>`), as the sandbox's `DnsResolver` is. Hashing and size checks sit above it in `FileStore`, so a
backend only moves bytes. `LocalBlobs` (`files/local.rs`) is the only
implementation in v1. `ctx.files.copy` within a slot is a `link` to a new
blob id, so it costs no disk.

`ServerHost` (the sandbox side) holds a `tokio::runtime::Handle` and calls
`FileStore` with `handle.block_on`: sandbox workers are plain threads,
never runtime threads, so this is allowed and keeps one async API for the
HTTP routes and the sandbox.

## Management API

All deploy key, all `?slot=live|preview` (default live, as for the other
routes; the CLI picks the slot), all errors `{"error": "…"}` with the
status, as elsewhere in `api.rs`. Keys travel in `?key=`.

| Method & path | Purpose |
| --- | --- |
| `GET /api/sites/<name>/objects?prefix=&delimiter=&after=&limit=` | `{ objects: [{ key, size, sha256, contentType, public, modified }], prefixes: [string], next: string \| null }` in key order, at most `limit` (default and maximum 1000) entries counting both lists. With a `delimiter`, keys that continue past it after `prefix` are rolled up into `prefixes` (`photos/2026/`). `next` is the last key or prefix returned; pass it as `after`. |
| `GET /api/sites/<name>/objects/usage` | `{ bytes, objects, garbageBytes, maxBytes, maxObjects, maxObjectBytes, maxGarbageBytes }` for the slot. |
| `PUT /api/sites/<name>/objects/object?key=&public=` | Store the body as the object. `Content-Length` required; `Content-Type` is stored (when absent, an existing object keeps its type and a new one's is guessed from the key's extension with `mime_guess`, as for static files); `Content-Digest`, `If-Match` and `If-None-Match: *` are honoured. `public` is `true` or `false` (default: the existing object's flag, else `false`). Answers `200` with the object's info. |
| `GET` / `HEAD /api/sites/<name>/objects/object?key=` | The bytes, with `Content-Type`, `Content-Length`, `ETag`, `Last-Modified` and `Singlepage-Public`; one `Range`, `If-Range`, `If-None-Match`, `If-Modified-Since`, `If-Match`, `If-Unmodified-Since`. Private and public objects alike. |
| `PATCH /api/sites/<name>/objects/object?key=` `{ public?, contentType? }` | Change the flag or the type without re-uploading; answers the info. |
| `DELETE /api/sites/<name>/objects/object?key=` | `{ ok, deleted }`; `deleted` is false when there was no such object. |

Errors: 400 for a bad key, slot or digest; 401 / 404 `unknown site` from
`deploy_auth`; 404 `no such object`; 408 for a stalled body; 411 without
`Content-Length`; 412 for a failed precondition; 413 over the per-object
cap; 416 for an unsatisfiable range; 503 when no upload permit is free;
507 over a quota. Every route answers 409 `the site has no preview yet:
\`singlepage watch\` creates it` for `slot=preview` on a site without a
preview: the objects routes never create one (a preview with no code would
replace live's files on `promote`).

**Getting past the global body cap.** `app.rs` refuses a declared length
over `SINGLEPAGE_MAX_BODY_BYTES` before routing. That check moves after the
path is known and skips `PUT /api/sites/*/objects/object`, whose handler
reads `Body` frames itself and enforces the per-object cap. axum's
`DefaultBodyLimit` only applies to extractors; a conformance test uploads
64 MiB to prove the raw body isn't limited.

## `ctx.files`

| Call | Returns |
| --- | --- |
| `ctx.files.put(key, data, { contentType?, public?, ifMatch?, ifNoneMatch? })` | The object's info. `data` is a `Uint8Array`, an `ArrayBuffer` or a string (encoded as UTF-8, default type `text/plain; charset=utf-8`; otherwise the type is guessed from the key). `ifNoneMatch: "*"` writes only if the key is new. |
| `ctx.files.get(key, { offset?, length? })` | `{ ...info, bytes }`, or `null`. A range reads part of an object too large for one call. |
| `ctx.files.head(key)` | The info, or `null`. |
| `ctx.files.delete(key)` | `true` if it existed. |
| `ctx.files.list({ prefix?, delimiter?, after?, limit? })` | `{ objects: [info], prefixes: [string], next: string \| null }`, as the API's listing. |
| `ctx.files.copy(from, to, { contentType?, public? })` | The new object's info. A hard link, so any size and no new disk. |
| `ctx.files.setPublic(key, public)` | Nothing; throws if there is no such key. |
| `ctx.files.url(key)` | `"/__files/" + key` with each segment percent-encoded. Pure string work: says nothing about whether the object exists or is public. |
| `ctx.files.response(key, { status?, headers?, download? })` | A reply descriptor. Returned from a handler, the server streams the object itself (Range, ETag and the serving rules below), without the bytes entering the heap. `download: "name.pdf"` sets `Content-Disposition: attachment`. A missing key is a 404. This is how a private object reaches a browser after the function has checked who is asking. |

Info is `{ key, size, sha256, contentType, public, modified }`
(`modified` in ms).

- **Sizes.** `put` and `get` move at most **16 MiB** per call (a
  `RangeError` above it). Bytes into the host are read through
  `Uint8Array.prototype.toBase64` (`docs/host-calls.md`), so a 16 MiB put
  briefly holds the array and a 21 MiB string; with a 16 MiB `req.bytes`
  beside them that is still under the 64 MB heap. Larger objects arrive
  through the API and leave through `response`, `copy` or ranged `get`.
- **Errors.** A missing object is `null` from `get`/`head` and `false`
  from `delete`, never a throw. A bad key or option is a `TypeError` or
  `RangeError`; a failed precondition throws `Error("precondition
  failed")`; quota errors keep their kind (`site file storage limit
  exceeded (<n> bytes)`), as for KV.
- **Deadline.** A call that starts after the call's deadline throws, like
  SQL. A call that has started runs to the end; the 16 MiB cap bounds how
  long that is.
- **Same store, same rules.** `ctx.files` goes through `FileStore`, so
  quotas, the write pipeline, `garbage` and the sweep are shared with the
  API. An object `ctx.files` wrote is visible to `singlepage files` at
  once, and the other way round.
- **Previews and cron.** A preview's code uses the preview's store; cron
  (live only) uses live's. `singlepage eval` gets `ctx.files` too.

### Host calls

| Call | Returns | Notes |
| --- | --- | --- |
| `__host_files_put(key, bytes, options)` | info record | `options` `{ contentType, public, ifMatch, ifNoneMatch }`, each `null` when absent |
| `__host_files_get(key, offset, length)` | `{ info, bytes }` or `null` | `offset`/`length` numbers or `null` |
| `__host_files_head(key)` | info record or `null` | |
| `__host_files_delete(key)` | boolean | |
| `__host_files_list(prefix, delimiter, after, limit)` | `{ objects, prefixes, next }` | |
| `__host_files_copy(from, to, options)` | info record | |
| `__host_files_set_public(key, public)` | | |

An info record is `{ key, size, sha256, contentType, public, modified }`.
The prelude in `crates/sandbox/src/js.rs` builds the methods above on these.
`ctx.files.response` and `url` are prelude-only: the descriptor is
`{ key, status, headers, download }`, recognised by a private `WeakSet`,
which the driver passes to the server as a new `Reply::file`. `SandboxHost`
(`crates/sandbox/src/host.rs`) gets one method per call, with `ObjectInfo`,
`PutOptions` and `ListPage` types next to `SqlStatement`; `MemoryHost` gets
an in-memory implementation for the sandbox's tests.

## Serving public objects

`GET`/`HEAD /__files/<key>` on a site's hosts (a new `Reserved::Files` in
`reserved.rs`; `routes.rs` already refuses `/__*` routes). The key is the
percent-decoded path after the prefix, so keys with `.` or `..` segments
can't be reached here (the URL is normalised); the docs say so. The route
runs after the preview and access gates, so a private site's files are as
private as its pages, and an object that is not public looks absent (404),
as a private KV key does. The same headers go on `ctx.files.response`:

- `Content-Type` as stored, never sniffed; `X-Content-Type-Options:
  nosniff`;
- `Content-Security-Policy: sandbox; default-src 'none'`, so a document
  opened from here runs no script and has an opaque origin (it doesn't
  affect an `<img>` or `<video>` that loads the object);
- `Content-Disposition: attachment` unless the type is on a small allowlist
  (`image/` raster types, `audio/`, `video/`, `application/pdf`,
  `text/plain`); HTML, SVG, XML and scripts are never inline;
- `Cache-Control: no-cache` with the ETag and `Last-Modified`, and the
  Range handling of static files.

These are the rules IDEAS.md set for visitor uploads. They apply from v1
because server code can already store what a visitor sends it. An owner
who wants a page or a script to run puts it in `public/`, which is trusted
code.

## Large uploads through the proxies

An upload is one request: Caddy → kamal-proxy → the app.

- **kamal-proxy buffers request bodies** by default (Kamal's proxy docs:
  1 MB in memory, the rest in a temp file; bodies up to 1 GB). A 256 MiB
  upload is therefore written to the proxy's disk first, then sent to the
  app over loopback in seconds. The 1 GB cap is above the per-object cap.
  The cost is disk: up to 8 concurrent 256 MiB uploads can hold 2 GiB in
  the proxy's temp directory for a while, on the same disk as the sites.
- **Slow clients.** kamal-proxy's request body timeout is per read (an
  upload that keeps making progress is never cut off; checked in its
  `request_body_timeout_middleware.go` on `main`), and its
  `response_timeout` (30 s) is the wait for response headers after the
  request has been forwarded (`ResponseHeaderTimeout` in `target.go`).
  Because the proxy buffers, the app receives the body quickly and
  answers well inside 30 s; the fsync of 256 MiB is the slowest step.
  Caddy sets no body timeout by default.
- **The app's idle-body timeout** (30 s without a frame) matters only when
  buffering is off; it bounds a stalled client either way.
- **Resumable uploads are not needed in v1.** A 256 MiB file takes about
  3.5 minutes at 10 Mbit/s; if the connection drops, `singlepage files`
  retries that file from the start. Raising the per-object cap well past
  256 MiB is when resumable uploads (or parts) start to matter.

## CLI changes

All take the deploy key, as `logs` and `eval` do, and default to the
preview, with `--live` for live (as `watch`, `logs` and `eval`).

| Command | Behaviour |
| --- | --- |
| `singlepage files ls [PREFIX] [-r] [--live] [--json]` | List objects under `PREFIX`: one level (with `/` as the delimiter, sub-prefixes shown as `dir/`), or everything with `-r`. Size, modified time, `public`, key. Pages through `next` itself. |
| `singlepage files put <LOCAL> <KEY> [--public] [--content-type T] [--live]` | Upload one file, streamed from disk (never read into memory whole), with `Content-Digest`. `KEY` ending in `/` appends the file's name. |
| `singlepage files get <KEY> [LOCAL] [--live]` | Download one object to `LOCAL` (default: the key's last segment in the current directory; `-` for stdout), via a temp file and rename. |
| `singlepage files rm <KEY>... [-r PREFIX] [-y] [--live]` | Delete objects; `-r PREFIX` deletes everything under a prefix after showing the count and asking. |
| `singlepage files public <KEY> [--off] [--live]` | Set or clear the public flag. |
| `singlepage files sync <DIR> [PREFIX] [--public] [--delete] [--dry-run] [-y] [--live]` | One-way, local to remote. Lists the remote prefix, hashes local files, uploads files that are new or whose size or SHA-256 differ, 4 at a time (the server's per-slot upload limit, `SLOT_UPLOADS`; a test keeps them equal), waiting out a 503 for its `Retry-After` (at most 30 s) without counting it as a failure unless it happens more than 10 times. `--public` uploads public and also makes unchanged private files public; without it, flags are left alone. Remote objects with no local file are left alone unless `--delete`, which shows them and asks first (`-y` skips the question). Regular files only: symlinks and dotfiles are skipped and reported. A failed file is retried twice, then reported; the exit code is 1 if any file failed. |
| `singlepage files usage [--live] [--json]` | Bytes and objects used against the slot's quota, and the per-object cap. |

Size plus SHA-256 is the unchanged test because modification times don't
survive a checkout, and the server's hash is the ETag it already has. The
CLI gains `sha2` and reqwest's `stream` feature (for uploading from a file
without buffering it); the content type is left to the server, so it needs
no `mime_guess`.

The agent guide (`cli/singlepage/skill-template.md`) gets a section on
`ctx.files` and `singlepage files`:

- Stored files are the site's data, not its code: they don't go in
  `public/`, aren't part of releases, and `promote` doesn't move them.
- The commands work on the preview by default; writing to or deleting
  from live (`--live`) needs the owner's go-ahead, as `promote` does, and
  `sync --delete` on live always does.
- Objects are private unless marked public, and are served from
  `/__files/` with strict headers, so HTML or SVG there never runs.

`cli/singlepage/types/singlepage.d.ts` gets the `ctx.files` types.

## Previews

- The preview's store is its own `files.sqlite`, `objects/` and quota
  under `sites/<name>/preview/data/`, all of which falls out of `site_dir`.
- `preview reset --from-live` copies live's `files.sqlite` with `VACUUM
  INTO` (as it does `kv.sqlite` and `app.sqlite`) and **hard-links** every
  blob into the preview's `objects/`: a few syscalls per object, no extra
  disk. Blobs are never written in place (a write is a new blob) and are
  `0444`, so the hard-link hazard in `docs/preview-slots.md` doesn't arise;
  a delete in one slot unlinks only that slot's name.
- `promote` and `rollback` never touch files, like KV and SQL.
- `preview delete` / `reset` remove the preview's objects with its
  directory.

## Site deletion

`close_site` closes `files.sqlite` with the others, and removing the
directory removes the objects. Deletion takes the lifecycle lock
exclusively, and a commit takes it shared and re-checks the directory, so
no upload can recreate a deleted site. Removing a gigabyte of blobs is
slower than removing three databases, so the `remove_dir_all` of the
renamed `.deleting-…` directory moves out of the locked section (the
rename is the atomic step; `purge_deleted` already finishes leftovers at
startup).

## Server changes

1. **`config.rs`**: the three quota variables and
   `SINGLEPAGE_MIN_FREE_DISK_BYTES`.
2. **`storage/files_db.rs`** (new): the schema, statements and triggers;
   `SiteDbs` gains `files`, opened on first use; `close_site` closes it.
3. **`files/`** (new): `FileStore` (write pipeline, reservations, permits,
   quotas, listing), `BlobStore` and `LocalBlobs`, the sweep.
4. **`api.rs`**: `ApiRoute::Objects` (list, usage, object) and its
   handlers; preview reset links blobs; `lifecycle_lock` moves out;
   deletion's removal moves outside the lock.
5. **`app.rs`**: the global body cap check after the path is known, with
   the object `PUT` exempt; `Reserved::Files` routes to `files_route.rs`
   (new).
6. **`static_files.rs`**: `Representation` learns `If-Match` and
   `If-Unmodified-Since`, and takes a stored ETag.
7. **`sandbox_host.rs`**, **`crates/sandbox/src/host.rs`**,
   **`engine/quickjs.rs`**, **`js.rs`**: the host calls, the prelude,
   `Reply::file`; `functions.rs` streams a file reply.
8. **One new server dependency**, `rustix` (its `fs` feature, for
   `statvfs` behind the disk floor). `sha2`, `base64`, `getrandom`,
   `mime_guess`, `httpdate`, `tokio-util` and `http-body-util` are already
   there.

## Backups

```bash
sqlite3 sites/<site>/data/files.sqlite ".backup /backup/<site>-files.sqlite"
rsync -a sites/<site>/data/objects/ /backup/<site>-objects/  # within 15 min
```

Blobs are immutable and are only unlinked 15 minutes after they stop being
referenced, so every blob the backed-up database names still exists while
a copy that starts right after the `.backup` runs. Anything newer than the
database is an unreferenced extra the sweep removes after a restore. An
owner can take their own copy with `singlepage files ls -r --json` and
`get`, which keeps keys and bytes but not the public flag (a `files pull`
is under "Later"). `docs/storage.md`'s table, pragmas, transactions,
quotas and backups sections get the fourth file.

## Questions settled

Settled on 2026-11-30, each as recommended.

1. **Serve public objects in v1?** Settled: yes, `/__files/<key>` with
   the strict rules above plus `ctx.files.response`. The alternative,
   reading only through a server function, puts every image a page shows
   through the sandbox and the function rate limit.
2. **Quota defaults.** Settled: 1 GiB and 100 000 objects per slot,
   256 MiB per object. Still to check before the first deploy: the
   droplet's disk (50 GB on the 2 GB plan, to be confirmed with `df` on
   it), which also holds the images, kamal-proxy's request buffers and
   every other site. The defaults are environment variables, so a smaller
   disk changes configuration, not code.
3. **A free-disk floor.** Settled: yes. Refuse writes (507, "server disk
   full") when the volume has less than `SINGLEPAGE_MIN_FREE_DISK_BYTES`
   (2 GiB) free, read with `statvfs` through `rustix` (a new, small
   dependency with a safe API). Quotas bound each site, not their sum or
   the proxy's temp files.
4. **kamal-proxy buffering.** Settled: turn response buffering off
   (`proxy.buffering.responses: false` in `config/deploy.yml`) so object
   and static file downloads stream instead of landing on the proxy's
   disk first, and keep request buffering, which absorbs slow uploads.
   This touches every static file and takes effect on a deploy, so it is
   a change of its own: check what the live proxy runs with first
   (`kamal proxy details`), and make it with the owner at deploy time,
   not as part of the build.
5. **`sync --delete` on live.** Settled: always ask, even with `-y`, when
   it would delete from live, as `promote` does for a change to public.
   Deleting objects can't be undone; there are no releases for data.
6. **Default `public` for owner uploads.** Settled: private, for the API
   and `ctx.files` alike, with `--public` on `put`/`sync` and `files
   public` to change it. A sync of a folder of photos into a public site
   then needs one explicit flag.
7. **`ls` default.** Settled: one level with `/` as the delimiter (like
   `ls`), `-r` for everything. The alternative, flat by default, is what
   `aws s3 ls --recursive` prints and is easier to pipe.

## Tests

- **Unit (`cargo test`)**
  - `files_db`: triggers keep `usage` equal to the rows, replaced and
    deleted blobs land in `garbage`, a cap rolls the transaction back, and
    listing with `prefix`, `delimiter` and `after` matches a brute-force
    reference over awkward keys (`/`-heavy, non-ASCII, `..` segments,
    keys that sort around the delimiter).
  - Key validation: length in bytes, control characters, empty keys.
  - The write pipeline: short and long bodies, a stalled body, a digest
    mismatch, two concurrent puts that each fit alone but not together,
    `If-Match` / `If-None-Match`, a site deleted mid-upload.
  - Crash recovery: a blob with no row, a `tmp/` leftover and old garbage
    are swept; fresh ones are not; a read of an object overwritten while
    it streams finishes with the old bytes.
  - Preview reset links blobs; deleting in the preview leaves live intact.
  - `ctx.files` through `MemoryHost` and through `ServerHost` (the 16 MiB
    cap, ranges, `null`s, quota kinds, a call after the deadline,
    `response` replies).
- **Conformance (`conformance/files.test.ts`)**, over HTTP only: every API
  route with `slot=live` and `slot=preview`; keys with `+`, spaces, `%`,
  `//`, `..` and non-ASCII in `?key=`; a 64 MiB upload past the global
  body cap; 411, 412, 413, 416 and 507; Range and conditional GETs; the
  unknown-site and wrong-key 401/404s; `/__files` headers, a private
  object's 404, the preview and access gates on `/__files`; `preview reset
  --from-live` carrying objects; site deletion removing them; a server
  function returning `ctx.files.response`.
- **CLI (`cargo test --manifest-path cli/Cargo.toml`)**: `files sync`
  against a release server: a first sync uploads everything, a second is a
  no-op, a changed file of the same size is re-uploaded (hash, not size),
  `--delete` asks and removes extras, `--dry-run` changes nothing; `get`
  round-trips bytes; a server without the routes gives the "no file
  storage" message.
- **Selftest site**: `ctx.files` and `/__files` checks, run after the
  deploy through Caddy and kamal-proxy, plus one 200 MiB `files put`
  against production to see the proxies' buffering and timeouts for real.

## Rollout

Each step ships on its own. `files.sqlite` is a new file that older images
never open, so its first version needs no `also_reads` step; later schema
changes follow the two-deploy rule.

1. **The store**: `files.sqlite`, `LocalBlobs`, `FileStore`, the sweep,
   preview reset and deletion. Reachable only from tests.
2. **`ctx.files`** with the host calls, types, `/__files` and
   `ctx.files.response`.
3. **The management API** and the global body cap exemption.
4. **`singlepage files`** (`ls`, `put`, `get`, `rm`, `public`, `usage`,
   then `sync`).
5. **Docs**: README (a "File storage" section, the CLI commands, the
   Management API table, the environment variables, `/__files` in the
   reserved routes table), `docs/storage.md`, `docs/host-calls.md`, the
   agent guide, the selftest checks, and IDEAS.md (the section becomes a
   pointer to this doc plus the "Later" items). Steps 2 to 4 update their
   own parts as they ship; this step is the pass over the whole.
6. **The disk floor** (question 3).
7. **Proxy tuning** (question 4): a `config/deploy.yml` change made with
   the owner at deploy time, after checking the live proxy's settings and
   the droplet's disk (question 2).

## What changes from IDEAS.md

| IDEAS.md | Now |
| --- | --- |
| Bytes on disk, metadata in `files.sqlite` with its own `application_id`; usage by triggers | Kept. Blobs live in `data/objects/` (not `data/blobs/`). |
| Random ids, no caller-chosen keys | **Replaced**: keys are caller-chosen. Random ids survive as internal blob names, so keys still never become paths. |
| `POST /__files`, `DELETE /__files/<id>` | **Replaced** by the management API (owners) and `ctx.files` (site code). Only `GET /__files/<key>` remains, for public objects. |
| Classes `private` / `readonly` / `readwrite` | **Replaced** by a public flag: nothing but the owner and site code writes in v1. |
| A row with size, content type, SHA-256, class, owner, scan state, created time | Size, content type, SHA-256 (now also the ETag), public, modified. Owner and scan state wait for visitor uploads. |
| Write path: declared length, in-memory reservation, stream with the cap, hash, fsync, rename, re-checking transaction, sweep, lifecycle lock around the commit | Kept, plus `garbage` and its grace period. |
| Serving rules (stored type, `nosniff`, CSP `sandbox`, `attachment` outside an allowlist) | Kept, for every object from v1. Refusing active content at upload waits for visitor uploads. |
| Limits: per-file, per-site bytes and count, concurrency, idle timeout | Kept. The per-user count and the `write` rate bucket wait for visitor uploads. |
| Open uploads and tickets | **Later**, as below. |
| Revocable public links, scanning, CSAM matching | **Later**, before visitor uploads or public image hosting. |
| Change events on `/__events` | **Not in v1.** |
| "Not at first: resumable or multipart uploads, image transforms, dedupe, an S3 backend" | Still not at first. A remote backend sits behind `BlobStore`. |

## Later

- **Visitor uploads through signed upload URLs ("tickets").**
  `ctx.files.createUpload({ key, maxBytes, contentTypes, expiresIn })`
  returns a URL on the site's host whose token is one HMAC with
  `auth_secret` (as the identity cookie and the link tokens are) over the
  slot, the key, the limits, the expiry and the requesting `sp_uid`, single
  use. The browser `PUT`s straight to it, so the bytes never pass through
  QuickJS and the 16 MiB and 60 s limits don't apply. Site code decides who
  gets one. Before it ships: a visitor pool in `usage` far below the
  site's, per-`sp_uid` counts, the `write` rate bucket, objects landing as
  pending until scanned, refusing active content at upload (declared type
  plus the first bytes), and the revocable read key (`?k=`) for public
  links. Open anonymous uploads, if ever, are the same path with a ticket
  any visitor can get.
- **An S3-compatible front**, so aws-cli, rclone and the S3 SDKs can sync,
  back up and seed a site's files. The store's model (flat keys, prefix
  and delimiter listing, one store per slot as a bucket) already fits it;
  it would add SigV4, `aws-chunked` bodies, XML and the subset of
  operations those clients use (multipart included, since aws-cli switches
  to it at 8 MB). Two findings for whoever builds it:
  - Mount it under a path prefix on the main domain rather than a host of
    its own: Supabase Storage serves S3 under `/storage/v1/s3`, and
    aws-cli, rclone and the AWS SDKs accept an endpoint with a path.
    MinIO's clients reportedly reject one (unverified).
  - Deploy keys can't be SigV4 secrets: SigV4 needs the server to
    recompute the signature from the secret, and only the keys' hashes
    are stored. Credentials would have to be derived (an HMAC of
    `auth_secret`, as the link tokens are) or stored apart.
- **Resumable or multipart uploads**, if the per-object cap has to grow
  well past 256 MiB.
- **A remote `BlobStore`** (Spaces, R2): `link` becomes a server-side copy,
  and backups become the provider's.
- **`singlepage files pull`** (remote to local sync) and per-object
  metadata (`Cache-Control`, `Content-Disposition`, user metadata).
- **Streaming `ctx.files`** (a `ReadableStream` body in and out) once the
  runtime has streams, for objects past 16 MiB without ranges.
- Change events, a `file` stats kind, image transforms.
