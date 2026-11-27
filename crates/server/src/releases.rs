//! Releases: numbered versions of a site's code, and promote / rollback.
//!
//! "Code" is [`CODE_ENTRIES`] at the top of a slot. A site's `.env` and
//! `data/` are never part of it. Live stays a plain directory; releases are
//! an archive beside it that promote and rollback copy *from*:
//!
//! ```text
//! sites/<name>/.releases/
//!   objects/ab/cdef…       content-addressed files (SHA-256), read-only
//!   manifests/7.json       one per release: id, source, message, git, files
//! ```
//!
//! - Objects are deduplicated, and taken and restored with hard links (a copy
//!   where the filesystem refuses one), so a release costs a few syscalls per
//!   file plus the files that changed. That is safe because every write under
//!   a site root replaces a file by rename ([`crate::api::write_atomic`]),
//!   never in place, so a live file's inode (shared with its object) never
//!   changes. Objects are `0444` as a backstop.
//! - History is append-only: promote, rollback and snapshot each write a new
//!   manifest, so the newest one is always what was last installed. Rolling
//!   back to 4 from 7 writes 8 (`source: "rollback", restoredFrom: 4`).
//! - The first promote on a site with no releases first records live as a
//!   `baseline`, so that promote can be rolled back too.
//! - The newest [`RETENTION`] manifests are kept; objects no kept manifest
//!   names are deleted.
//!
//! Nothing here locks: the API runs every operation under the lifecycle lock,
//! held exclusively, so no upload changes a slot while it is hashed, linked or
//! swapped.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The top-level entries of a slot that make up its code.
pub const CODE_ENTRIES: [&str; 5] = ["public", "server", "cron", "migrations", "singlepage.json"];
/// The release archive's directory inside a site's directory.
pub const RELEASES_DIR: &str = ".releases";
/// How many releases a site keeps.
pub const RETENTION: usize = 10;
/// Longest release message, in characters.
pub const MAX_MESSAGE_CHARS: usize = 1000;

/// What was installed when a release was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Live as it was before the site's first promote.
    Baseline,
    /// The preview, promoted to live.
    Promote,
    /// An earlier release, restored.
    Rollback,
    /// Live, recorded as it is (`singlepage release`).
    Snapshot,
}

/// The commit a release was made from, as the CLI saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Git {
    pub commit: String,
    pub dirty: bool,
}

/// One file of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

/// A release's files by slot-relative path (`public/index.html`).
pub type Files = BTreeMap<String, FileEntry>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub id: u64,
    pub created_at: i64,
    pub source: Source,
    pub restored_from: Option<u64>,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<Git>,
    pub files: Files,
}

/// A release without its file list, for listings.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub id: u64,
    pub created_at: i64,
    pub source: Source,
    pub restored_from: Option<u64>,
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<Git>,
    pub files: usize,
    pub bytes: u64,
}

impl Manifest {
    pub fn summary(&self) -> Summary {
        Summary {
            id: self.id,
            created_at: self.created_at,
            source: self.source,
            restored_from: self.restored_from,
            message: self.message.clone(),
            git: self.git.clone(),
            files: self.files.len(),
            bytes: self.files.values().map(|f| f.size).sum(),
        }
    }
}

/// What a caller attaches to a new release.
#[derive(Debug, Clone, Default)]
pub struct Note {
    pub message: Option<String>,
    pub git: Option<Git>,
}

/// The files that differ between two versions of a slot's code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

/// What changes going from `from` to `to`.
pub fn diff(from: &Files, to: &Files) -> Changes {
    let mut c = Changes::default();
    for (path, entry) in to {
        match from.get(path) {
            None => c.added.push(path.clone()),
            Some(old) if old.sha256 != entry.sha256 => c.changed.push(path.clone()),
            Some(_) => {}
        }
    }
    c.removed = from
        .keys()
        .filter(|p| !to.contains_key(*p))
        .cloned()
        .collect();
    c
}

#[derive(Debug)]
pub enum ReleaseError {
    /// The site has no preview to promote.
    NoPreview,
    /// No release with that id is kept.
    NotFound(u64),
    /// Rollback with no release before the current one.
    NothingBefore,
    /// Storing the new files would take the archive past its cap (bytes).
    OverCap(u64),
    /// A manifest or object that should be there isn't, or can't be read.
    Corrupt(String),
    Io(io::Error),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseError::NoPreview => f.write_str("this site has no preview to promote"),
            ReleaseError::NotFound(id) => write!(f, "release {id} not found"),
            ReleaseError::NothingBefore => {
                f.write_str("there is no earlier release to roll back to")
            }
            ReleaseError::OverCap(cap) => write!(f, "release storage limit exceeded ({cap} bytes)"),
            ReleaseError::Corrupt(what) => write!(f, "release archive damaged: {what}"),
            ReleaseError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for ReleaseError {
    fn from(e: io::Error) -> Self {
        ReleaseError::Io(e)
    }
}

/// Hex SHA-256 of a file, read in chunks.
fn hash_file(path: &Path) -> io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// A file left by an upload in progress (see [`crate::api::write_atomic`]).
fn is_upload_temp(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".sp-upload")
}

/// Every regular file of a slot's code: `(relative path, absolute path)`.
/// Symlinks and other special files are never part of a release.
fn scan(slot: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if is_upload_temp(&name) {
                continue;
            }
            let t = entry.file_type()?;
            let child = format!("{rel}/{name}");
            if t.is_dir() {
                walk(&entry.path(), &child, out)?;
            } else if t.is_file() {
                out.push((child, entry.path()));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for entry in CODE_ENTRIES {
        let path = slot.join(entry);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => walk(&path, entry, &mut out)?,
            Ok(m) if m.is_file() => out.push((entry.to_owned(), path)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    out.sort();
    Ok(out)
}

/// The slot's code, hashed (nothing stored).
pub fn hash_slot(slot: &Path) -> io::Result<Files> {
    scan(slot)?
        .into_iter()
        .map(|(rel, abs)| {
            let size = std::fs::metadata(&abs)?.len();
            Ok((
                rel,
                FileEntry {
                    sha256: hash_file(&abs)?,
                    size,
                },
            ))
        })
        .collect()
}

/// `link(src, dst)`, or a copy where the filesystem refuses links.
pub fn link_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    match std::fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => std::fs::copy(src, dst).map(|_| ()),
    }
}

/// Hard-link `src` (a file or directory tree) to `dst`, copying where a link
/// isn't possible. Only regular files and directories are taken; `dst` must
/// not exist.
pub fn link_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            link_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        link_or_copy(src, dst)
    } else {
        Ok(())
    }
}

/// Link the code of the slot at `from` into the (existing, empty) slot
/// directory `to`.
pub fn link_code(from: &Path, to: &Path) -> io::Result<()> {
    for entry in CODE_ENTRIES {
        match link_tree(&from.join(entry), &to.join(entry)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

/// One site's release archive.
pub struct Store {
    root: PathBuf,
    /// Most bytes `objects/` may hold.
    cap: u64,
}

impl Store {
    pub fn new(site_dir: &Path, cap: u64) -> Store {
        Store {
            root: site_dir.join(RELEASES_DIR),
            cap,
        }
    }

    fn objects(&self) -> PathBuf {
        self.root.join("objects")
    }

    fn manifests(&self) -> PathBuf {
        self.root.join("manifests")
    }

    fn object_path(&self, sha256: &str) -> PathBuf {
        let (dir, rest) = sha256.split_at(2.min(sha256.len()));
        self.objects().join(dir).join(rest)
    }

    /// The kept release ids, oldest first.
    pub fn ids(&self) -> io::Result<Vec<u64>> {
        let mut ids: Vec<u64> = match std::fs::read_dir(self.manifests()) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .filter_map(|n| n.strip_suffix(".json")?.parse().ok())
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        ids.sort_unstable();
        Ok(ids)
    }

    pub fn load(&self, id: u64) -> Result<Manifest, ReleaseError> {
        let path = self.manifests().join(format!("{id}.json"));
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ReleaseError::NotFound(id));
            }
            Err(e) => return Err(e.into()),
        };
        serde_json::from_slice(&bytes)
            .map_err(|e| ReleaseError::Corrupt(format!("manifest {id}: {e}")))
    }

    /// One file of a release (`None` if the release doesn't have it).
    pub fn read_file(&self, m: &Manifest, rel: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(entry) = m.files.get(rel) else {
            return Ok(None);
        };
        std::fs::read(self.object_path(&entry.sha256)).map(Some)
    }

    /// The newest release: what was last installed (or snapshotted).
    pub fn current(&self) -> Result<Option<Manifest>, ReleaseError> {
        match self.ids()?.last() {
            Some(&id) => self.load(id).map(Some),
            None => Ok(None),
        }
    }

    /// Bytes held in `objects/`.
    fn stored_bytes(&self) -> io::Result<u64> {
        let mut total = 0;
        let Ok(dirs) = std::fs::read_dir(self.objects()) else {
            return Ok(0);
        };
        for dir in dirs {
            for f in std::fs::read_dir(dir?.path())? {
                total += f?.metadata()?.len();
            }
        }
        Ok(total)
    }

    /// Hash the slot's code and store any file the archive doesn't have yet.
    /// Refused, before anything is stored, if the new files would take the
    /// archive past its cap.
    pub fn store_slot(&self, slot: &Path) -> Result<Files, ReleaseError> {
        let scanned = scan(slot)?;
        let mut files = Files::new();
        let mut new: Vec<(PathBuf, String)> = Vec::new();
        let mut new_bytes = 0u64;
        let mut seen = HashSet::new();
        for (rel, abs) in scanned {
            let size = std::fs::metadata(&abs)?.len();
            let sha256 = hash_file(&abs)?;
            if !self.object_path(&sha256).exists() && seen.insert(sha256.clone()) {
                new_bytes += size;
                new.push((abs, sha256.clone()));
            }
            files.insert(rel, FileEntry { sha256, size });
        }
        if new_bytes > 0 && self.stored_bytes()? + new_bytes > self.cap {
            return Err(ReleaseError::OverCap(self.cap));
        }
        for (abs, sha256) in new {
            let obj = self.object_path(&sha256);
            if let Some(dir) = obj.parent() {
                std::fs::create_dir_all(dir)?;
            }
            link_or_copy(&abs, &obj)?;
            std::fs::set_permissions(&obj, std::fs::Permissions::from_mode(0o444))?;
        }
        Ok(files)
    }

    /// Write the next manifest (id = newest + 1) for `files`.
    pub fn record(
        &self,
        source: Source,
        restored_from: Option<u64>,
        note: Note,
        files: Files,
        now_ms: i64,
    ) -> Result<Manifest, ReleaseError> {
        let id = self.ids()?.last().map_or(1, |n| n + 1);
        let m = Manifest {
            id,
            created_at: now_ms,
            source,
            restored_from,
            message: note.message,
            git: note.git,
            files,
        };
        let dir = self.manifests();
        std::fs::create_dir_all(&dir)?;
        let json = serde_json::to_vec_pretty(&m)
            .map_err(|e| ReleaseError::Corrupt(format!("manifest {id}: {e}")))?;
        crate::api::write_atomic(&dir.join(format!("{id}.json")), &json)?;
        Ok(m)
    }

    /// Recreate `files` under the (existing, empty) directory `dst`.
    fn materialize(&self, files: &Files, dst: &Path) -> Result<(), ReleaseError> {
        for (rel, entry) in files {
            let obj = self.object_path(&entry.sha256);
            if !obj.is_file() {
                return Err(ReleaseError::Corrupt(format!("object for {rel}")));
            }
            let target = dst.join(rel);
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir)?;
            }
            link_or_copy(&obj, &target)?;
        }
        Ok(())
    }

    /// True if the slot's code is no longer exactly `files`. A file still
    /// hard-linked to its object is unchanged without being read.
    pub fn differs(&self, slot: &Path, files: &Files) -> Result<bool, ReleaseError> {
        let scanned = scan(slot)?;
        if scanned.len() != files.len() {
            return Ok(true);
        }
        for (rel, abs) in scanned {
            let Some(entry) = files.get(&rel) else {
                return Ok(true);
            };
            let meta = std::fs::metadata(&abs)?;
            if meta.len() != entry.size {
                return Ok(true);
            }
            let same_inode = std::fs::metadata(self.object_path(&entry.sha256))
                .is_ok_and(|o| o.dev() == meta.dev() && o.ino() == meta.ino());
            if !same_inode && hash_file(&abs)? != entry.sha256 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Keep the newest [`RETENTION`] manifests and the objects they name.
    pub fn prune(&self) -> io::Result<()> {
        let ids = self.ids()?;
        let cut = ids.len().saturating_sub(RETENTION);
        for id in &ids[..cut] {
            std::fs::remove_file(self.manifests().join(format!("{id}.json")))?;
        }
        let mut keep = HashSet::new();
        for id in &ids[cut..] {
            // A manifest that can't be read keeps nothing; its release is
            // already unusable.
            if let Ok(m) = self.load(*id) {
                keep.extend(m.files.into_values().map(|f| f.sha256));
            }
        }
        let Ok(dirs) = std::fs::read_dir(self.objects()) else {
            return Ok(());
        };
        for dir in dirs {
            let dir = dir?;
            let prefix = dir.file_name().to_string_lossy().into_owned();
            for f in std::fs::read_dir(dir.path())? {
                let f = f?;
                let hash = format!("{prefix}{}", f.file_name().to_string_lossy());
                if !keep.contains(&hash) {
                    std::fs::remove_file(f.path())?;
                }
            }
            // Fails (and is left) while the directory still holds objects.
            let _ = std::fs::remove_dir(dir.path());
        }
        Ok(())
    }
}

/// Replace the code of the live slot at `site_dir` with `files`. Built in
/// `.next/`, then swapped in entry by entry with renames, so live is mixed
/// only for the few syscalls of the swap. `data/`, `.env`, `preview/` and the
/// archive are untouched.
fn install(store: &Store, site_dir: &Path, files: &Files) -> Result<(), ReleaseError> {
    let next = site_dir.join(".next");
    let old = site_dir.join(".old");
    for leftover in [&next, &old] {
        match std::fs::remove_dir_all(leftover) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    std::fs::create_dir(&next)?;
    if let Err(e) = store.materialize(files, &next) {
        let _ = std::fs::remove_dir_all(&next);
        return Err(e);
    }
    std::fs::create_dir(&old)?;
    for entry in CODE_ENTRIES {
        let live = site_dir.join(entry);
        if std::fs::symlink_metadata(&live).is_ok() {
            std::fs::rename(&live, old.join(entry))?;
        }
        let fresh = next.join(entry);
        if std::fs::symlink_metadata(&fresh).is_ok() {
            std::fs::rename(&fresh, &live)?;
        }
    }
    std::fs::remove_dir_all(&old)?;
    std::fs::remove_dir_all(&next)?;
    Ok(())
}

/// What a promote or rollback did, or (dry run) would do.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// The new release; `None` on a dry run.
    pub release: Option<Summary>,
    /// For a rollback: the release being restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Summary>,
    /// Live's files before → after.
    pub changes: Changes,
}

/// Promote the preview to live as a new release. The first promote on a site
/// with no releases records live as a baseline first.
pub fn promote(
    store: &Store,
    site_dir: &Path,
    preview_dir: &Path,
    note: Note,
    dry_run: bool,
    now_ms: i64,
) -> Result<Outcome, ReleaseError> {
    if !preview_dir.is_dir() {
        return Err(ReleaseError::NoPreview);
    }
    let before = hash_slot(site_dir)?;
    if dry_run {
        let changes = diff(&before, &hash_slot(preview_dir)?);
        return Ok(Outcome {
            release: None,
            target: None,
            changes,
        });
    }
    if store.ids()?.is_empty() {
        let live = store.store_slot(site_dir)?;
        store.record(Source::Baseline, None, Note::default(), live, now_ms)?;
    }
    let files = store.store_slot(preview_dir)?;
    let m = store.record(Source::Promote, None, note, files, now_ms)?;
    install(store, site_dir, &m.files)?;
    store.prune()?;
    Ok(Outcome {
        changes: diff(&before, &m.files),
        release: Some(m.summary()),
        target: None,
    })
}

/// Restore release `to` (default: the newest one before the current one) as
/// a new release.
pub fn rollback(
    store: &Store,
    site_dir: &Path,
    to: Option<u64>,
    dry_run: bool,
    now_ms: i64,
) -> Result<Outcome, ReleaseError> {
    let ids = store.ids()?;
    let target_id = match to {
        Some(id) => id,
        None => {
            let current = ids.last().copied().ok_or(ReleaseError::NothingBefore)?;
            ids.iter()
                .rev()
                .copied()
                .find(|&id| id < current)
                .ok_or(ReleaseError::NothingBefore)?
        }
    };
    let target = store.load(target_id)?;
    let before = hash_slot(site_dir)?;
    let changes = diff(&before, &target.files);
    if dry_run {
        return Ok(Outcome {
            release: None,
            target: Some(target.summary()),
            changes,
        });
    }
    let note = Note {
        message: target.message.clone(),
        git: target.git.clone(),
    };
    let m = store.record(
        Source::Rollback,
        Some(target_id),
        note,
        target.files.clone(),
        now_ms,
    )?;
    install(store, site_dir, &m.files)?;
    store.prune()?;
    Ok(Outcome {
        release: Some(m.summary()),
        target: Some(target.summary()),
        changes,
    })
}

/// Record live as it is as a new release.
pub fn snapshot(
    store: &Store,
    site_dir: &Path,
    note: Note,
    now_ms: i64,
) -> Result<Summary, ReleaseError> {
    let files = store.store_slot(site_dir)?;
    let m = store.record(Source::Snapshot, None, note, files, now_ms)?;
    store.prune()?;
    Ok(m.summary())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        crate::api::write_atomic(&p, body.as_bytes()).expect("write");
    }

    fn read(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).expect("read")
    }

    struct Site {
        _dir: tempfile::TempDir,
        live: PathBuf,
        preview: PathBuf,
        store: Store,
    }

    fn site() -> Site {
        let dir = tempfile::tempdir().expect("tempdir");
        let live = dir.path().join("s");
        let preview = live.join("preview");
        std::fs::create_dir_all(&preview).expect("mkdir");
        write(&live, "public/index.html", "v0");
        write(&live, "data/kv.sqlite", "kv");
        write(&live, ".env", "A=1");
        let store = Store::new(&live, u64::MAX);
        Site {
            _dir: dir,
            live,
            preview,
            store,
        }
    }

    fn promote_now(s: &Site, msg: &str) -> Outcome {
        let note = Note {
            message: Some(msg.into()),
            git: None,
        };
        promote(&s.store, &s.live, &s.preview, note, false, 1).expect("promote")
    }

    #[test]
    fn link_code_takes_only_code() {
        let s = site();
        write(&s.live, "server/x.js", "x");
        let other = s.live.join("copy");
        std::fs::create_dir(&other).expect("mkdir");
        link_code(&s.live, &other).expect("link");
        assert_eq!(read(&other, "public/index.html"), "v0");
        assert_eq!(read(&other, "server/x.js"), "x");
        assert!(!other.join("data").exists() && !other.join(".env").exists());
        assert!(!other.join("preview").exists());
    }

    #[test]
    fn first_promote_records_a_baseline_and_swaps_live() {
        let s = site();
        write(&s.preview, "public/index.html", "v1");
        write(&s.preview, "server/fn.js", "f");
        write(&s.preview, "data/kv.sqlite", "preview kv");
        let dry = promote(&s.store, &s.live, &s.preview, Note::default(), true, 1).expect("dry");
        assert!(dry.release.is_none());
        assert_eq!(dry.changes.added, ["server/fn.js"]);
        assert_eq!(dry.changes.changed, ["public/index.html"]);
        assert!(
            s.store.ids().expect("ids").is_empty(),
            "a dry run stores nothing"
        );

        let out = promote_now(&s, "first");
        assert_eq!(out.release.as_ref().map(|r| r.id), Some(2));
        assert_eq!(s.store.load(1).expect("baseline").source, Source::Baseline);
        let m = s.store.load(2).expect("v2");
        assert_eq!(
            (m.source, m.message.as_deref()),
            (Source::Promote, Some("first"))
        );
        assert_eq!(read(&s.live, "public/index.html"), "v1");
        assert_eq!(read(&s.live, "server/fn.js"), "f");
        // Live's data and secrets are untouched; the preview's data stays put.
        assert_eq!(read(&s.live, "data/kv.sqlite"), "kv");
        assert_eq!(read(&s.live, ".env"), "A=1");
        assert_eq!(read(&s.preview, "public/index.html"), "v1");
        assert!(!s.live.join(".next").exists() && !s.live.join(".old").exists());
        assert!(!s.store.differs(&s.live, &m.files).expect("differs"));
    }

    #[test]
    fn promote_without_a_preview_is_refused() {
        let s = site();
        std::fs::remove_dir_all(&s.preview).expect("rm");
        let e = promote(&s.store, &s.live, &s.preview, Note::default(), false, 1);
        assert!(matches!(e, Err(ReleaseError::NoPreview)));
    }

    #[test]
    fn rollback_appends_and_restores() {
        let s = site();
        write(&s.preview, "public/index.html", "v1");
        promote_now(&s, "one"); // 1 baseline, 2
        write(&s.preview, "public/index.html", "v2");
        write(&s.preview, "public/extra.js", "e");
        promote_now(&s, "two"); // 3
        let back = rollback(&s.store, &s.live, None, false, 2).expect("rollback");
        assert_eq!(back.target.as_ref().map(|t| t.id), Some(2));
        assert_eq!(back.release.as_ref().map(|r| r.id), Some(4));
        assert_eq!(back.changes.removed, ["public/extra.js"]);
        let m = s.store.load(4).expect("v4");
        assert_eq!((m.source, m.restored_from), (Source::Rollback, Some(2)));
        assert_eq!(read(&s.live, "public/index.html"), "v1");
        assert!(!s.live.join("public/extra.js").exists());
        // Rolling back again undoes the rollback.
        rollback(&s.store, &s.live, None, false, 3).expect("again");
        assert_eq!(read(&s.live, "public/index.html"), "v2");
        rollback(&s.store, &s.live, Some(1), false, 4).expect("to baseline");
        assert_eq!(read(&s.live, "public/index.html"), "v0");
        assert!(matches!(
            rollback(&s.store, &s.live, Some(99), false, 5),
            Err(ReleaseError::NotFound(99))
        ));
    }

    #[test]
    fn rollback_needs_an_earlier_release() {
        let s = site();
        assert!(matches!(
            rollback(&s.store, &s.live, None, false, 1),
            Err(ReleaseError::NothingBefore)
        ));
        snapshot(&s.store, &s.live, Note::default(), 1).expect("snapshot");
        assert!(matches!(
            rollback(&s.store, &s.live, None, false, 1),
            Err(ReleaseError::NothingBefore)
        ));
    }

    #[test]
    fn identical_files_share_one_object_and_writes_never_touch_objects() {
        let s = site();
        write(&s.preview, "public/a.txt", "same");
        write(&s.preview, "public/b.txt", "same");
        promote_now(&s, "x");
        let m = s.store.current().expect("current").expect("some");
        let hash = &m.files["public/a.txt"].sha256;
        assert_eq!(hash, &m.files["public/b.txt"].sha256);
        let obj = s.store.object_path(hash);
        // An upload to live after the promote replaces the file, not the blob.
        write(&s.live, "public/a.txt", "changed");
        assert_eq!(std::fs::read_to_string(&obj).expect("object"), "same");
        assert_eq!(hash_file(&obj).expect("hash"), *hash);
        assert!(s.store.differs(&s.live, &m.files).expect("differs"));
        assert_eq!(
            std::fs::metadata(&obj).expect("meta").permissions().mode() & 0o777,
            0o444
        );
    }

    #[test]
    fn live_edits_and_deletions_make_live_differ() {
        let s = site();
        let m = snapshot(&s.store, &s.live, Note::default(), 1).expect("snapshot");
        let files = s.store.load(m.id).expect("load").files;
        assert!(!s.store.differs(&s.live, &files).expect("clean"));
        write(&s.live, "cron/job.js", "j");
        assert!(s.store.differs(&s.live, &files).expect("added"));
        std::fs::remove_file(s.live.join("cron/job.js")).expect("rm");
        assert!(!s.store.differs(&s.live, &files).expect("clean again"));
        // Same size, different bytes, not linked: hashed.
        write(&s.live, "public/index.html", "v9");
        assert!(s.store.differs(&s.live, &files).expect("edited"));
    }

    #[test]
    fn retention_keeps_the_newest_and_sweeps_objects() {
        let s = site();
        for i in 0..(RETENTION + 3) {
            write(&s.preview, "public/index.html", &format!("version {i}"));
            promote_now(&s, &i.to_string());
        }
        let ids = s.store.ids().expect("ids");
        assert_eq!(ids.len(), RETENTION);
        assert_eq!(ids.last(), Some(&(RETENTION as u64 + 4)));
        let mut objects = 0;
        for d in std::fs::read_dir(s.store.objects()).expect("objects") {
            objects += std::fs::read_dir(d.expect("dir").path())
                .expect("ls")
                .count();
        }
        // One index.html per kept release; nothing else is left.
        assert_eq!(objects, RETENTION);
        assert!(matches!(s.store.load(1), Err(ReleaseError::NotFound(1))));
    }

    #[test]
    fn the_cap_refuses_before_live_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let live = dir.path().join("s");
        let preview = live.join("preview");
        write(&live, "public/index.html", "live");
        write(&preview, "public/index.html", &"x".repeat(100));
        let store = Store::new(&live, 50);
        let e = promote(&store, &live, &preview, Note::default(), false, 1);
        assert!(matches!(e, Err(ReleaseError::OverCap(50))), "{e:?}");
        assert_eq!(read(&live, "public/index.html"), "live");
        // The baseline (4 bytes) fit, so it was recorded.
        assert_eq!(store.ids().expect("ids"), [1]);
    }

    #[test]
    fn upload_temp_files_are_not_code() {
        let s = site();
        write(&s.live, "public/.x.js.0011.sp-upload", "partial");
        let files = hash_slot(&s.live).expect("hash");
        assert_eq!(files.keys().collect::<Vec<_>>(), ["public/index.html"]);
    }

    #[test]
    fn manifests_round_trip() {
        let s = site();
        let note = Note {
            message: Some("m".into()),
            git: Some(Git {
                commit: "abc1234".into(),
                dirty: true,
            }),
        };
        let m = snapshot(&s.store, &s.live, note, 7).expect("snapshot");
        let json = serde_json::to_value(s.store.load(m.id).expect("load")).expect("json");
        assert_eq!(json["source"], "snapshot");
        assert_eq!(json["createdAt"], 7);
        assert_eq!(json["restoredFrom"], serde_json::Value::Null);
        assert_eq!(json["git"]["commit"], "abc1234");
        assert_eq!(json["files"]["public/index.html"]["size"], 2);
    }
}
