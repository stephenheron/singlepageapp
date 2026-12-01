//! `files.sqlite`: the metadata of a slot's stored objects (`ctx.files`,
//! `/api/sites/<name>/objects`) and its quota counters. The bytes are blobs
//! in `data/objects/` ([`crate::files`]); a row names its blob.
//!
//! `usage` has one row: the total size and the number of objects, and the
//! bytes of blobs waiting in `garbage`. Triggers on `objects` keep it equal
//! to the rows, as `kv.sqlite`'s do, and move a replaced or deleted row's
//! blob (with its size) into `garbage`, so no statement can forget one;
//! triggers on `garbage` keep `garbage_bytes` equal to its rows. The sweep unlinks garbage after a grace period, so a reader that
//! found a row always finds its blob (`docs/file-storage.md`).
//!
//! Opened on first write, like `app.sqlite`: a slot that never stores a file
//! has no file, and reads of such a slot answer "nothing" without creating it.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use singlepage_sandbox::{ListPage, ListQuery, ObjectInfo};

use super::{Schema, Storage, StorageError, lock, now_ms, open_file};

/// The user's data: every commit is synced to disk (`FULL`).
pub(super) const SCHEMA: Schema = Schema {
    file: "files.sqlite",
    // "SPfi"
    application_id: 0x5350_6669,
    version: 1,
    upgrades: &[],
    also_reads: &[],
    synchronous: "FULL",
    site_owned: false,
    ddl: "CREATE TABLE objects (
              key TEXT PRIMARY KEY,               -- BINARY collation: UTF-8 byte order
              blob TEXT NOT NULL UNIQUE,          -- file name: <32 hex>-<label>
              size INTEGER NOT NULL,
              sha256 TEXT NOT NULL,               -- 64 hex characters; the ETag
              content_type TEXT NOT NULL,
              public INTEGER NOT NULL DEFAULT 0 CHECK (public IN (0, 1)),
              modified INTEGER NOT NULL           -- ms since the epoch
          ) STRICT;
          CREATE TABLE garbage (
              blob TEXT PRIMARY KEY,
              size INTEGER NOT NULL,              -- bytes still on disk until unlinked
              since INTEGER NOT NULL              -- ms; unlinked after the grace period
          ) STRICT, WITHOUT ROWID;
          CREATE TABLE usage (
              bytes INTEGER NOT NULL,
              objects INTEGER NOT NULL,
              garbage_bytes INTEGER NOT NULL
          ) STRICT;
          INSERT INTO usage (bytes, objects, garbage_bytes) VALUES (0, 0, 0);
          CREATE TRIGGER garbage_insert AFTER INSERT ON garbage BEGIN
              UPDATE usage SET garbage_bytes = garbage_bytes + NEW.size;
          END;
          CREATE TRIGGER garbage_delete AFTER DELETE ON garbage BEGIN
              UPDATE usage SET garbage_bytes = garbage_bytes - OLD.size;
          END;
          CREATE TRIGGER objects_insert AFTER INSERT ON objects BEGIN
              UPDATE usage SET bytes = bytes + NEW.size, objects = objects + 1;
          END;
          CREATE TRIGGER objects_update AFTER UPDATE OF blob, size ON objects BEGIN
              UPDATE usage SET bytes = bytes - OLD.size + NEW.size;
              INSERT OR IGNORE INTO garbage (blob, size, since)
                  SELECT OLD.blob, OLD.size, CAST(unixepoch('subsec') * 1000 AS INTEGER)
                  WHERE OLD.blob <> NEW.blob;
          END;
          CREATE TRIGGER objects_delete AFTER DELETE ON objects BEGIN
              UPDATE usage SET bytes = bytes - OLD.size, objects = objects - 1;
              INSERT OR IGNORE INTO garbage (blob, size, since)
                  VALUES (OLD.blob, OLD.size, CAST(unixepoch('subsec') * 1000 AS INTEGER));
          END;",
};

/// The default (and largest) number of entries one listing returns.
pub const MAX_LIST_LIMIT: usize = 1000;

const COLUMNS: &str = "key, size, sha256, content_type, public, modified";

/// A new version of an object, its blob already in place.
#[derive(Debug, Clone)]
pub struct NewObject<'a> {
    pub key: &'a str,
    /// The blob's whole name ([`crate::files::BlobId`]).
    pub blob: &'a str,
    pub size: u64,
    pub sha256: &'a str,
    /// `None`: the existing object's type, else `guessed_type`.
    pub content_type: Option<&'a str>,
    /// The type for a new key written without one (from its extension).
    pub guessed_type: &'a str,
    /// `None`: the existing object's flag, else private.
    pub public: Option<bool>,
}

/// `If-Match` / `If-None-Match` for a write, as header values (a list of
/// entity tags, or `*`).
#[derive(Debug, Clone, Default)]
pub struct Preconditions {
    pub if_match: Option<String>,
    pub if_none_match: Option<String>,
}

/// The slot's caps, checked inside a write's transaction.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub bytes: u64,
    pub objects: u64,
}

/// Why a write's transaction was refused.
#[derive(Debug)]
pub enum CommitError {
    /// `If-Match` / `If-None-Match` failed.
    Precondition,
    /// Over a cap; the message is what site code sees.
    Quota(String),
    Storage(StorageError),
}

impl From<rusqlite::Error> for CommitError {
    fn from(e: rusqlite::Error) -> Self {
        CommitError::Storage(StorageError::Db(e))
    }
}

impl From<StorageError> for CommitError {
    fn from(e: StorageError) -> Self {
        CommitError::Storage(e)
    }
}

/// The quoted strong entity tag of an object.
pub fn etag(sha256: &str) -> String {
    format!("\"{sha256}\"")
}

/// Whether a header-style list of entity tags (`"a", W/"b"`) or `*` matches
/// `info` (none matches an absent object). `strong`: `W/` tags never match.
pub fn tag_list_matches(list: &str, info: Option<&ObjectInfo>, strong: bool) -> bool {
    let Some(info) = info else {
        return false;
    };
    let ours = etag(&info.sha256);
    list.split(',').map(str::trim).any(|t| {
        t == "*"
            || t == ours
            || (!strong && t.strip_prefix("W/") == Some(ours.as_str()))
            // A bare hex digest (as `ctx.files` takes it).
            || t == info.sha256
    })
}

impl Preconditions {
    /// RFC 9110 §13.2.2: `If-Match` (strong comparison), then
    /// `If-None-Match` (weak), against the current object.
    pub fn hold(&self, current: Option<&ObjectInfo>) -> bool {
        if let Some(im) = &self.if_match
            && !tag_list_matches(im, current, true)
        {
            return false;
        }
        if let Some(inm) = &self.if_none_match
            && tag_list_matches(inm, current, false)
        {
            return false;
        }
        true
    }
}

fn info_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ObjectInfo> {
    let size: i64 = r.get(1)?;
    Ok(ObjectInfo {
        key: r.get(0)?,
        size: size.unsigned_abs(),
        sha256: r.get(2)?,
        content_type: r.get(3)?,
        public: r.get::<_, i64>(4)? != 0,
        modified: r.get(5)?,
    })
}

/// The row of `key` with its blob name.
fn row(conn: &Connection, key: &str) -> rusqlite::Result<Option<(ObjectInfo, String)>> {
    conn.prepare_cached(&format!(
        "SELECT {COLUMNS}, blob FROM objects WHERE key = ?"
    ))?
    .query_row([key], |r| Ok((info_row(r)?, r.get(6)?)))
    .optional()
}

fn usage(conn: &Connection) -> rusqlite::Result<(u64, u64)> {
    conn.prepare_cached("SELECT bytes, objects FROM usage")?
        .query_row([], |r| {
            Ok((
                r.get::<_, i64>(0)?.unsigned_abs(),
                r.get::<_, i64>(1)?.unsigned_abs(),
            ))
        })
}

/// The smallest string greater than every string starting with `prefix`
/// (UTF-8 byte order is code point order); `None` when there is none.
pub fn prefix_end(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let mut next = u32::from(last) + 1;
        if (0xD800..0xE000).contains(&next) {
            next = 0xE000;
        }
        if let Some(c) = char::from_u32(next) {
            chars.push(c);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// The rolled-up prefix `key` belongs to in a listing under `prefix` with
/// `delimiter`: `prefix` plus what follows it up to and including the
/// first delimiter. `None` when the key isn't rolled up.
fn rollup<'k>(key: &'k str, prefix: &str, delimiter: &str) -> Option<&'k str> {
    if delimiter.is_empty() {
        return None;
    }
    let rest = key.strip_prefix(prefix)?;
    let at = rest.find(delimiter)?;
    Some(&key[..prefix.len() + at + delimiter.len()])
}

/// One page of `q` over the rows of `conn` (see [`ListQuery`]).
fn list(conn: &Connection, q: &ListQuery) -> rusqlite::Result<ListPage> {
    let limit = match q.limit {
        0 => MAX_LIST_LIMIT,
        n => n.min(MAX_LIST_LIMIT),
    };
    // Where the scan starts (inclusive), and whether a key equal to it is
    // excluded (`after` itself).
    let mut from = q.prefix.clone();
    let mut exclude: Option<String> = None;
    if let Some(after) = &q.after
        && after.as_str() >= q.prefix.as_str()
    {
        match rollup(after, &q.prefix, &q.delimiter) {
            // `after` is a prefix returned earlier: skip everything under it.
            Some(p) => match prefix_end(p) {
                Some(end) => from = end,
                None => return Ok(ListPage::default()),
            },
            None => {
                from = after.clone();
                exclude = Some(after.clone());
            }
        }
    }
    let mut page = ListPage::default();
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM objects WHERE key >= ? ORDER BY key"
    ))?;
    'scan: loop {
        let mut rows = stmt.query([&from])?;
        while let Some(r) = rows.next()? {
            let info = info_row(r)?;
            if !info.key.starts_with(q.prefix.as_str()) {
                break 'scan;
            }
            if exclude.as_deref() == Some(info.key.as_str()) {
                continue;
            }
            if page.objects.len() + page.prefixes.len() == limit {
                page.next = Some(
                    match (page.objects.last(), page.prefixes.last()) {
                        (Some(o), Some(p)) => o.key.as_str().max(p.as_str()),
                        (Some(o), None) => o.key.as_str(),
                        (None, Some(p)) => p.as_str(),
                        (None, None) => "",
                    }
                    .to_owned(),
                );
                break 'scan;
            }
            if let Some(p) = rollup(&info.key, &q.prefix, &q.delimiter) {
                page.prefixes.push(p.to_owned());
                // Seek past everything under the prefix.
                match prefix_end(p) {
                    Some(end) => {
                        from = end;
                        exclude = None;
                        continue 'scan;
                    }
                    None => break 'scan,
                }
            }
            page.objects.push(info);
        }
        break;
    }
    Ok(page)
}

impl Storage {
    /// Run `f` on the slot's `files.sqlite`. `create`: open (and create) it
    /// on first use; otherwise `Ok(None)` when the slot has no such file.
    fn with_files_db<T>(
        &self,
        site: &str,
        create: bool,
        f: impl FnOnce(&mut Connection) -> Result<T, StorageError>,
    ) -> Result<Option<T>, StorageError> {
        if !create && !self.files_db_exists(site) {
            return Ok(None);
        }
        let dbs = self.dbs(site)?;
        let mut slot = lock(&dbs.files);
        let conn = match slot.as_mut() {
            Some(c) => c,
            None => slot.insert(open_file(&self.data_dir(site), &SCHEMA)?),
        };
        f(conn).map(Some)
    }

    /// Run SQL on the slot's open `files.sqlite` (tests).
    #[cfg(test)]
    pub fn with_files_db_for_tests(
        &self,
        site: &str,
        f: impl FnOnce(&Connection) -> rusqlite::Result<usize>,
    ) {
        self.with_files_db(site, false, |c| Ok(f(c)?))
            .expect("sql")
            .expect("files.sqlite");
    }

    /// True if the slot has a `files.sqlite` (open or on disk), without
    /// creating one.
    pub fn files_db_exists(&self, site: &str) -> bool {
        self.data_dir(site).join(SCHEMA.file).is_file()
    }

    /// One object's metadata.
    pub fn files_head(&self, site: &str, key: &str) -> Result<Option<ObjectInfo>, StorageError> {
        Ok(self.files_row(site, key)?.map(|(info, _)| info))
    }

    /// One object's metadata and the name of its blob.
    pub fn files_row(
        &self,
        site: &str,
        key: &str,
    ) -> Result<Option<(ObjectInfo, String)>, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| Ok(row(conn, key)?))?
            .flatten())
    }

    /// `(bytes, objects)` stored in the slot.
    pub fn files_usage(&self, site: &str) -> Result<(u64, u64), StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| Ok(usage(conn)?))?
            .unwrap_or((0, 0)))
    }

    /// Bytes of replaced and deleted blobs still on disk (`garbage`).
    pub fn files_garbage_bytes(&self, site: &str) -> Result<u64, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| {
                Ok(conn
                    .prepare_cached("SELECT garbage_bytes FROM usage")?
                    .query_row([], |r| r.get::<_, i64>(0))?
                    .unsigned_abs())
            })?
            .unwrap_or(0))
    }

    /// One page of a listing.
    pub fn files_list(&self, site: &str, q: &ListQuery) -> Result<ListPage, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| Ok(list(conn, q)?))?
            .unwrap_or_default())
    }

    /// Store `obj` (its blob is in place) in one `IMMEDIATE` transaction:
    /// check `pre` against the current row, upsert (the trigger moves a
    /// replaced blob to `garbage`), read `usage` back and roll back past a
    /// cap. Whatever refuses the write puts the new blob in `garbage`, so
    /// the sweep removes it.
    pub fn files_commit(
        &self,
        site: &str,
        obj: &NewObject<'_>,
        pre: &Preconditions,
        caps: Caps,
    ) -> Result<ObjectInfo, CommitError> {
        self.with_files_db(site, true, |conn| {
            let tried = commit(conn, obj, pre, caps);
            if tried.is_err() {
                // Outside the rolled-back transaction.
                conn.prepare_cached(
                    "INSERT OR IGNORE INTO garbage (blob, size, since) VALUES (?, ?, ?)",
                )?
                .execute(params![
                    obj.blob,
                    i64::try_from(obj.size).unwrap_or(i64::MAX),
                    now_ms()
                ])?;
            }
            Ok(tried)
        })?
        .ok_or(StorageError::NoSite)?
    }

    /// Change an object's flag or type; its new metadata, or `None` if
    /// there is no such object.
    pub fn files_update(
        &self,
        site: &str,
        key: &str,
        public: Option<bool>,
        content_type: Option<&str>,
    ) -> Result<Option<ObjectInfo>, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| {
                Ok(conn
                    .prepare_cached(&format!(
                        "UPDATE objects SET public = coalesce(?, public), \
                         content_type = coalesce(?, content_type) \
                         WHERE key = ? RETURNING {COLUMNS}"
                    ))?
                    .query_row(params![public.map(i64::from), content_type, key], info_row)
                    .optional()?)
            })?
            .flatten())
    }

    /// Delete an object (its trigger moves the blob to `garbage`); `false`
    /// when there was none.
    pub fn files_delete(&self, site: &str, key: &str) -> Result<bool, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| {
                Ok(conn
                    .prepare_cached("DELETE FROM objects WHERE key = ?")?
                    .execute([key])?
                    > 0)
            })?
            .unwrap_or(false))
    }

    /// Blobs that became garbage before `before` (ms).
    pub fn files_garbage(&self, site: &str, before: i64) -> Result<Vec<String>, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| {
                let mut stmt =
                    conn.prepare_cached("SELECT blob FROM garbage WHERE since < ? ORDER BY since")?;
                let rows = stmt.query_map([before], |r| r.get(0))?;
                Ok(rows.collect::<Result<Vec<String>, _>>()?)
            })?
            .unwrap_or_default())
    }

    /// Forget a garbage blob once it is unlinked.
    pub fn files_forget_garbage(&self, site: &str, blob: &str) -> Result<(), StorageError> {
        self.with_files_db(site, false, |conn| {
            conn.prepare_cached("DELETE FROM garbage WHERE blob = ?")?
                .execute([blob])?;
            Ok(())
        })?;
        Ok(())
    }

    /// Every blob a row of `objects` or `garbage` names.
    pub fn files_blob_names(&self, site: &str) -> Result<HashSet<String>, StorageError> {
        Ok(self
            .with_files_db(site, false, |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT blob FROM objects UNION ALL SELECT blob FROM garbage",
                )?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                Ok(rows.collect::<Result<HashSet<String>, _>>()?)
            })?
            .unwrap_or_default())
    }

    /// Write a consistent copy of the slot's `files.sqlite` to `dest`, which
    /// must not exist yet (`VACUUM INTO`), and return the blobs its objects
    /// name. `None` (nothing written) when the slot has no file. Seeds a
    /// preview from live. The copy has no `garbage`: those blobs are live's
    /// to unlink, and are never linked into the copy's slot.
    pub fn copy_files_to(
        &self,
        site: &str,
        dest: &Path,
    ) -> Result<Option<Vec<String>>, StorageError> {
        let dest_str = dest.to_string_lossy().into_owned();
        let copied = self.with_files_db(site, false, |conn| {
            conn.execute("VACUUM INTO ?1", [dest_str])?;
            Ok(())
        })?;
        if copied.is_none() {
            return Ok(None);
        }
        // The copy's own rows: exactly what it names.
        let copy = Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        copy.execute("DELETE FROM garbage", [])?;
        let mut stmt = copy.prepare("SELECT blob FROM objects")?;
        let blobs = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(Some(blobs))
    }
}

/// Remove the rows of the `files.sqlite` at `path` (a preview being built,
/// not open anywhere) that name `blobs`, and forget those blobs: they
/// couldn't be linked, and a row must never name a missing blob.
pub fn drop_rows_naming(path: &Path, blobs: &[String]) -> Result<usize, StorageError> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn.transaction()?;
    let mut dropped = 0;
    for b in blobs {
        dropped += tx.execute("DELETE FROM objects WHERE blob = ?", [b])?;
        tx.execute("DELETE FROM garbage WHERE blob = ?", [b])?;
    }
    tx.commit()?;
    Ok(dropped)
}

fn commit(
    conn: &mut Connection,
    obj: &NewObject<'_>,
    pre: &Preconditions,
    caps: Caps,
) -> Result<ObjectInfo, CommitError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = row(&tx, obj.key)?;
    if !pre.hold(current.as_ref().map(|(i, _)| i)) {
        return Err(CommitError::Precondition);
    }
    let public = obj
        .public
        .unwrap_or_else(|| current.as_ref().is_some_and(|(i, _)| i.public));
    // Like the flag, an overwrite without a type keeps the stored one.
    let content_type = obj
        .content_type
        .or_else(|| current.as_ref().map(|(i, _)| i.content_type.as_str()))
        .unwrap_or(obj.guessed_type)
        .to_owned();
    let size = i64::try_from(obj.size).unwrap_or(i64::MAX);
    let info = tx
        .prepare_cached(&format!(
            "INSERT INTO objects (key, blob, size, sha256, content_type, public, modified) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(key) DO UPDATE SET blob = excluded.blob, size = excluded.size, \
             sha256 = excluded.sha256, content_type = excluded.content_type, \
             public = excluded.public, modified = excluded.modified \
             RETURNING {COLUMNS}"
        ))?
        .query_row(
            params![
                obj.key,
                obj.blob,
                size,
                obj.sha256,
                content_type,
                i64::from(public),
                now_ms()
            ],
            info_row,
        )?;
    let (bytes, objects) = usage(&tx)?;
    if bytes > caps.bytes {
        return Err(CommitError::Quota(format!(
            "site file storage limit exceeded ({} bytes)",
            caps.bytes
        )));
    }
    // The count cap only stops new keys, so a slot already over a lowered
    // cap can still overwrite.
    if current.is_none() && objects > caps.objects {
        return Err(CommitError::Quota(format!(
            "site file count limit exceeded ({} objects)",
            caps.objects
        )));
    }
    tx.commit()?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::config::KvQuota;
    use crate::events::NoEvents;

    const NO_CAPS: Caps = Caps {
        bytes: u64::MAX,
        objects: u64::MAX,
    };

    fn storage() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("site dir");
        let st = Storage::new(
            dir.path().to_path_buf(),
            KvQuota::UNLIMITED,
            u64::MAX,
            std::sync::Arc::new(NoEvents),
        );
        (dir, st)
    }

    fn obj<'a>(key: &'a str, blob: &'a str, size: u64) -> NewObject<'a> {
        NewObject {
            key,
            blob,
            size,
            sha256: "ab",
            content_type: None,
            guessed_type: "text/plain",
            public: None,
        }
    }

    fn put(st: &Storage, key: &str, blob: &str, size: u64) -> ObjectInfo {
        st.files_commit(
            "s",
            &obj(key, blob, size),
            &Preconditions::default(),
            NO_CAPS,
        )
        .unwrap_or_else(|e| panic!("put {key}: {e:?}"))
    }

    /// (bytes, objects) by summing the rows, and the garbage blobs.
    fn truth(st: &Storage) -> ((u64, u64), BTreeSet<String>) {
        st.with_files_db("s", false, |c| {
            let sums: (i64, i64) = c.query_row(
                "SELECT coalesce(sum(size), 0), count(*) FROM objects",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut stmt = c.prepare("SELECT blob FROM garbage")?;
            let g = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<BTreeSet<String>, _>>()?;
            Ok(((sums.0.unsigned_abs(), sums.1.unsigned_abs()), g))
        })
        .expect("query")
        .expect("file")
    }

    #[test]
    fn reads_of_a_slot_without_a_file_create_nothing() {
        let (dir, st) = storage();
        assert_eq!(st.files_usage("s").expect("usage"), (0, 0));
        assert_eq!(st.files_head("s", "a").expect("head"), None);
        assert!(!st.files_delete("s", "a").expect("delete"));
        assert_eq!(
            st.files_list("s", &ListQuery::default()).expect("list"),
            ListPage::default()
        );
        assert!(!dir.path().join("s/data/files.sqlite").exists());
    }

    #[test]
    fn triggers_keep_usage_equal_to_the_rows_and_collect_garbage() {
        let (_dir, st) = storage();
        put(&st, "a", "b1", 10);
        put(&st, "b", "b2", 5);
        assert_eq!(st.files_usage("s").expect("usage"), (15, 2));
        // Overwrite: the old blob is garbage, usage follows the new size.
        put(&st, "a", "b3", 7);
        let (sums, garbage) = truth(&st);
        assert_eq!(st.files_usage("s").expect("usage"), sums);
        assert_eq!(sums, (12, 2));
        assert_eq!(garbage, BTreeSet::from(["b1".to_owned()]));
        // A metadata change touches neither.
        st.files_update("s", "a", Some(true), Some("image/png"))
            .expect("update")
            .expect("exists");
        assert_eq!(truth(&st).1.len(), 1);
        assert!(st.files_delete("s", "b").expect("delete"));
        let (sums, garbage) = truth(&st);
        assert_eq!(st.files_usage("s").expect("usage"), sums);
        assert_eq!(sums, (7, 1));
        assert_eq!(garbage, BTreeSet::from(["b1".to_owned(), "b2".to_owned()]));
        // Garbage is found by age and forgotten.
        assert_eq!(st.files_garbage("s", 0).expect("old"), Vec::<String>::new());
        let all = st.files_garbage("s", now_ms() + 1).expect("all");
        assert_eq!(all.len(), 2);
        st.files_forget_garbage("s", "b1").expect("forget");
        assert_eq!(
            st.files_blob_names("s").expect("names"),
            HashSet::from(["b3".to_owned(), "b2".to_owned()])
        );
    }

    #[test]
    fn caps_roll_back_and_garbage_the_new_blob() {
        let (_dir, st) = storage();
        let caps = Caps {
            bytes: 10,
            objects: 2,
        };
        let pre = Preconditions::default();
        st.files_commit("s", &obj("a", "b1", 6), &pre, caps)
            .expect("fits");
        match st.files_commit("s", &obj("b", "b2", 5), &pre, caps) {
            Err(CommitError::Quota(m)) => {
                assert_eq!(m, "site file storage limit exceeded (10 bytes)")
            }
            other => panic!("{other:?}"),
        }
        // Replacing "a" with something smaller fits.
        st.files_commit("s", &obj("a", "b3", 4), &pre, caps)
            .expect("replace");
        st.files_commit("s", &obj("b", "b4", 1), &pre, caps)
            .expect("second");
        match st.files_commit("s", &obj("c", "b5", 1), &pre, caps) {
            Err(CommitError::Quota(m)) => {
                assert_eq!(m, "site file count limit exceeded (2 objects)")
            }
            other => panic!("{other:?}"),
        }
        let (sums, garbage) = truth(&st);
        assert_eq!(sums, (5, 2));
        assert_eq!(st.files_usage("s").expect("usage"), sums);
        // The refused blobs and the replaced one.
        assert_eq!(
            garbage,
            BTreeSet::from(["b1".into(), "b2".into(), "b5".into()])
        );
        assert_eq!(st.files_head("s", "c").expect("head"), None);
    }

    #[test]
    fn preconditions() {
        let (_dir, st) = storage();
        let pre = |im: Option<&str>, inm: Option<&str>| Preconditions {
            if_match: im.map(str::to_owned),
            if_none_match: inm.map(str::to_owned),
        };
        let attempt = |key: &str, blob: &str, p: Preconditions| {
            st.files_commit("s", &obj(key, blob, 1), &p, NO_CAPS)
        };
        assert!(matches!(
            attempt("a", "x0", pre(Some("*"), None)),
            Err(CommitError::Precondition)
        ));
        attempt("a", "x1", pre(None, Some("*"))).expect("new key");
        assert!(matches!(
            attempt("a", "x2", pre(None, Some("*"))),
            Err(CommitError::Precondition)
        ));
        attempt("a", "x3", pre(Some("\"ab\""), None)).expect("matches");
        attempt("a", "x4", pre(Some("ab"), None)).expect("bare hex matches");
        assert!(matches!(
            attempt("a", "x5", pre(Some("W/\"ab\""), None)),
            Err(CommitError::Precondition)
        ));
        assert!(matches!(
            attempt("a", "x6", pre(None, Some("\"zz\", W/\"ab\""))),
            Err(CommitError::Precondition)
        ));
        attempt("a", "x7", pre(Some("\"zz\", \"ab\""), Some("\"zz\""))).expect("list");
    }

    #[test]
    fn public_flag_defaults_to_the_existing_one() {
        let (_dir, st) = storage();
        assert!(!put(&st, "a", "b1", 1).public);
        let mut o = obj("a", "b2", 1);
        o.public = Some(true);
        let pre = Preconditions::default();
        assert!(st.files_commit("s", &o, &pre, NO_CAPS).expect("put").public);
        assert!(put(&st, "a", "b3", 1).public, "kept");
    }

    #[test]
    fn prefix_ends() {
        assert_eq!(prefix_end("a/").as_deref(), Some("a0"));
        assert_eq!(prefix_end("ab").as_deref(), Some("ac"));
        assert_eq!(prefix_end("a\u{D7FF}").as_deref(), Some("a\u{E000}"));
        assert_eq!(prefix_end("a\u{10FFFF}").as_deref(), Some("b"));
        assert_eq!(prefix_end("\u{10FFFF}"), None);
        assert_eq!(prefix_end(""), None);
    }

    /// The listing as defined, computed naively over every key.
    fn reference(keys: &BTreeSet<String>, q: &ListQuery) -> (Vec<String>, Vec<String>) {
        let mut objects = Vec::new();
        let mut prefixes: Vec<String> = Vec::new();
        for k in keys.iter().filter(|k| k.starts_with(q.prefix.as_str())) {
            match rollup(k, &q.prefix, &q.delimiter) {
                Some(p) => {
                    if prefixes.last().map(String::as_str) != Some(p) {
                        prefixes.push(p.to_owned());
                    }
                }
                None => objects.push(k.clone()),
            }
        }
        (objects, prefixes)
    }

    #[test]
    fn listing_matches_a_brute_force_reference() {
        let (_dir, st) = storage();
        let keys: BTreeSet<String> = [
            "a",
            "a/",
            "a//",
            "a//b",
            "a/b",
            "a/b/c",
            "a/b/d",
            "a/b0",
            "a/b/",
            "a.",
            "a0",
            "a/..",
            "a/../b",
            "a/./c",
            "b",
            "b/c",
            "photos/2026/x.jpg",
            "photos/2026/y.jpg",
            "photos/2027/z.jpg",
            "photos/readme",
            "photos.txt",
            "photos0",
            "é",
            "é/x",
            "éa",
            "z\u{10FFFF}",
            "z\u{10FFFF}/a",
            "日本/写真",
            "日本/写真/1",
            "日本語",
            "-",
            "--/x",
            "+plus",
            " space",
            "%25",
            "a/b/c/d/e",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        for (i, k) in keys.iter().enumerate() {
            put(&st, k, &format!("blob{i}"), 1);
        }
        let prefixes = [
            "", "a", "a/", "a//", "a/b", "photos/", "é", "日本/", "z", "nothing", "-",
        ];
        let delimiters = ["", "/", "//", "b", "é", "/2"];
        for prefix in prefixes {
            for delimiter in delimiters {
                for limit in [1, 2, 3, 1000] {
                    let mut q = ListQuery {
                        prefix: prefix.into(),
                        delimiter: delimiter.into(),
                        after: None,
                        limit,
                    };
                    let (mut objects, mut rolled) = (Vec::new(), Vec::new());
                    for _ in 0..100 {
                        let page = st.files_list("s", &q).expect("list");
                        assert!(page.objects.len() + page.prefixes.len() <= limit);
                        objects.extend(page.objects.into_iter().map(|o| o.key));
                        rolled.extend(page.prefixes);
                        match page.next {
                            Some(n) => q.after = Some(n),
                            None => break,
                        }
                    }
                    let want = reference(&keys, &q);
                    assert_eq!(
                        (objects, rolled),
                        want,
                        "prefix {prefix:?} delimiter {delimiter:?} limit {limit}"
                    );
                }
            }
        }
        // `after` before the prefix is the prefix's start; after its end, nothing.
        let q = |after: &str| ListQuery {
            prefix: "a/b".into(),
            delimiter: String::new(),
            after: Some(after.into()),
            limit: 0,
        };
        assert_eq!(st.files_list("s", &q("a")).expect("list").objects.len(), 6);
        assert!(
            st.files_list("s", &q("zz"))
                .expect("list")
                .objects
                .is_empty()
        );
    }

    #[test]
    fn copies_name_their_blobs() {
        let (dir, st) = storage();
        let dest = dir.path().join("copy.sqlite");
        assert_eq!(st.copy_files_to("s", &dest).expect("copy"), None);
        assert!(!dest.exists());
        put(&st, "a", "b1", 1);
        put(&st, "a", "b2", 1);
        put(&st, "c", "b3", 1);
        let mut blobs = st.copy_files_to("s", &dest).expect("copy").expect("some");
        blobs.sort();
        assert_eq!(blobs, ["b2", "b3"]);
        // Live's garbage (b1) stays live's: the copy neither names nor counts it.
        let copy = Connection::open(&dest).expect("open copy");
        let (n, g): (i64, i64) = copy
            .query_row(
                "SELECT (SELECT count(*) FROM garbage), garbage_bytes FROM usage",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("garbage");
        assert_eq!((n, g), (0, 0));
        drop(copy);
        // Rows naming blobs that couldn't be linked go, with their usage.
        assert_eq!(
            drop_rows_naming(&dest, &["b3".to_owned()]).expect("drop"),
            1
        );
        let copy = Connection::open(&dest).expect("open copy");
        let left: (i64, i64, i64) = copy
            .query_row("SELECT bytes, objects, garbage_bytes FROM usage", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .expect("usage");
        assert_eq!(left, (1, 1, 0));
    }

    #[test]
    fn garbage_bytes_follow_the_garbage_rows() {
        let (_dir, st) = storage();
        put(&st, "a", "b1", 10);
        assert_eq!(st.files_garbage_bytes("s").expect("g"), 0);
        put(&st, "a", "b2", 4); // b1 (10) is garbage
        assert!(st.files_delete("s", "a").expect("delete")); // b2 (4) too
        assert_eq!(st.files_garbage_bytes("s").expect("g"), 14);
        // A refused write's own blob counts until it is swept.
        let caps = Caps {
            bytes: 1,
            objects: u64::MAX,
        };
        assert!(
            st.files_commit("s", &obj("x", "b3", 5), &Preconditions::default(), caps)
                .is_err()
        );
        assert_eq!(st.files_garbage_bytes("s").expect("g"), 19);
        st.files_forget_garbage("s", "b1").expect("forget");
        assert_eq!(st.files_garbage_bytes("s").expect("g"), 9);
    }

    #[test]
    fn an_overwrite_without_a_type_keeps_the_stored_one() {
        let (_dir, st) = storage();
        let mut o = obj("a", "b1", 1);
        o.content_type = Some("image/webp");
        let first = st
            .files_commit("s", &o, &Preconditions::default(), NO_CAPS)
            .expect("put");
        assert_eq!(first.content_type, "image/webp");
        // No type given: kept, not replaced by the guess.
        assert_eq!(put(&st, "a", "b2", 1).content_type, "image/webp");
        // A new key without one gets the guess.
        assert_eq!(put(&st, "n", "b3", 1).content_type, "text/plain");
        let mut o = obj("a", "b4", 1);
        o.content_type = Some("text/csv");
        let given = st
            .files_commit("s", &o, &Preconditions::default(), NO_CAPS)
            .expect("put");
        assert_eq!(given.content_type, "text/csv");
    }
}
