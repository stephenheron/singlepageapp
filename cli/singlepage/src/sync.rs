//! The `watch` sync engine (src/cli.ts `snapshotFiles`, `pump`, `reconcile`
//! and `makeCodeSync`), independent of HTTP, the bundler and the terminal so
//! it can be tested with fakes.
//!
//! - Byte-for-byte files: everything under `public/ server/ cron/` except code
//!   entries, plus `singlepage.json` and `.env`. Each is described by a cheap
//!   signature (mtime, size). `reconcile` rescans and diffs against the
//!   baseline; a per-path worker serializes the transfers for one path and
//!   re-derives the action from the file system each time, so the latest
//!   write wins. The baseline advances only on success, so failures retry.
//! - Code entries (`server/`, `cron/` JS/TS): bundled and uploaded at the
//!   `.js` path. Rebuilt only when one of the bundle's inputs changes,
//!   re-uploaded only when the bundle bytes change; a failed build is reported
//!   once and the last good bundle stays live; a deleted entry's bundle is
//!   removed. Passes never overlap; a request during a pass runs one more.
//!
//! Scanning follows `Bun.Glob("**/*").scan({ onlyFiles: true })`: names
//! starting with `.` (files and directories) are skipped, and so are symlinks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use tokio::sync::{Notify, Semaphore};

use crate::js;
use crate::project::{CONFIG, CREDS, ENV_FILE, SCAFFOLD_DIRS};
use crate::ui::Console;

pub use singlepage_bundler::{CODE_DIRS, bundled_path, is_code_entry};

/// The directories `watch` syncs.
pub const SYNC_DIRS: [&str; 3] = SCAFFOLD_DIRS;
/// Site-root files synced alongside them.
pub const EXTRA_FILES: [&str; 2] = [CONFIG, ENV_FILE];
/// At most this many transfers in flight.
pub const MAX_CONCURRENT: usize = 8;

/// Sends files to the server. `Err` is what follows `→` in the log line: the
/// HTTP status, or the transport error message.
pub trait Uploader: Send + Sync + 'static {
    fn put(&self, rel: &str, body: Vec<u8>) -> impl Future<Output = Result<(), String>> + Send;
    fn delete(&self, rel: &str) -> impl Future<Output = Result<(), String>> + Send;
}

/// A successful build.
pub struct Built {
    pub code: String,
    /// Files the bundle was built from (absolute, or relative to the project).
    pub inputs: Vec<PathBuf>,
}

/// Bundles one entry. Blocking; called on a blocking thread.
pub trait Bundler: Send + Sync + 'static {
    fn bundle(&self, rel: &str, project: &Path) -> Result<Built, String>;
}

/// The real bundler (Rolldown).
pub struct Rolldown;

impl Bundler for Rolldown {
    fn bundle(&self, rel: &str, project: &Path) -> Result<Built, String> {
        singlepage_bundler::bundle_entry(rel, project)
            .map(|b| Built {
                code: b.code,
                inputs: b.inputs,
            })
            .map_err(|e| e.message)
    }
}

/// A change signature: (mtime, size).
pub type Sig = (Option<SystemTime>, u64);

fn sig_of(m: &std::fs::Metadata) -> Sig {
    (m.modified().ok(), m.len())
}

/// A sync directory could not be scanned. The Bun CLI dies on this (an
/// unhandled ENOENT from the glob), and so does `watch`.
#[derive(Debug)]
pub struct ScanError {
    pub dir: &'static str,
    pub error: io::Error,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.error.kind() {
            io::ErrorKind::NotFound => {
                write!(f, "ENOENT: no such file or directory, open '{}'", self.dir)
            }
            io::ErrorKind::NotADirectory => {
                write!(f, "ENOTDIR: not a directory, open '{}'", self.dir)
            }
            _ => write!(f, "{}: {}", self.dir, self.error),
        }
    }
}

/// Every regular, non-hidden, non-symlink file under `project/dir`, as
/// `dir/...` paths. Errors below the top directory are skipped.
pub fn scan_dir(project: &Path, dir: &str) -> io::Result<Vec<String>> {
    fn walk(abs: &Path, rel: &str, out: &mut Vec<String>, top: bool) -> io::Result<()> {
        let rd = match std::fs::read_dir(abs) {
            Ok(rd) => rd,
            Err(e) if top => return Err(e),
            Err(_) => return Ok(()),
        };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let child = format!("{rel}/{name}");
            if ft.is_dir() {
                walk(&e.path(), &child, out, false)?;
            } else if ft.is_file() {
                out.push(child);
            }
        }
        Ok(())
    }
    let abs = project.join(dir);
    if !std::fs::metadata(&abs)?.is_dir() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory));
    }
    let mut out = Vec::new();
    walk(&abs, dir, &mut out, true)?;
    Ok(out)
}

/// Names of the `SINGLEPAGE_*` variables a `.env` defines (empty = safe).
pub fn env_operator_vars(text: &str) -> Vec<String> {
    text.split('\n')
        .map(js::trim)
        .filter_map(|l| {
            // /^(export\s+)?SINGLEPAGE_[A-Za-z0-9_]*\s*=/
            let mut rest = l;
            if let Some(r) = l.strip_prefix("export")
                && r.starts_with(js::is_js_space)
            {
                rest = r.trim_start_matches(js::is_js_space);
            }
            let name = rest.strip_prefix("SINGLEPAGE_")?;
            let ident = name
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(name.len());
            if !name[ident..]
                .trim_start_matches(js::is_js_space)
                .starts_with('=')
            {
                return None;
            }
            // l.replace(/^export\s+/, "").split("=")[0].trim()
            let stripped = match l.strip_prefix("export") {
                Some(r) if r.starts_with(js::is_js_space) => r.trim_start_matches(js::is_js_space),
                _ => l,
            };
            Some(js::trim(stripped.split('=').next().unwrap_or("")).to_string())
        })
        .collect()
}

#[derive(Default)]
struct FileState {
    snapshot: HashMap<String, Sig>,
    dirty: HashSet<String>,
    running: HashSet<String>,
}

#[derive(Clone)]
struct BuiltEntry {
    hash: u64,
    inputs: Vec<(PathBuf, Option<SystemTime>)>,
}

#[derive(Default)]
struct CodeState {
    /// uploaded path -> hash of the bundle on the server
    uploaded: HashMap<String, u64>,
    built: HashMap<String, BuiltEntry>,
    /// entry -> last error shown (no repeats)
    reported: HashMap<String, String>,
}

#[derive(Default)]
struct PassState {
    running: bool,
    again: bool,
}

pub struct Engine<U, B, C> {
    project: PathBuf,
    up: U,
    bundler: B,
    con: C,
    sem: Semaphore,
    files: Mutex<FileState>,
    code: Mutex<CodeState>,
    pass: Mutex<PassState>,
    /// Signalled whenever a path worker or a code pass finishes.
    progress: Notify,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn hash(code: &str) -> u64 {
    // Only compared within one run.
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    h.finish()
}

impl<U: Uploader, B: Bundler, C: Console> Engine<U, B, C> {
    pub fn new(project: PathBuf, up: U, bundler: B, con: C) -> Arc<Self> {
        Arc::new(Engine {
            project,
            up,
            bundler,
            con,
            sem: Semaphore::new(MAX_CONCURRENT),
            files: Mutex::default(),
            code: Mutex::default(),
            pass: Mutex::default(),
            progress: Notify::new(),
        })
    }

    pub fn console(&self) -> &C {
        &self.con
    }

    /// Every byte-for-byte synced file with its signature. Code entries are
    /// left out: the code sync bundles and uploads them.
    pub fn snapshot_files(&self) -> Result<HashMap<String, Sig>, ScanError> {
        let mut map = HashMap::new();
        let mut add = |rel: String| {
            if let Ok(m) = std::fs::metadata(self.project.join(&rel))
                && m.is_file()
            {
                map.insert(rel, sig_of(&m));
            }
        };
        for dir in SYNC_DIRS {
            for rel in scan_dir(&self.project, dir).map_err(|error| ScanError { dir, error })? {
                if !is_code_entry(&rel) {
                    add(rel);
                }
            }
        }
        for f in EXTRA_FILES {
            add(f.to_string());
        }
        Ok(map)
    }

    /// Take the initial snapshot; it becomes the baseline whether or not the
    /// initial uploads succeed (as in the Bun CLI). Returns the files, sorted.
    pub fn start(&self) -> Result<Vec<String>, ScanError> {
        let snap = self.snapshot_files()?;
        let mut files: Vec<String> = snap.keys().cloned().collect();
        files.sort();
        lock(&self.files).snapshot = snap;
        Ok(files)
    }

    /// Upload `files` (the initial full upload), at most MAX_CONCURRENT at once.
    pub async fn upload_all(self: &Arc<Self>, files: Vec<String>) {
        let mut set = tokio::task::JoinSet::new();
        for rel in files {
            let me = self.clone();
            set.spawn(async move {
                let _permit = me.sem.acquire().await;
                me.upload_path(&rel, None).await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// The `.env` guard: refuse to sync operator vars. True = skip the file.
    fn env_sync_blocked(&self, rel: &str) -> bool {
        if rel != ENV_FILE {
            return false;
        }
        let Some(text) = crate::project::read_text(self.project.join(rel)) else {
            return false; // vanished: the normal delete path handles it
        };
        let bad = env_operator_vars(&text);
        if bad.is_empty() {
            return false;
        }
        self.con.err(&format!(
            "  ✗ refusing to sync {ENV_FILE} — it defines operator vars that would leak to the site:\n{}\n    Move SINGLEPAGE_* out of {ENV_FILE} (use ./{CREDS} or your shell env); keep only site secrets in {ENV_FILE}.",
            bad.iter().map(|n| format!("      {n}")).collect::<Vec<_>>().join("\n")
        ));
        true
    }

    /// Upload `rel`: the local file, or `bundle = (code, label)`.
    async fn upload_path(&self, rel: &str, bundle: Option<(String, String)>) -> bool {
        let (body, label) = match bundle {
            Some((code, label)) => (code.into_bytes(), label),
            None => {
                // Skip (but treat as reconciled) an unsafe .env so we don't retry-spam.
                if self.env_sync_blocked(rel) {
                    return true;
                }
                match std::fs::read(self.project.join(rel)) {
                    Ok(b) => (b, rel.to_string()),
                    Err(e) => {
                        self.con.err(&format!("  ✗ upload {rel} → {e}"));
                        return false;
                    }
                }
            }
        };
        match self.up.put(rel, body).await {
            Ok(()) => {
                self.con.out(&format!("  ↑ {label}"));
                true
            }
            Err(e) => {
                self.con.err(&format!("  ✗ upload {label} → {e}"));
                false
            }
        }
    }

    async fn delete_path(&self, rel: &str) -> bool {
        match self.up.delete(rel).await {
            Ok(()) => {
                self.con.out(&format!("  ✗ {rel} (deleted)"));
                true
            }
            Err(e) => {
                self.con.err(&format!("  ✗ delete {rel} → {e}"));
                false
            }
        }
    }

    /// Per-path worker: serializes transfers for `rel`.
    async fn pump(self: Arc<Self>, rel: String) {
        if !lock(&self.files).running.insert(rel.clone()) {
            return;
        }
        loop {
            if !lock(&self.files).dirty.remove(&rel) {
                break;
            }
            let sig = match std::fs::metadata(self.project.join(&rel)) {
                Ok(m) if m.is_dir() => continue, // dir events carry no content
                Ok(m) => Some(sig_of(&m)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => {
                    self.con.err(&format!("  ! stat {rel}: {e}"));
                    continue;
                }
            };
            let ok = {
                let _permit = self.sem.acquire().await;
                match sig {
                    Some(_) => self.upload_path(&rel, None).await,
                    None => self.delete_path(&rel).await,
                }
            };
            if ok {
                let mut f = lock(&self.files);
                match sig {
                    Some(s) => f.snapshot.insert(rel.clone(), s),
                    None => f.snapshot.remove(&rel),
                };
            }
        }
        lock(&self.files).running.remove(&rel);
        self.progress.notify_waiters();
    }

    /// Rescan, diff against the baseline, and start workers for what differs;
    /// also kicks off a code pass. Returns once the work is started.
    pub fn reconcile(self: &Arc<Self>) -> Result<(), ScanError> {
        let me = self.clone();
        tokio::spawn(async move { me.sync_code().await });
        let cur = self.snapshot_files()?;
        let mut todo = Vec::new();
        {
            let mut f = lock(&self.files);
            for (rel, sig) in &cur {
                if f.snapshot.get(rel) != Some(sig) {
                    todo.push(rel.clone());
                }
            }
            for rel in f.snapshot.keys() {
                if !cur.contains_key(rel) {
                    todo.push(rel.clone()); // deleted locally
                }
            }
            f.dirty.extend(todo.iter().cloned());
        }
        for rel in todo {
            tokio::spawn(self.clone().pump(rel));
        }
        Ok(())
    }

    /// Wait until no path worker and no code pass is running.
    pub async fn settled(&self) {
        loop {
            let notified = self.progress.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let busy = {
                let f = lock(&self.files);
                !f.running.is_empty() || !f.dirty.is_empty()
            } || lock(&self.pass).running;
            if !busy {
                return;
            }
            notified.await;
        }
    }

    // --- code sync ------------------------------------------------------------------

    /// Run a code pass. If one is running, schedule one more after it and
    /// wait for that to finish.
    pub async fn sync_code(self: &Arc<Self>) {
        let already_running = {
            let mut p = lock(&self.pass);
            let was = p.running;
            if was {
                p.again = true;
            }
            p.running = true;
            was
        };
        if already_running {
            loop {
                let notified = self.progress.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !lock(&self.pass).running {
                    return;
                }
                notified.await;
            }
        }
        loop {
            lock(&self.pass).again = false;
            self.code_pass().await;
            let mut p = lock(&self.pass);
            if !p.again {
                p.running = false;
                break;
            }
        }
        self.progress.notify_waiters();
    }

    fn code_entries(&self) -> Vec<String> {
        let mut out: Vec<String> = CODE_DIRS
            .iter()
            .flat_map(|d| scan_dir(&self.project, d).unwrap_or_default())
            .filter(|rel| is_code_entry(rel))
            .collect();
        out.sort();
        out
    }

    fn report(&self, rel: &str, error: &str) {
        let mut code = lock(&self.code);
        if code.reported.get(rel).map(String::as_str) == Some(error) {
            return;
        }
        code.reported.insert(rel.to_string(), error.to_string());
        drop(code);
        self.con.err(&format!(
            "  ✗ build {rel} — keeping the last good version on the server:\n{}",
            js::indent_lines(error, "      ")
        ));
    }

    fn inputs_changed(inputs: &[(PathBuf, Option<SystemTime>)]) -> bool {
        inputs.iter().any(|(path, mtime)| {
            std::fs::metadata(path).map_or(true, |m| m.modified().ok() != *mtime)
        })
    }

    async fn sync_entry(self: Arc<Self>, rel: String, out: String) {
        let prev = lock(&self.code).built.get(&rel).cloned();
        if let Some(prev) = prev
            && lock(&self.code).uploaded.get(&out) == Some(&prev.hash)
            && !Self::inputs_changed(&prev.inputs)
        {
            return;
        }

        let me = self.clone();
        let rel2 = rel.clone();
        let res = tokio::task::spawn_blocking(move || me.bundler.bundle(&rel2, &me.project))
            .await
            .unwrap_or_else(|e| Err(format!("{rel}: internal bundler error: {e}")));
        let built = match res {
            Ok(b) => b,
            Err(error) => {
                lock(&self.code).built.remove(&rel); // retried every pass until it builds
                return self.report(&rel, &error);
            }
        };
        if lock(&self.code).reported.remove(&rel).is_some() {
            self.con.out(&format!("  ✓ build {rel} fixed"));
        }
        let inputs = built
            .inputs
            .iter()
            .filter_map(|p| {
                let p = if p.is_absolute() {
                    p.clone()
                } else {
                    self.project.join(p)
                };
                // Missing = generated/virtual input: nothing to watch.
                let m = std::fs::metadata(&p).ok()?;
                Some((p, m.modified().ok()))
            })
            .collect();
        let h = hash(&built.code);
        {
            let mut code = lock(&self.code);
            code.built
                .insert(rel.clone(), BuiltEntry { hash: h, inputs });
            if code.uploaded.get(&out) == Some(&h) {
                return;
            }
        }
        let label = if out == rel {
            format!("{out} (bundled)")
        } else {
            format!("{out} (bundled from {rel})")
        };
        let ok = {
            let _permit = self.sem.acquire().await;
            self.upload_path(&out, Some((built.code, label))).await
        };
        if ok {
            lock(&self.code).uploaded.insert(out, h);
        }
    }

    async fn code_pass(self: &Arc<Self>) {
        let mut by_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rel in self.code_entries() {
            by_out.entry(bundled_path(&rel)).or_default().push(rel);
        }
        let mut set = tokio::task::JoinSet::new();
        for (out, sources) in &by_out {
            if sources.len() > 1 {
                self.report(
                    out,
                    &format!(
                        "{} would both upload as {out}; rename one",
                        sources.join(" and ")
                    ),
                );
            } else {
                set.spawn(self.clone().sync_entry(sources[0].clone(), out.clone()));
            }
        }
        while set.join_next().await.is_some() {}
        // Entries deleted locally: remove their bundles from the server.
        let mut gone: Vec<String> = lock(&self.code)
            .uploaded
            .keys()
            .filter(|o| !by_out.contains_key(*o))
            .cloned()
            .collect();
        gone.sort();
        for out in gone {
            let ok = {
                let _permit = self.sem.acquire().await;
                self.delete_path(&out).await
            };
            if ok {
                lock(&self.code).uploaded.remove(&out);
            }
        }
        lock(&self.code)
            .built
            .retain(|rel, _| by_out.contains_key(&bundled_path(rel)));
    }
}

#[cfg(test)]
mod tests;
