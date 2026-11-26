//! Per-site SQLite storage. Each site has two database files under
//! `sites/<site>/data/`, split by owner:
//!
//! | File | Tables | Module |
//! | --- | --- | --- |
//! | `site.sqlite` | `meta` (deploy-key hash, custom domains, `deployed_at`), `logs` | [`site_db`] |
//! | `kv.sqlite` | `kv`, `usage` (the quota counters) | [`kv_db`] |
//!
//! No operation spans the two files: every write is one statement or one
//! transaction inside a single file. Each file has its own connection and
//! lock, so log appends never wait behind KV writes. `docs/storage.md`
//! describes the layout, the pragmas and where `app.sqlite` (`ctx.sql`) fits.
//!
//! [`Storage`] is the one entry point for every consumer: the `/__kv` route
//! ([`crate::kv_route`]), the management API (deploy-key hashes,
//! `deployed_at`), custom domains, the identity module (`/__me/kv`) and the
//! sandbox host functions (`ctx.kv`, logs). All methods are synchronous and
//! short (one indexed statement or one small transaction); async callers run
//! them on the blocking pool.
//!
//! Every file is stamped with an `application_id` naming its role and a
//! `user_version` schema version. A new (empty) file gets the current schema;
//! a file with another role or version is refused with
//! [`StorageError::Schema`] rather than read.

mod kv_db;
mod site_db;

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::config::KvQuota;
use crate::events::StorageEvents;
use crate::sites;

pub use kv_db::{ClientWrite, KvClass};
pub use site_db::{DEPLOY_KEY_META, DEPLOYED_AT_META, PREVIEW_DEPLOYED_AT_META};

/// The directory holding a site's database files.
pub const DATA_DIR: &str = "data";
/// The KV database's file name inside [`DATA_DIR`].
pub const KV_FILE: &str = kv_db::SCHEMA.file;

/// How long a statement waits for a lock held by another connection (an
/// operator's `sqlite3` shell or backup) before failing with `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum StorageError {
    /// A write would exceed a per-site quota; the message is
    /// what server code sees, e.g. `site storage limit exceeded (1000 bytes)`.
    Quota(String),
    /// `invalid kv class: <name>`.
    InvalidClass(String),
    /// A value that isn't a JSON text.
    NotJson,
    /// The site directory doesn't exist (databases are never created
    /// outside an existing site).
    NoSite,
    /// A database file this server can't use: another file's role, or a
    /// schema version it doesn't know.
    Schema {
        path: PathBuf,
        problem: String,
    },
    Db(rusqlite::Error),
    Io(io::Error),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Quota(msg) => f.write_str(msg),
            StorageError::InvalidClass(name) => write!(f, "invalid kv class: {name}"),
            StorageError::NotJson => f.write_str("kv value must be JSON"),
            StorageError::NoSite => f.write_str("site directory does not exist"),
            StorageError::Schema { path, problem } => write!(f, "{}: {problem}", path.display()),
            StorageError::Db(e) => write!(f, "sqlite: {e}"),
            StorageError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<rusqlite::Error> for StorageError {
    fn from(e: rusqlite::Error) -> Self {
        StorageError::Db(e)
    }
}

impl From<io::Error> for StorageError {
    fn from(e: io::Error) -> Self {
        StorageError::Io(e)
    }
}

/// What a database file is and how it is opened.
struct Schema {
    /// File name inside the site's `data/` directory.
    file: &'static str,
    /// Stamped into the file header; identifies the file's role.
    application_id: i32,
    /// `user_version` of the schema below.
    version: i32,
    /// The schema, applied once to a new file.
    ddl: &'static str,
    /// `PRAGMA synchronous` for the connection (see `docs/storage.md`).
    synchronous: &'static str,
}

/// One site's open connections. Each has its own lock.
struct SiteDbs {
    site: Mutex<Connection>,
    kv: Mutex<Connection>,
}

/// The per-site databases. Cheap to clone (shared handle).
#[derive(Clone)]
pub struct Storage {
    inner: Arc<Inner>,
}

struct Inner {
    sites_dir: PathBuf,
    quota: KvQuota,
    events: Arc<dyn StorageEvents>,
    /// Open connections, by site key.
    open: Mutex<HashMap<String, Arc<SiteDbs>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding a connection can't leave SQLite inconsistent (an
    // open transaction rolls back on drop), so poisoning is ignored.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Milliseconds since the Unix epoch.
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
                open: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn data_dir(&self, site: &str) -> PathBuf {
        sites::site_dir(&self.inner.sites_dir, site).join(DATA_DIR)
    }

    /// The site's connections, opening (and creating) both files on first
    /// use.
    ///
    /// Only `data/` is created: the site directory must already exist, so a
    /// request racing a site deletion can't resurrect the directory.
    fn dbs(&self, site: &str) -> Result<Arc<SiteDbs>, StorageError> {
        let mut open = lock(&self.inner.open);
        if let Some(dbs) = open.get(site) {
            return Ok(Arc::clone(dbs));
        }
        let dir = self.data_dir(site);
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(StorageError::NoSite),
            Err(e) => return Err(e.into()),
        }
        let dbs = Arc::new(SiteDbs {
            site: Mutex::new(open_file(&dir, &site_db::SCHEMA)?),
            kv: Mutex::new(open_file(&dir, &kv_db::SCHEMA)?),
        });
        open.insert(site.to_owned(), Arc::clone(&dbs));
        Ok(dbs)
    }

    /// Run `f` on the site's `site.sqlite` connection, holding its lock.
    fn with_site_db<T>(
        &self,
        site: &str,
        f: impl FnOnce(&mut Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let dbs = self.dbs(site)?;
        let mut conn = lock(&dbs.site);
        f(&mut conn)
    }

    /// Run `f` on the site's `kv.sqlite` connection, holding its lock.
    fn with_kv_db<T>(
        &self,
        site: &str,
        f: impl FnOnce(&mut Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let dbs = self.dbs(site)?;
        let mut conn = lock(&dbs.kv);
        f(&mut conn)
    }

    /// Create the site's database files (site creation).
    pub fn open_site(&self, site: &str) -> Result<(), StorageError> {
        self.dbs(site).map(|_| ())
    }

    /// Close and forget the site's connections (site deletion), so the
    /// files can be removed and a recreated site of the same name starts fresh.
    pub fn close_site(&self, site: &str) {
        let dbs = lock(&self.inner.open).remove(site);
        // Dropping the last handle closes the connections; a handle still
        // borrowed by an in-flight call closes when that call finishes.
        drop(dbs);
    }

    /// Write a consistent copy of the site's `kv.sqlite` (KV and quota usage)
    /// to `dest`, which must not exist yet (`VACUUM INTO`). Seeds a preview
    /// from live.
    pub fn copy_kv_to(&self, site: &str, dest: &Path) -> Result<(), StorageError> {
        let dest = dest.to_string_lossy().into_owned();
        self.with_kv_db(site, |conn| {
            conn.execute("VACUUM INTO ?1", [dest])?;
            Ok(())
        })
    }

    /// True if the site's `site.sqlite` exists, without creating anything.
    fn site_db_exists(&self, site: &str) -> bool {
        lock(&self.inner.open).contains_key(site)
            || self.data_dir(site).join(site_db::SCHEMA.file).is_file()
    }
}

/// Open one database file, creating its schema if the file is new and
/// refusing it if it holds anything else.
fn open_file(dir: &Path, schema: &Schema) -> Result<Connection, StorageError> {
    let path = dir.join(schema.file);
    let mut conn = Connection::open(&path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;

    let application_id: i32 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let objects: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |r| r.get(0))?;
    let fresh = application_id == 0 && version == 0 && objects == 0;
    if !fresh {
        let problem = if application_id != schema.application_id {
            Some(format!(
                "not a singlepage {} file (application_id {application_id:#x})",
                schema.file
            ))
        } else if version != schema.version {
            Some(format!(
                "schema version {version}; this server reads version {}",
                schema.version
            ))
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(StorageError::Schema { path, problem });
        }
    }

    // WAL: readers (backups, the operator's shell) never block the server.
    // It persists in the file; `synchronous` is per connection.
    let mode: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StorageError::Schema {
            path,
            problem: format!("could not enable WAL (journal_mode {mode})"),
        });
    }
    conn.pragma_update(None, "synchronous", schema.synchronous)?;

    if fresh {
        // One transaction: a crash leaves either an empty file (created again
        // on the next open) or the complete, stamped schema.
        let tx = conn.transaction()?;
        tx.execute_batch(schema.ddl)?;
        tx.pragma_update(None, "application_id", schema.application_id)?;
        tx.pragma_update(None, "user_version", schema.version)?;
        tx.commit()?;
    }
    Ok(conn)
}
