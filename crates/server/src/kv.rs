//! Per-site SQLite storage (`src/kv.ts`): the `kv`, `logs` and `meta` tables in
//! `sites/<site>/data/db.sqlite`, one cached connection per site.
//!
//! [`Storage`] is the one entry point for every consumer: the `/__kv` route
//! ([`crate::kv_route`]), the management API (deploy-key hashes, `deployed_at`),
//! the identity module (`/__me/kv`, phase 4) and the sandbox host functions
//! (`ctx.kv`, logs; phase 6). All methods are synchronous and short (one
//! indexed statement or one small transaction); async callers run them on the
//! blocking pool. Values are opaque text: callers store JSON.
//!
//! On-disk compatibility with databases written by the Bun server is exact:
//! same DDL text, same lazy `class` column migration, same `kv_bytes` /
//! `kv_rows` counters seeded once and maintained in the same transaction as
//! each write, same numeric formatting of the counters.
//!
//! Visibility classes gate client access at the `/__kv` boundary and the event
//! fan-out; backend callers see everything:
//! - `private`: backend only; never returned over `/__kv`, never broadcast.
//! - `readonly`: clients may read and subscribe; only the backend writes.
//! - `readwrite`: clients may read and write (the default).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::KvQuota;
use crate::events::{KvChange, LogEntry, StorageEvents};
use crate::sites;

/// Meta key holding the last file-write time (epoch ms as a decimal string).
pub const DEPLOYED_AT_META: &str = "deployed_at";
/// Meta key holding the hex SHA-256 of the site's deploy key.
pub const DEPLOY_KEY_META: &str = "deploy_key_hash";

/// Running-total meta keys kept in step with the kv table by every write, so
/// quota checks never scan it.
const BYTES_COUNTER: &str = "kv_bytes";
const ROWS_COUNTER: &str = "kv_rows";
/// Keep the most recent N log rows per site.
const LOG_RETENTION: i64 = 1000;

// The DDL, byte for byte as `ensureDb` issues it: `sqlite_master.sql` keeps the
// statement text, so a database created by either server reads the same.
const CREATE_KV: &str = "CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL, class TEXT NOT NULL DEFAULT 'readwrite');";
const ADD_CLASS: &str = "ALTER TABLE kv ADD COLUMN class TEXT NOT NULL DEFAULT 'readwrite';";
const CREATE_LOGS: &str = "CREATE TABLE IF NOT EXISTS logs (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, source TEXT NOT NULL, level TEXT NOT NULL, message TEXT NOT NULL);";
const CREATE_META: &str =
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

/// A key's visibility class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvClass {
    Private,
    Readonly,
    Readwrite,
}

impl KvClass {
    pub fn as_str(self) -> &'static str {
        match self {
            KvClass::Private => "private",
            KvClass::Readonly => "readonly",
            KvClass::Readwrite => "readwrite",
        }
    }

    /// Validate a class name from user code (`kvSetClass`): anything but the
    /// three names, including `""`, is `invalid kv class: <name>`.
    pub fn parse(name: &str) -> Result<KvClass, KvError> {
        match name {
            "private" => Ok(KvClass::Private),
            "readonly" => Ok(KvClass::Readonly),
            "readwrite" => Ok(KvClass::Readwrite),
            other => Err(KvError::InvalidClass(other.to_owned())),
        }
    }

    /// `kvSet`'s optional class argument: absent or `""` means "keep the
    /// existing class" (the TS tests `cls &&`), anything else must be valid.
    pub fn parse_optional(name: Option<&str>) -> Result<Option<KvClass>, KvError> {
        match name {
            None | Some("") => Ok(None),
            Some(n) => KvClass::parse(n).map(Some),
        }
    }

    /// A stored `class` column. The TS casts it unchecked, so an unknown value
    /// is neither private nor readonly: it behaves as readwrite.
    fn from_column(s: &str) -> KvClass {
        KvClass::parse(s).unwrap_or(KvClass::Readwrite)
    }
}

#[derive(Debug)]
pub enum KvError {
    /// A write would exceed a per-site quota (`KvQuotaError`); the message is
    /// what server code sees, e.g. `site storage limit exceeded (1000 bytes)`.
    Quota(String),
    /// `invalid kv class: <name>`.
    InvalidClass(String),
    /// A value that isn't a JSON text.
    NotJson,
    /// The site directory doesn't exist (the database is never created
    /// outside an existing site).
    NoSite,
    Db(rusqlite::Error),
    Io(io::Error),
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KvError::Quota(msg) => f.write_str(msg),
            KvError::InvalidClass(name) => write!(f, "invalid kv class: {name}"),
            KvError::NotJson => f.write_str("kv value must be JSON"),
            KvError::NoSite => f.write_str("site directory does not exist"),
            KvError::Db(e) => write!(f, "sqlite: {e}"),
            KvError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for KvError {}

impl From<rusqlite::Error> for KvError {
    fn from(e: rusqlite::Error) -> Self {
        KvError::Db(e)
    }
}

impl From<io::Error> for KvError {
    fn from(e: io::Error) -> Self {
        KvError::Io(e)
    }
}

type Db = Arc<Mutex<Connection>>;

/// The per-site databases. Cheap to clone (shared handle).
#[derive(Clone)]
pub struct Storage {
    inner: Arc<Inner>,
}

struct Inner {
    sites_dir: PathBuf,
    quota: KvQuota,
    events: Arc<dyn StorageEvents>,
    /// Open connections, one per site key.
    dbs: Mutex<HashMap<String, Db>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding a connection can't leave SQLite inconsistent (an
    // open transaction rolls back on drop), so poisoning is ignored.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Storage {
    pub fn new(sites_dir: PathBuf, quota: KvQuota, events: Arc<dyn StorageEvents>) -> Storage {
        Storage {
            inner: Arc::new(Inner {
                sites_dir,
                quota,
                events,
                dbs: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn db_path(&self, site: &str) -> PathBuf {
        sites::site_dir(&self.inner.sites_dir, site)
            .join("data")
            .join("db.sqlite")
    }

    /// `ensureDb`: the site's cached connection, opening (and creating /
    /// migrating) the database on first use.
    ///
    /// Unlike the TS, which `mkdir -p`s `<site>/data`, only `data/` is created:
    /// the site directory must already exist. Every caller checks that first
    /// anyway, and it stops a request racing a site deletion from resurrecting
    /// the directory.
    fn db(&self, site: &str) -> Result<Db, KvError> {
        let mut dbs = lock(&self.inner.dbs);
        if let Some(db) = dbs.get(site) {
            return Ok(Arc::clone(db));
        }
        let path = self.db_path(site);
        let conn = open_db(&path)?;
        let db = Arc::new(Mutex::new(conn));
        dbs.insert(site.to_owned(), Arc::clone(&db));
        Ok(db)
    }

    /// Run `f` on the site's connection, holding its lock.
    fn with<T>(
        &self,
        site: &str,
        f: impl FnOnce(&mut Connection) -> Result<T, KvError>,
    ) -> Result<T, KvError> {
        let db = self.db(site)?;
        let mut conn = lock(&db);
        f(&mut conn)
    }

    /// Provision the site's database (site creation).
    pub fn ensure_db(&self, site: &str) -> Result<(), KvError> {
        self.db(site).map(|_| ())
    }

    /// `closeDb`: close and forget the site's connection (site deletion), so the
    /// files can be removed and a recreated site of the same name starts fresh.
    pub fn close_db(&self, site: &str) {
        let db = lock(&self.inner.dbs).remove(site);
        // Dropping the last handle closes it; a handle still borrowed by an
        // in-flight call closes when that call finishes.
        drop(db);
    }

    // --- meta (backend-only) -------------------------------------------------

    /// `metaGet`: backend-only value for `key`.
    pub fn meta_get(&self, site: &str, key: &str) -> Result<Option<String>, KvError> {
        self.with(site, |conn| meta_get(conn, key))
    }

    /// `metaGet`, but without creating a database for a site that has none:
    /// `None` when `data/db.sqlite` doesn't exist. Used by read-only views
    /// (the apex page), which the TS lets create a database in every site dir.
    pub fn meta_get_if_exists(&self, site: &str, key: &str) -> Result<Option<String>, KvError> {
        let cached = lock(&self.inner.dbs).contains_key(site);
        if !cached && !self.db_path(site).is_file() {
            return Ok(None);
        }
        self.meta_get(site, key)
    }

    /// `metaSet`: store a backend-only value (never broadcast).
    pub fn meta_set(&self, site: &str, key: &str, value: &str) -> Result<(), KvError> {
        self.with(site, |conn| meta_set(conn, key, value))
    }

    // --- kv ------------------------------------------------------------------

    /// `kvClass`: the key's class; `Readwrite` if the key doesn't exist.
    pub fn kv_class(&self, site: &str, key: &str) -> Result<KvClass, KvError> {
        self.with(site, |conn| class_of(conn, key))
    }

    /// `kvGet`: the stored text, or `None`.
    pub fn kv_get(&self, site: &str, key: &str) -> Result<Option<String>, KvError> {
        self.with(site, |conn| {
            Ok(conn
                .prepare_cached("SELECT value FROM kv WHERE key = ?")?
                .query_row([key], |r| Ok(text_of(r.get_ref(0)?)))
                .optional()?)
        })
    }

    /// Store `value` (a JSON text, kept byte for byte) under `key` and notify
    /// subscribers (unless the key is private). `cls: Some(_)` (re)classifies
    /// the key; `None` keeps an existing key's class (new keys are readwrite).
    /// Fails with [`KvError::NotJson`] for a value that isn't JSON and with
    /// [`KvError::Quota`] when the write would exceed a site quota; the check
    /// and the write happen under one lock, so concurrent writers can't
    /// overshoot it together.
    pub fn kv_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
        cls: Option<KvClass>,
    ) -> Result<(), KvError> {
        if serde_json::from_str::<serde::de::IgnoredAny>(value).is_err() {
            return Err(KvError::NotJson);
        }
        self.with(site, |conn| {
            let (proj_bytes, proj_rows) = enforce_quota(conn, &self.inner.quota, key, value)?;
            let tx = conn.transaction()?;
            match cls {
                Some(c) => tx.execute(
                    "INSERT INTO kv (key, value, updated_at, class) VALUES (?, ?, ?, ?) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at, class = excluded.class",
                    params![key, value, now_ms(), c.as_str()],
                )?,
                // A new row defaults to readwrite; ON CONFLICT leaves an
                // existing row's class alone.
                None => tx.execute(
                    "INSERT INTO kv (key, value, updated_at) VALUES (?, ?, ?) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    params![key, value, now_ms()],
                )?,
            };
            meta_set(&tx, BYTES_COUNTER, &proj_bytes.to_string())?;
            meta_set(&tx, ROWS_COUNTER, &proj_rows.to_string())?;
            tx.commit()?;

            let class = match cls {
                Some(c) => c,
                None => class_of(conn, key)?,
            };
            if class != KvClass::Private {
                self.inner
                    .events
                    .kv_changed(site, KvChange::Set { key, value });
            }
            Ok(())
        })
    }

    /// `kvSetClass`: reclassify an existing key (no-op if absent, no event).
    pub fn kv_set_class(&self, site: &str, key: &str, cls: KvClass) -> Result<(), KvError> {
        self.with(site, |conn| {
            conn.prepare_cached("UPDATE kv SET class = ? WHERE key = ?")?
                .execute(params![cls.as_str(), key])?;
            Ok(())
        })
    }

    /// Delete `key` and notify subscribers, unless it was private or absent.
    pub fn kv_remove(&self, site: &str, key: &str) -> Result<(), KvError> {
        self.with(site, |conn| {
            let was_private = class_of(conn, key)? == KvClass::Private;
            let vlen = stored_len(conn, key)?;
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM kv WHERE key = ?", [key])?;
            if let Some(vlen) = vlen {
                let freed = key.len() as u64 + vlen;
                let bytes = counter_get(&tx, BYTES_COUNTER)?.saturating_sub(freed);
                let rows = counter_get(&tx, ROWS_COUNTER)?.saturating_sub(1);
                meta_set(&tx, BYTES_COUNTER, &bytes.to_string())?;
                meta_set(&tx, ROWS_COUNTER, &rows.to_string())?;
            }
            tx.commit()?;
            if vlen.is_some() && !was_private {
                self.inner.events.kv_changed(site, KvChange::Delete { key });
            }
            Ok(())
        })
    }

    /// `kvKeys`: every key, sorted (binary collation). Includes private keys:
    /// backend use only.
    pub fn kv_keys(&self, site: &str) -> Result<Vec<String>, KvError> {
        self.with(site, |conn| keys(conn, "SELECT key FROM kv ORDER BY key"))
    }

    /// `kvVisibleKeys`: client-visible keys (no private, no `user:*`), sorted.
    /// (`NOT LIKE` is ASCII-case-insensitive, so `USER:x` is unlisted too.)
    pub fn kv_visible_keys(&self, site: &str) -> Result<Vec<String>, KvError> {
        self.with(site, |conn| {
            keys(
                conn,
                "SELECT key FROM kv WHERE class != 'private' AND key NOT LIKE 'user:%' ORDER BY key",
            )
        })
    }

    // --- logs ----------------------------------------------------------------

    /// `appendLog`: persist a line from server/cron code, trim the table to the
    /// retention window, and notify subscribers.
    pub fn append_log(
        &self,
        site: &str,
        source: &str,
        level: &str,
        message: &str,
    ) -> Result<(), KvError> {
        self.with(site, |conn| {
            let ts = now_ms();
            conn.prepare_cached(
                "INSERT INTO logs (ts, source, level, message) VALUES (?, ?, ?, ?)",
            )?
            .execute(params![ts, source, level, message])?;
            conn.prepare_cached("DELETE FROM logs WHERE id <= (SELECT MAX(id) FROM logs) - ?")?
                .execute([LOG_RETENTION])?;
            self.inner.events.log_appended(
                site,
                &LogEntry {
                    ts,
                    source: source.to_owned(),
                    level: level.to_owned(),
                    message: message.to_owned(),
                },
            );
            Ok(())
        })
    }
}

/// Open (creating if needed) and migrate one database: the body of `ensureDb`.
fn open_db(path: &Path) -> Result<Connection, KvError> {
    if let Some(data_dir) = path.parent() {
        match std::fs::create_dir(data_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(KvError::NoSite),
            Err(e) => return Err(e.into()),
        }
    }
    let conn = Connection::open(path)?;
    // Concurrent readers; persists in the file header.
    conn.query_row("PRAGMA journal_mode = WAL;", [], |_| Ok(()))?;
    conn.execute_batch(CREATE_KV)?;
    // Tables from before visibility classes: add the column, every existing
    // row becoming readwrite (the old behaviour).
    let has_class = {
        let mut stmt = conn.prepare("PRAGMA table_info(kv)")?;
        let names = stmt.query_map([], |r| r.get::<_, String>("name"))?;
        let mut found = false;
        for n in names {
            found |= n? == "class";
        }
        found
    };
    if !has_class {
        conn.execute_batch(ADD_CLASS)?;
    }
    conn.execute_batch(CREATE_LOGS)?;
    conn.execute_batch(CREATE_META)?;
    // Seed the quota counters once (absent on fresh databases and on ones from
    // before quotas) from the existing rows; byte lengths are UTF-8.
    let seeded = conn
        .query_row("SELECT 1 FROM meta WHERE key = ?", [BYTES_COUNTER], |_| {
            Ok(())
        })
        .optional()?
        .is_some();
    if !seeded {
        let (rows, bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*) AS rows, \
             COALESCE(SUM(LENGTH(CAST(key AS BLOB)) + LENGTH(CAST(value AS BLOB))), 0) AS bytes FROM kv",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?, ?)",
            params![BYTES_COUNTER, bytes.to_string()],
        )?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?, ?)",
            params![ROWS_COUNTER, rows.to_string()],
        )?;
    }
    Ok(conn)
}

fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>, KvError> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?")?
        .query_row([key], |r| Ok(text_of(r.get_ref(0)?)))
        .optional()?)
}

fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<(), KvError> {
    conn.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute([key, value])?;
    Ok(())
}

/// A numeric meta counter, 0 when absent or not a non-negative integer.
fn counter_get(conn: &Connection, key: &str) -> Result<u64, KvError> {
    Ok(meta_get(conn, key)?
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(0))
}

fn class_of(conn: &Connection, key: &str) -> Result<KvClass, KvError> {
    let class = conn
        .prepare_cached("SELECT class FROM kv WHERE key = ?")?
        .query_row([key], |r| Ok(text_of(r.get_ref(0)?)))
        .optional()?;
    Ok(class.map_or(KvClass::Readwrite, |c| KvClass::from_column(&c)))
}

/// UTF-8 byte length of the stored value, or `None` if the key is absent.
fn stored_len(conn: &Connection, key: &str) -> Result<Option<u64>, KvError> {
    let len = conn
        .prepare_cached("SELECT LENGTH(CAST(value AS BLOB)) AS vlen FROM kv WHERE key = ?")?
        .query_row([key], |r| r.get::<_, Option<i64>>(0))
        .optional()?;
    // The column is NOT NULL; a NULL length would count as 0.
    Ok(len.map(|l| l.map_or(0, |n| n.unsigned_abs())))
}

fn keys(conn: &Connection, sql: &str) -> Result<Vec<String>, KvError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |r| Ok(text_of(r.get_ref(0)?)))?;
    let mut out = Vec::new();
    for k in rows {
        out.push(k?);
    }
    Ok(out)
}

/// A TEXT column as a string. The columns are TEXT-affinity, so anything else
/// only appears in hand-edited databases; it is rendered rather than failing.
fn text_of(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Null => "null".to_owned(),
    }
}

/// `enforceQuota`: fail if writing (key, value) would push the site past a cap,
/// else the projected byte / row totals to persist.
fn enforce_quota(
    conn: &Connection,
    q: &KvQuota,
    key: &str,
    value: &str,
) -> Result<(u64, u64), KvError> {
    let old = stored_len(conn, key)?;
    let is_new = old.is_none();
    let old_size = old.map_or(0, |vlen| key.len() as u64 + vlen);
    let new_size = (key.len() + value.len()) as u64;

    let proj_bytes = (counter_get(conn, BYTES_COUNTER)? + new_size).saturating_sub(old_size);
    let proj_rows = counter_get(conn, ROWS_COUNTER)? + u64::from(is_new);

    if proj_bytes > q.bytes {
        return Err(KvError::Quota(format!(
            "site storage limit exceeded ({} bytes)",
            q.bytes
        )));
    }
    if is_new && proj_rows > q.rows {
        return Err(KvError::Quota(format!(
            "site key limit exceeded ({} keys)",
            q.rows
        )));
    }
    // Per-user cap on the reserved user:<id>:* namespace (only new keys grow it).
    if is_new && let Some(prefix) = user_prefix(key) {
        let pattern = format!("{}%", escape_like(prefix));
        let n: i64 = conn
            .prepare_cached("SELECT COUNT(*) AS n FROM kv WHERE key LIKE ? ESCAPE '\\'")?
            .query_row([pattern], |r| r.get(0))?;
        if n.unsigned_abs() >= q.user_keys {
            return Err(KvError::Quota(format!(
                "per-user key limit exceeded ({} keys)",
                q.user_keys
            )));
        }
    }
    Ok((proj_bytes, proj_rows))
}

/// `/^(user:[^:]+:)/`: the `user:<id>:` prefix of a per-user key.
fn user_prefix(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("user:")?;
    let colon = rest.find(':')?;
    (colon > 0).then(|| &key[..5 + colon + 1])
}

/// Escape LIKE metacharacters (`%`, `_`, and the `\` escape itself).
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_prefixes() {
        assert_eq!(user_prefix("user:abc:k"), Some("user:abc:"));
        assert_eq!(user_prefix("user:abc:k:more"), Some("user:abc:"));
        assert_eq!(user_prefix("user::k"), None);
        assert_eq!(user_prefix("user:abc"), None);
        assert_eq!(user_prefix("users:abc:k"), None);
        assert_eq!(escape_like("user:a%_\\b:"), "user:a\\%\\_\\\\b:");
    }

    #[test]
    fn classes() {
        assert_eq!(KvClass::parse("private").ok(), Some(KvClass::Private));
        assert_eq!(
            KvClass::parse("secret").map_err(|e| e.to_string()),
            Err("invalid kv class: secret".to_owned())
        );
        assert_eq!(
            KvClass::parse("").map_err(|e| e.to_string()),
            Err("invalid kv class: ".to_owned())
        );
        assert_eq!(KvClass::parse_optional(Some("")).ok(), Some(None));
        assert_eq!(KvClass::parse_optional(None).ok(), Some(None));
        assert!(KvClass::parse_optional(Some("nope")).is_err());
        assert_eq!(KvClass::from_column("weird"), KvClass::Readwrite);
    }
}
