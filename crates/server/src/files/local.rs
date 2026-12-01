//! [`LocalBlobs`]: blobs as files under each slot's `data/objects/`.
//!
//! ```text
//! sites/<name>/data/objects/            (and sites/<name>/preview/data/objects/)
//!   tmp/<random>.part                   uploads in progress
//!   3f/3f9c…e1-summer-2026.jpg          one immutable blob per object version, 0444
//! ```
//!
//! Directories are created one level at a time below the slot's directory,
//! never with `create_dir_all`, so a write racing a site deletion can't
//! recreate the site. A blob is written to `tmp/`, synced, made read-only,
//! renamed into its shard directory, and the directory is synced: it is
//! either absent or whole. Blobs are never written in place, so hard links
//! between slots (a preview reset, a copy) never share a change.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _, BufWriter};

use super::{BlobId, BlobReader, BlobStore, BlobWriter, BoxFuture, random_hex};
use crate::sites;
use crate::storage::DATA_DIR;

/// The directory of a slot's blobs, inside its `data/`.
pub const OBJECTS_DIR: &str = "objects";
/// Uploads in progress, inside [`OBJECTS_DIR`].
pub const TMP_DIR: &str = "tmp";
/// The write buffer of an upload.
const WRITE_BUFFER: usize = 64 * 1024;

/// Blobs on the local disk, under the sites directory.
pub struct LocalBlobs {
    sites_dir: PathBuf,
}

impl LocalBlobs {
    pub fn new(sites_dir: PathBuf) -> LocalBlobs {
        LocalBlobs { sites_dir }
    }

    fn slot_dir(&self, slot: &str) -> PathBuf {
        sites::site_dir(&self.sites_dir, slot)
    }

    fn objects(&self, slot: &str) -> PathBuf {
        self.slot_dir(slot).join(DATA_DIR).join(OBJECTS_DIR)
    }

    fn path(&self, slot: &str, blob: &BlobId) -> PathBuf {
        self.objects(slot).join(blob.shard()).join(blob.as_str())
    }
}

/// Create each of `parts` in turn below `base`, which must exist (a
/// `NotFound` error otherwise). Returns the last directory and whether it
/// was created now.
fn mkdirs(base: &Path, parts: &[&str]) -> io::Result<(PathBuf, bool)> {
    let mut dir = base.to_path_buf();
    let mut created = false;
    for part in parts {
        dir.push(part);
        created = match std::fs::create_dir(&dir) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e),
        };
    }
    Ok((dir, created))
}

/// fsync a directory, so a rename or a new entry in it is durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// Make a blob read-only: a backstop against writing a hard-linked file in
/// place.
fn read_only(path: &Path) -> io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(path, perms)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

/// How long ago the inode last changed (its ctime: a hard link or a rename
/// refreshes it, so a blob just linked or committed never looks old).
fn age(meta: &std::fs::Metadata) -> Duration {
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt as _;
        let secs = u64::try_from(meta.ctime()).unwrap_or(0);
        let nanos = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
        Some(SystemTime::UNIX_EPOCH + Duration::new(secs, nanos))
    };
    #[cfg(not(unix))]
    let changed = meta.modified().ok();
    changed
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .unwrap_or(Duration::ZERO)
}

struct LocalWriter {
    file: BufWriter<tokio::fs::File>,
    tmp: PathBuf,
    objects: PathBuf,
    id: BlobId,
}

impl BlobWriter for LocalWriter {
    fn write(&mut self, chunk: Bytes) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move { self.file.write_all(&chunk).await })
    }

    fn commit(self: Box<Self>) -> BoxFuture<'static, io::Result<BlobId>> {
        Box::pin(async move {
            let LocalWriter {
                mut file,
                tmp,
                objects,
                id,
            } = *self;
            let done = async {
                file.flush().await?;
                let file = file.into_inner().into_std().await;
                let id = id.clone();
                let tmp = tmp.clone();
                blocking(move || {
                    file.sync_all()?;
                    drop(file);
                    read_only(&tmp)?;
                    let (shard, created) = mkdirs(&objects, &[id.shard()])?;
                    if created {
                        sync_dir(&objects)?;
                    }
                    std::fs::rename(&tmp, shard.join(id.as_str()))?;
                    sync_dir(&shard)?;
                    Ok(id)
                })
                .await
            }
            .await;
            if done.is_err() {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            done
        })
    }

    fn abort(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let LocalWriter { file, tmp, .. } = *self;
            drop(file);
            let _ = tokio::fs::remove_file(&tmp).await;
        })
    }
}

impl BlobStore for LocalBlobs {
    fn create(&self, slot: &str, label: &str) -> BoxFuture<'_, io::Result<Box<dyn BlobWriter>>> {
        let slot_dir = self.slot_dir(slot);
        let label = label.to_owned();
        Box::pin(async move {
            let id = BlobId::new(&label)?;
            let (tmp_dir, objects) = blocking(move || {
                let (tmp, _) = mkdirs(&slot_dir, &[DATA_DIR, OBJECTS_DIR, TMP_DIR])?;
                let objects = slot_dir.join(DATA_DIR).join(OBJECTS_DIR);
                Ok((tmp, objects))
            })
            .await?;
            let tmp = tmp_dir.join(format!("{}.part", random_hex(16)?));
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await?;
            Ok(Box::new(LocalWriter {
                file: BufWriter::with_capacity(WRITE_BUFFER, file),
                tmp,
                objects,
                id,
            }) as Box<dyn BlobWriter>)
        })
    }

    fn open(
        &self,
        slot: &str,
        blob: &BlobId,
        range: Option<(u64, u64)>,
    ) -> BoxFuture<'_, io::Result<BlobReader>> {
        let path = self.path(slot, blob);
        Box::pin(async move {
            let mut file = tokio::fs::File::open(&path).await?;
            let size = file.metadata().await?.len();
            let (start, len) = match range {
                None => (0, size),
                Some((start, len)) => (start, len.min(size.saturating_sub(start))),
            };
            if start > 0 {
                file.seek(SeekFrom::Start(start)).await?;
            }
            use tokio::io::AsyncReadExt as _;
            Ok(BlobReader {
                len,
                reader: Box::pin(file.take(len)),
            })
        })
    }

    fn delete(&self, slot: &str, blob: &BlobId) -> BoxFuture<'_, io::Result<()>> {
        let path = self.path(slot, blob);
        Box::pin(async move {
            match tokio::fs::remove_file(&path).await {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        })
    }

    fn link(
        &self,
        from_slot: &str,
        blob: &BlobId,
        to_slot: &str,
        to: &BlobId,
    ) -> BoxFuture<'_, io::Result<()>> {
        let src = self.path(from_slot, blob);
        let to_dir = self.slot_dir(to_slot);
        let to = to.clone();
        Box::pin(async move {
            blocking(move || {
                let (shard, _) = mkdirs(&to_dir, &[DATA_DIR, OBJECTS_DIR, to.shard()])?;
                let dst = shard.join(to.as_str());
                // The sites volume is one filesystem, so this is a link; a
                // copy (read-only like its source) where links don't work.
                crate::releases::link_or_copy(&src, &dst)?;
                sync_dir(&shard)
            })
            .await
        })
    }

    fn seed(
        &self,
        from_slot: &str,
        blobs: Vec<BlobId>,
        to_data: PathBuf,
    ) -> BoxFuture<'_, io::Result<Vec<BlobId>>> {
        let from = self.objects(from_slot);
        Box::pin(async move {
            blocking(move || {
                let (objects, _) = mkdirs(&to_data, &[OBJECTS_DIR])?;
                let mut shards = std::collections::BTreeSet::new();
                let mut missing = Vec::new();
                for blob in blobs {
                    let shard = objects.join(blob.shard());
                    if shards.insert(blob.shard().to_owned()) {
                        match std::fs::create_dir(&shard) {
                            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                            _ => {}
                        }
                    }
                    let src = from.join(blob.shard()).join(blob.as_str());
                    match crate::releases::link_or_copy(&src, &shard.join(blob.as_str())) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push(blob),
                        Err(e) => return Err(e),
                    }
                }
                // Durable once, not per link: each shard, then objects/.
                for shard in &shards {
                    sync_dir(&objects.join(shard))?;
                }
                sync_dir(&objects)?;
                Ok(missing)
            })
            .await
        })
    }

    fn list(&self, slot: &str) -> BoxFuture<'_, io::Result<Vec<(BlobId, Duration)>>> {
        let objects = self.objects(slot);
        Box::pin(async move {
            blocking(move || {
                let mut out = Vec::new();
                let shards = match std::fs::read_dir(&objects) {
                    Ok(rd) => rd,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
                    Err(e) => return Err(e),
                };
                for shard in shards {
                    let shard = shard?;
                    if shard.file_name() == TMP_DIR || !shard.file_type()?.is_dir() {
                        continue;
                    }
                    for entry in std::fs::read_dir(shard.path())? {
                        let entry = entry?;
                        let Some(id) = entry.file_name().to_str().and_then(BlobId::parse) else {
                            continue;
                        };
                        if id.shard() != shard.file_name() {
                            continue;
                        }
                        let meta = entry.metadata()?;
                        if meta.is_file() {
                            out.push((id, age(&meta)));
                        }
                    }
                }
                Ok(out)
            })
            .await
        })
    }

    fn remove_stale(&self, slot: &str, older_than: Duration) -> BoxFuture<'_, io::Result<usize>> {
        let tmp = self.objects(slot).join(TMP_DIR);
        Box::pin(async move {
            blocking(move || {
                let entries = match std::fs::read_dir(&tmp) {
                    Ok(rd) => rd,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
                    Err(e) => return Err(e),
                };
                let mut removed = 0;
                for entry in entries {
                    let entry = entry?;
                    let meta = entry.metadata()?;
                    let idle = meta
                        .modified()
                        .ok()
                        .and_then(|m| SystemTime::now().duration_since(m).ok())
                        .unwrap_or(Duration::ZERO);
                    if meta.is_file() && idle > older_than {
                        match std::fs::remove_file(entry.path()) {
                            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                            _ => removed += 1,
                        }
                    }
                }
                Ok(removed)
            })
            .await
        })
    }
}
