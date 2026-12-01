//! Per-slot file storage (`docs/file-storage.md`): objects named by keys the
//! caller chooses, metadata in `files.sqlite` ([`crate::storage::files_db`]),
//! bytes in immutable blobs behind [`BlobStore`] ([`local::LocalBlobs`] on
//! the sites volume).
//!
//! [`FileStore`] is the one way in, for the management API
//! (`/api/sites/<name>/objects`), `ctx.files` ([`crate::sandbox_host`]) and
//! `/__files` ([`crate::files_route`]), so quotas, the write pipeline,
//! `garbage` and the sweep ([`sweep`]) are the same for all of them.
//!
//! A write ([`FileStore::put`]):
//!
//! 1. checks the key, the declared size against the per-object cap (413)
//!    and the free disk against the floor (507);
//! 2. reserves the size against the slot's quota in memory, so concurrent
//!    uploads can't each pass the check (507), checks that the old versions
//!    waiting to be unlinked stay within the garbage allowance (sweeping
//!    the slot's expired garbage first if not; 507), and takes a permit
//!    from a per-slot and a global semaphore, waiting up to 10 s (503);
//! 3. streams the body into a new blob, hashing it as it passes; more or
//!    fewer bytes than declared, or 30 s without data, abort it (400, 408);
//! 4. checks the client's digest (400);
//! 5. commits under the lifecycle lock (shared), after checking that the
//!    slot still exists: the blob becomes durable and visible under its
//!    name, then one transaction checks the preconditions (412), upserts the
//!    row and checks the caps (507);
//! 6. releases the reservation and the permits on every path.
//!
//! A crash between steps leaves a temp file or a blob without a row; the
//! sweep removes both.

pub mod local;
pub mod sweep;

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use http_body_util::BodyExt as _;
use sha2::{Digest as _, Sha256};
use singlepage_sandbox::{ListPage, ListQuery, ObjectInfo};
use tokio::io::AsyncRead;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::FileLimits;
use crate::sites;
use crate::storage::files_db::{Caps, CommitError, NewObject, Preconditions};
use crate::storage::{Storage, StorageError};

/// A boxed future, so [`BlobStore`] stays object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The longest key, in bytes (S3's limit).
pub const MAX_KEY_BYTES: usize = 1024;
/// Concurrent uploads per slot, and on the whole server. The CLI's
/// `files sync` runs at most this many at once per slot
/// (`MAX_CONCURRENT` in `cli/singlepage/src/files.rs`): keep them equal.
pub const SLOT_UPLOADS: usize = 4;
const SERVER_UPLOADS: usize = 8;
/// How long an upload waits for a permit before a 503.
const PERMIT_WAIT: Duration = Duration::from_secs(10);
/// How long a body may go without a frame before the upload is dropped.
pub const IDLE_BODY: Duration = Duration::from_secs(30);
/// The longest stored content type.
const MAX_CONTENT_TYPE: usize = 255;

/// `n` random bytes as lowercase hex.
pub(crate) fn random_hex(n: usize) -> io::Result<String> {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A blob's whole file name: 32 random hex characters, `-`, and a readable
/// label from the key it was written for ([`label`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobId(String);

impl BlobId {
    /// A new name with a fresh random part.
    pub fn new(label: &str) -> io::Result<BlobId> {
        Ok(BlobId(format!("{}-{label}", random_hex(16)?)))
    }

    /// A stored name, if it has a blob's shape (anything else in
    /// `objects/` is not a blob).
    pub fn parse(name: &str) -> Option<BlobId> {
        let (id, label) = name.split_once('-')?;
        let ok = id.len() == 32
            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && !label.is_empty()
            && !label.starts_with(['.', '-'])
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
        ok.then(|| BlobId(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The shard directory: the first two hex characters.
    pub fn shard(&self) -> &str {
        &self.0[..2]
    }
}

/// The readable part of a blob's name: the key's last segment with
/// everything but ASCII letters, digits, `.`, `_` and `-` turned into `-`
/// (one per run), lowercased, without leading dots or hyphens, its stem cut
/// to 40 characters and its extension to 8; `file` when nothing is left.
pub fn label(key: &str) -> String {
    let name = key.rsplit('/').next().unwrap_or("");
    let mut safe = String::with_capacity(name.len());
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            safe.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            safe.push('-');
            dash = true;
        }
    }
    let safe = safe.trim_start_matches(['.', '-']);
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let out = match safe.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{}.{}", cut(stem, 40), cut(ext, 8)),
        _ => cut(safe, 40),
    };
    if out.is_empty() {
        "file".to_owned()
    } else {
        out
    }
}

/// A key's problem, if it isn't 1 to 1024 bytes of UTF-8 without C0
/// control characters or DEL. Slashes and dot segments are allowed: keys
/// never become paths.
pub fn key_problem(key: &str) -> Option<String> {
    if key.is_empty() {
        return Some("a key must not be empty".to_owned());
    }
    if key.len() > MAX_KEY_BYTES {
        return Some(format!("a key is at most {MAX_KEY_BYTES} bytes"));
    }
    if key.chars().any(|c| c.is_ascii_control()) {
        return Some("a key must not contain control characters".to_owned());
    }
    None
}

/// Part of a blob, as a byte stream.
pub struct BlobReader {
    /// How many bytes `reader` yields.
    pub len: u64,
    pub reader: Pin<Box<dyn AsyncRead + Send>>,
}

/// Where object bytes live. Keys, listing, the public flag and quotas are
/// `files.sqlite`'s; a backend only holds blobs by id. `slot` is a site key
/// (`<name>` or `preview--<name>`).
pub trait BlobStore: Send + Sync + 'static {
    /// A writer for a new blob in `slot`; nothing is visible until `commit`.
    /// `label` is the readable part of its name, already safe. `NotFound`
    /// when the slot doesn't exist.
    fn create(&self, slot: &str, label: &str) -> BoxFuture<'_, io::Result<Box<dyn BlobWriter>>>;
    /// `(offset, len)` of the blob (the whole blob for `None`).
    fn open(
        &self,
        slot: &str,
        blob: &BlobId,
        range: Option<(u64, u64)>,
    ) -> BoxFuture<'_, io::Result<BlobReader>>;
    /// Remove a blob; one that is already gone is not an error.
    fn delete(&self, slot: &str, blob: &BlobId) -> BoxFuture<'_, io::Result<()>>;
    /// The same bytes under `to` in `to_slot` (a hard link on disk): a
    /// copy within a slot.
    fn link(
        &self,
        from_slot: &str,
        blob: &BlobId,
        to_slot: &str,
        to: &BlobId,
    ) -> BoxFuture<'_, io::Result<()>>;
    /// Give a slot being built, whose `data/` directory is `to_data`, the
    /// blobs `blobs` of `from_slot` under the same names (hard links on
    /// disk), durably; the blobs `from_slot` doesn't have are returned. A
    /// preview reset from live.
    fn seed(
        &self,
        from_slot: &str,
        blobs: Vec<BlobId>,
        to_data: PathBuf,
    ) -> BoxFuture<'_, io::Result<Vec<BlobId>>>;
    /// Every blob with its age, for the sweep.
    fn list(&self, slot: &str) -> BoxFuture<'_, io::Result<Vec<(BlobId, Duration)>>>;
    /// Remove writes that were never committed or aborted (a crash) and
    /// have been idle longer than `older_than`; how many went.
    fn remove_stale(&self, slot: &str, older_than: Duration) -> BoxFuture<'_, io::Result<usize>>;
}

/// A blob being written.
pub trait BlobWriter: Send {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, io::Result<()>>;
    /// Durable and visible under the returned id.
    fn commit(self: Box<Self>) -> BoxFuture<'static, io::Result<BlobId>>;
    fn abort(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// Why a file operation failed; each maps to one HTTP status.
#[derive(Debug)]
pub enum FileError {
    /// A key that isn't valid (400).
    BadKey(String),
    /// Something else wrong with the request (400): a content type, a
    /// digest that doesn't match, a body of the wrong length.
    BadRequest(String),
    /// The slot doesn't exist (any more).
    NoSite,
    /// No such object (404).
    NotFound,
    /// Over the per-object cap (413).
    TooLarge(u64),
    /// `If-Match` / `If-None-Match` failed (412).
    Precondition,
    /// Over the slot's quota (507).
    Quota(String),
    /// The sites volume is below its free-space floor (507).
    DiskFull,
    /// No upload permit came free in time (503).
    Busy,
    /// The body stopped arriving (408).
    Stalled,
    Internal(String),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileError::BadKey(m) | FileError::BadRequest(m) | FileError::Quota(m) => f.write_str(m),
            FileError::NoSite => f.write_str("unknown site"),
            FileError::NotFound => f.write_str("no such object"),
            FileError::TooLarge(max) => write!(f, "object too large (at most {max} bytes)"),
            FileError::Precondition => f.write_str("precondition failed"),
            FileError::DiskFull => f.write_str("server disk full"),
            FileError::Busy => f.write_str("too many uploads in progress; try again shortly"),
            FileError::Stalled => f.write_str("the request body stalled"),
            FileError::Internal(m) => f.write_str(m),
        }
    }
}

impl From<StorageError> for FileError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::NoSite => FileError::NoSite,
            other => FileError::Internal(format!("files: {other}")),
        }
    }
}

impl From<io::Error> for FileError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => FileError::NoSite,
            _ => FileError::Internal(format!("files: {e}")),
        }
    }
}

impl From<CommitError> for FileError {
    fn from(e: CommitError) -> Self {
        match e {
            CommitError::Precondition => FileError::Precondition,
            CommitError::Quota(m) => FileError::Quota(m),
            CommitError::Storage(e) => e.into(),
        }
    }
}

/// What a write is given besides its bytes.
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// The type to store; `None` keeps an existing object's type, and for
    /// a new key uses `default_type`, else a guess from the key's extension.
    pub content_type: Option<String>,
    pub default_type: Option<String>,
    /// `None` keeps the existing object's flag (private for a new one).
    pub public: Option<bool>,
    pub preconditions: Preconditions,
    /// The SHA-256 the client says the body has (`Content-Digest`).
    pub digest: Option<[u8; 32]>,
}

/// A slot's use of its quota, and the caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub objects: u64,
    /// Replaced and deleted blobs still on disk, waiting for the sweep.
    pub garbage_bytes: u64,
    pub limits: FileLimits,
}

/// The type stored for `key` when the writer gives none: from its
/// extension, as for static files.
pub fn guess_type(key: &str) -> String {
    let name = key.rsplit('/').next().unwrap_or(key);
    let ct = crate::mime::content_type(Path::new(name));
    ct.to_str().unwrap_or("application/octet-stream").to_owned()
}

/// A content type that can be stored and sent back as a header.
fn check_content_type(ct: &str) -> Result<(), FileError> {
    let ok = !ct.trim().is_empty()
        && ct.len() <= MAX_CONTENT_TYPE
        && ct.bytes().all(|b| (0x20..0x7f).contains(&b));
    if ok {
        Ok(())
    } else {
        Err(FileError::BadRequest(format!(
            "invalid content type: printable ASCII, at most {MAX_CONTENT_TYPE} characters"
        )))
    }
}

/// Bytes free for an unprivileged writer on the filesystem holding `path`.
pub fn free_disk(path: &Path) -> io::Result<u64> {
    let st = rustix::fs::statvfs(path)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

/// The per-slot store. Cheap to clone.
#[derive(Clone)]
pub struct FileStore {
    inner: Arc<Inner>,
}

struct Inner {
    storage: Storage,
    blobs: Arc<dyn BlobStore>,
    sites_dir: PathBuf,
    limits: FileLimits,
    /// Bytes admitted but not yet committed, per slot.
    reserved: Mutex<HashMap<String, u64>>,
    slot_permits: Mutex<HashMap<String, Arc<Semaphore>>>,
    permits: Arc<Semaphore>,
    /// [`IDLE_BODY`], shorter in tests.
    idle_body: Duration,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Releases a reservation when dropped.
struct Reservation<'a> {
    store: &'a Inner,
    slot: String,
    bytes: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut reserved = lock(&self.store.reserved);
        if let Some(r) = reserved.get_mut(&self.slot) {
            *r = r.saturating_sub(self.bytes);
            if *r == 0 {
                reserved.remove(&self.slot);
            }
        }
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, FileError> + Send + 'static,
) -> Result<T, FileError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| FileError::Internal(format!("files: {e}")))?
}

impl FileStore {
    pub fn new(
        storage: Storage,
        blobs: Arc<dyn BlobStore>,
        sites_dir: PathBuf,
        limits: FileLimits,
    ) -> FileStore {
        FileStore {
            inner: Arc::new(Inner {
                storage,
                blobs,
                sites_dir,
                limits,
                reserved: Mutex::new(HashMap::new()),
                slot_permits: Mutex::new(HashMap::new()),
                permits: Arc::new(Semaphore::new(SERVER_UPLOADS)),
                idle_body: IDLE_BODY,
            }),
        }
    }

    /// A store over the same storage and blobs with another idle-body
    /// timeout (tests).
    #[cfg(test)]
    fn with_idle_body(&self, idle: Duration) -> FileStore {
        let i = &self.inner;
        let store = FileStore::new(
            i.storage.clone(),
            Arc::clone(&i.blobs),
            i.sites_dir.clone(),
            i.limits,
        );
        let inner = Arc::try_unwrap(store.inner).unwrap_or_else(|_| unreachable!());
        FileStore {
            inner: Arc::new(Inner {
                idle_body: idle,
                ..inner
            }),
        }
    }

    /// The store on the local disk, under `sites_dir`.
    pub fn local(storage: Storage, sites_dir: PathBuf, limits: FileLimits) -> FileStore {
        let blobs = Arc::new(local::LocalBlobs::new(sites_dir.clone()));
        FileStore::new(storage, blobs, sites_dir, limits)
    }

    pub fn limits(&self) -> FileLimits {
        self.inner.limits
    }

    pub(crate) fn blobs(&self) -> &Arc<dyn BlobStore> {
        &self.inner.blobs
    }

    pub(crate) fn storage(&self) -> &Storage {
        &self.inner.storage
    }

    fn slot_exists(&self, slot: &str) -> bool {
        sites::site_dir(&self.inner.sites_dir, slot).is_dir()
    }

    fn caps(&self) -> Caps {
        Caps {
            bytes: self.inner.limits.bytes,
            objects: self.inner.limits.objects,
        }
    }

    /// One object's metadata.
    pub async fn head(&self, slot: &str, key: &str) -> Result<Option<ObjectInfo>, FileError> {
        Ok(self.row(slot, key).await?.map(|(info, _)| info))
    }

    /// One object's metadata and blob.
    pub async fn row(
        &self,
        slot: &str,
        key: &str,
    ) -> Result<Option<(ObjectInfo, BlobId)>, FileError> {
        let (st, slot, key) = (self.inner.storage.clone(), slot.to_owned(), key.to_owned());
        let row = blocking(move || Ok(st.files_row(&slot, &key)?)).await?;
        Ok(row.and_then(|(info, blob)| Some((info, BlobId::parse(&blob)?))))
    }

    /// Open part of an object's blob (`(offset, len)`, or all of it).
    /// `None` when the blob is gone (a store inconsistency: a row's blob
    /// is kept until the row stops naming it); the object reads as absent.
    pub async fn open(
        &self,
        slot: &str,
        blob: &BlobId,
        range: Option<(u64, u64)>,
    ) -> Result<Option<BlobReader>, FileError> {
        match self.inner.blobs.open(slot, blob, range).await {
            Ok(r) => Ok(Some(r)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(FileError::Internal(format!("files: {e}"))),
        }
    }

    /// `len` bytes of an object from `offset` (to its end when `None`),
    /// read into memory; at most `max` of them. `None` when there is no
    /// such object.
    pub async fn read(
        &self,
        slot: &str,
        key: &str,
        offset: u64,
        len: Option<u64>,
        max: u64,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, FileError> {
        let Some((info, blob)) = self.row(slot, key).await? else {
            return Ok(None);
        };
        if offset > info.size {
            return Err(FileError::BadRequest(format!(
                "offset {offset} is past the end of the object ({} bytes)",
                info.size
            )));
        }
        let len = len.unwrap_or(info.size - offset).min(info.size - offset);
        if len > max {
            return Err(FileError::TooLarge(max));
        }
        let Some(mut r) = self.open(slot, &blob, Some((offset, len))).await? else {
            return Ok(None);
        };
        let mut bytes = Vec::with_capacity(usize::try_from(r.len).unwrap_or(0));
        use tokio::io::AsyncReadExt as _;
        r.reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| FileError::Internal(format!("files: {e}")))?;
        Ok(Some((info, bytes)))
    }

    /// One page of a listing.
    pub async fn list(&self, slot: &str, q: ListQuery) -> Result<ListPage, FileError> {
        let (st, slot) = (self.inner.storage.clone(), slot.to_owned());
        blocking(move || Ok(st.files_list(&slot, &q)?)).await
    }

    /// The slot's use against its caps.
    pub async fn usage(&self, slot: &str) -> Result<Usage, FileError> {
        let (st, slot) = (self.inner.storage.clone(), slot.to_owned());
        let (bytes, objects, garbage_bytes) = blocking(move || {
            let (bytes, objects) = st.files_usage(&slot)?;
            Ok((bytes, objects, st.files_garbage_bytes(&slot)?))
        })
        .await?;
        Ok(Usage {
            bytes,
            objects,
            garbage_bytes,
            limits: self.inner.limits,
        })
    }

    /// Delete an object; `false` when there was none.
    pub async fn delete(&self, slot: &str, key: &str) -> Result<bool, FileError> {
        if let Some(why) = key_problem(key) {
            return Err(FileError::BadKey(why));
        }
        let (st, slot, key) = (self.inner.storage.clone(), slot.to_owned(), key.to_owned());
        blocking(move || Ok(st.files_delete(&slot, &key)?)).await
    }

    /// Change an object's public flag or content type.
    pub async fn update(
        &self,
        slot: &str,
        key: &str,
        public: Option<bool>,
        content_type: Option<String>,
    ) -> Result<ObjectInfo, FileError> {
        if let Some(why) = key_problem(key) {
            return Err(FileError::BadKey(why));
        }
        if let Some(ct) = &content_type {
            check_content_type(ct)?;
        }
        let (st, slot, key) = (self.inner.storage.clone(), slot.to_owned(), key.to_owned());
        blocking(move || {
            st.files_update(&slot, &key, public, content_type.as_deref())?
                .ok_or(FileError::NotFound)
        })
        .await
    }

    /// Refuse a write of `len` bytes when the volume would be left with less
    /// than the floor.
    fn check_disk(&self, len: u64) -> Result<(), FileError> {
        let floor = self.inner.limits.min_free_disk;
        if floor == 0 {
            return Ok(());
        }
        let free = free_disk(&self.inner.sites_dir)
            .map_err(|e| FileError::Internal(format!("files: statvfs: {e}")))?;
        if free < floor.saturating_add(len) {
            return Err(FileError::DiskFull);
        }
        Ok(())
    }

    /// How many bytes of replaced and deleted blobs a slot may have waiting
    /// for the sweep (`garbage`) before writes that add more are refused:
    /// the slot's byte quota. Re-uploading everything a slot holds once
    /// fits; a loop overwriting the same object doesn't run unbounded. With
    /// it, a slot's disk is at most about three times its quota: the live
    /// objects, the allowance, and what deletes (never refused) add.
    pub fn garbage_allowance(&self) -> u64 {
        self.inner.limits.bytes
    }

    /// Reserve `len` bytes of the slot's quota for a write to `key`
    /// (whose current version, if any, it will replace), and check the
    /// garbage allowance (see [`FileStore::garbage_allowance`]).
    async fn reserve(&self, slot: &str, key: &str, len: u64) -> Result<Reservation<'_>, FileError> {
        let replaced = self.check_garbage(slot, key).await?;
        let (st, s) = (self.inner.storage.clone(), slot.to_owned());
        let used = blocking(move || Ok(st.files_usage(&s)?.0)).await?;
        let max = self.inner.limits.bytes;
        let mut reserved = lock(&self.inner.reserved);
        let pending = reserved.get(slot).copied().unwrap_or(0);
        let total = used
            .saturating_add(pending)
            .saturating_add(len)
            .saturating_sub(replaced);
        if total > max {
            return Err(FileError::Quota(format!(
                "site file storage limit exceeded ({max} bytes)"
            )));
        }
        *reserved.entry(slot.to_owned()).or_insert(0) += len;
        Ok(Reservation {
            store: &self.inner,
            slot: slot.to_owned(),
            bytes: len,
        })
    }

    /// Refuse a write to `key` when the garbage it would add (the size of
    /// the version it replaces, returned) would take the slot's garbage
    /// past the allowance, after sweeping the slot's expired garbage once.
    async fn check_garbage(&self, slot: &str, key: &str) -> Result<u64, FileError> {
        let allowance = self.garbage_allowance();
        let read = |st: Storage, s: String, k: String| {
            blocking(move || {
                let garbage = st.files_garbage_bytes(&s)?;
                let replaced = st.files_head(&s, &k)?.map_or(0, |i| i.size);
                Ok((garbage, replaced))
            })
        };
        let st = self.inner.storage.clone();
        let (garbage, replaced) = read(st.clone(), slot.to_owned(), key.to_owned()).await?;
        if garbage.saturating_add(replaced) <= allowance {
            return Ok(replaced);
        }
        sweep::sweep_garbage(self, slot, sweep::GARBAGE_GRACE).await?;
        let (garbage, replaced) = read(st, slot.to_owned(), key.to_owned()).await?;
        if garbage.saturating_add(replaced) <= allowance {
            return Ok(replaced);
        }
        Err(FileError::Quota(format!(
            "old versions of this site's stored files ({garbage} bytes) are still being \
             cleaned up; retry in a few minutes"
        )))
    }

    /// A permit from the slot's semaphore and the server's, waiting up to
    /// [`PERMIT_WAIT`] for both.
    async fn permits(
        &self,
        slot: &str,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), FileError> {
        let slot_sem = Arc::clone(
            lock(&self.inner.slot_permits)
                .entry(slot.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(SLOT_UPLOADS))),
        );
        let global = Arc::clone(&self.inner.permits);
        let both = async {
            let a = slot_sem.acquire_owned().await;
            let b = global.acquire_owned().await;
            (a, b)
        };
        match tokio::time::timeout(PERMIT_WAIT, both).await {
            Ok((Ok(a), Ok(b))) => Ok((a, b)),
            _ => Err(FileError::Busy),
        }
    }

    /// Store `body` (exactly `len` bytes) as `key` in `slot`: the write
    /// pipeline in the module docs.
    pub async fn put(
        &self,
        slot: &str,
        key: &str,
        len: u64,
        mut body: Body,
        opts: WriteOptions,
    ) -> Result<ObjectInfo, FileError> {
        if let Some(why) = key_problem(key) {
            return Err(FileError::BadKey(why));
        }
        let max = self.inner.limits.object_bytes;
        if len > max {
            return Err(FileError::TooLarge(max));
        }
        for ct in [&opts.content_type, &opts.default_type]
            .into_iter()
            .flatten()
        {
            check_content_type(ct)?;
        }
        self.check_disk(len)?;
        let _reservation = self.reserve(slot, key, len).await?;
        let _permits = self.permits(slot).await?;

        let mut writer = self.inner.blobs.create(slot, &label(key)).await?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let streamed: Result<(), FileError> = async {
            loop {
                let frame = match tokio::time::timeout(self.inner.idle_body, body.frame()).await {
                    Err(_) => return Err(FileError::Stalled),
                    Ok(None) => return Ok(()),
                    Ok(Some(Err(e))) => {
                        return Err(FileError::BadRequest(format!("reading the body: {e}")));
                    }
                    Ok(Some(Ok(frame))) => frame,
                };
                let Ok(data) = frame.into_data() else {
                    continue; // trailers
                };
                total += data.len() as u64;
                if total > len {
                    return Err(FileError::BadRequest(
                        "the body is longer than its Content-Length".to_owned(),
                    ));
                }
                hasher.update(&data);
                writer.write(data).await?;
            }
        }
        .await;
        if let Err(e) = streamed {
            writer.abort().await;
            return Err(e);
        }
        if total < len {
            writer.abort().await;
            return Err(FileError::BadRequest(
                "the body is shorter than its Content-Length".to_owned(),
            ));
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if opts.digest.is_some_and(|d| d != digest) {
            writer.abort().await;
            return Err(FileError::BadRequest(
                "Content-Digest does not match the body".to_owned(),
            ));
        }
        let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();

        // Commit: the slot must still exist, and no deletion or reset may
        // run until the row is in.
        let _lifecycle = sites::lifecycle_lock().read().await;
        if !self.slot_exists(slot) {
            writer.abort().await;
            return Err(FileError::NoSite);
        }
        let blob = writer.commit().await?;
        self.commit_row(
            slot,
            key,
            &blob,
            total,
            sha256,
            opts.content_type,
            opts.default_type,
            opts.public,
            opts.preconditions,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_row(
        &self,
        slot: &str,
        key: &str,
        blob: &BlobId,
        size: u64,
        sha256: String,
        content_type: Option<String>,
        default_type: Option<String>,
        public: Option<bool>,
        pre: Preconditions,
    ) -> Result<ObjectInfo, FileError> {
        let st = self.inner.storage.clone();
        let guessed = default_type.unwrap_or_else(|| guess_type(key));
        let (slot, key, blob) = (slot.to_owned(), key.to_owned(), blob.as_str().to_owned());
        let caps = self.caps();
        blocking(move || {
            let obj = NewObject {
                key: &key,
                blob: &blob,
                size,
                sha256: &sha256,
                content_type: content_type.as_deref(),
                guessed_type: &guessed,
                public,
            };
            Ok(st.files_commit(&slot, &obj, &pre, caps)?)
        })
        .await
    }

    /// Copy `from` to `to` within `slot`: a new name for the same bytes (a
    /// hard link), so it costs no disk, though it counts against the quota
    /// like any object. The type is the source's unless given; the flag is
    /// as for a write.
    pub async fn copy(
        &self,
        slot: &str,
        from: &str,
        to: &str,
        content_type: Option<String>,
        public: Option<bool>,
        pre: Preconditions,
    ) -> Result<ObjectInfo, FileError> {
        for key in [from, to] {
            if let Some(why) = key_problem(key) {
                return Err(FileError::BadKey(why));
            }
        }
        if let Some(ct) = &content_type {
            check_content_type(ct)?;
        }
        let Some((src, src_blob)) = self.row(slot, from).await? else {
            return Err(FileError::NotFound);
        };
        // No new disk, but the version of `to` it replaces becomes garbage.
        self.check_garbage(slot, to).await?;
        let new = BlobId::new(&label(to))?;
        let _lifecycle = sites::lifecycle_lock().read().await;
        if !self.slot_exists(slot) {
            return Err(FileError::NoSite);
        }
        // The source's blob outlives its row by the garbage grace period, so
        // it is there even if the source was replaced meanwhile.
        match self.inner.blobs.link(slot, &src_blob, slot, &new).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(FileError::NotFound),
            Err(e) => return Err(e.into()),
        }
        let content_type = Some(content_type.unwrap_or(src.content_type));
        self.commit_row(
            slot,
            to,
            &new,
            src.size,
            src.sha256,
            content_type,
            None,
            public,
            pre,
        )
        .await
    }

    /// Give a preview being built (`data`: its `data/` directory, not yet a
    /// slot, holding the `files.sqlite` [`Storage::copy_files_to`] wrote)
    /// the blobs that copy names (`blobs`), hard-linked from `from`'s. No
    /// lock is needed: the copy was taken under the lifecycle lock, and a
    /// blob it names is unlinked from `from` no sooner than the garbage
    /// grace after it stops being named there. A blob that is missing
    /// anyway (a store inconsistency) has its row removed from the copy, so
    /// no row of the new preview names a missing blob; on any other error
    /// the caller discards the copy.
    pub async fn seed_slot(
        &self,
        from: &str,
        data: &Path,
        blobs: Vec<String>,
    ) -> Result<(), FileError> {
        let ids: Vec<BlobId> = blobs.iter().filter_map(|b| BlobId::parse(b)).collect();
        let missing = self
            .inner
            .blobs
            .seed(from, ids, data.to_path_buf())
            .await
            .map_err(|e| FileError::Internal(format!("files: linking blobs: {e}")))?;
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|b| b.as_str().to_owned()).collect();
            eprintln!(
                "[files] {from}: {} blob(s) named by rows are missing; leaving those objects out of the preview: {}",
                names.len(),
                names.join(", ")
            );
            let db = data.join(crate::storage::FILES_FILE);
            blocking(move || Ok(crate::storage::files_db::drop_rows_naming(&db, &names)?)).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
