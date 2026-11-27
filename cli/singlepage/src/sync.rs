//! The `watch` sync engine, independent of HTTP, the bundler and the
//! terminal so it can be tested with fakes.
//!
//! - Byte-for-byte files: everything under `public/ server/ cron/` except code
//!   entries, plus `singlepage.json` and `.env`. Each is described by a cheap
//!   signature (mtime, size). `reconcile` rescans and diffs against the
//!   baseline; a per-path worker serializes the transfers for one path and
//!   re-derives the action from the file system each time, so the latest
//!   write wins. The baseline starts empty (so the first pass uploads
//!   everything) and advances only on success, so failed transfers, the
//!   first pass's included, are retried on the next pass. A failure is
//!   logged once until the path succeeds or fails differently.
//! - A missing sync directory counts as "not present": nothing under it is
//!   uploaded or deleted until it exists again. `migrations/` is optional, so
//!   its absence isn't reported.
//! - Migrations (`migrations/*.sql`) are uploaded as files, in any order; once
//!   the last migration transfer in flight finishes, the engine asks the
//!   server to run the pending ones (`Uploader::migrate`), which it does in
//!   number order. Runs never overlap; a request during one runs one more.
//! - Code entries (`server/`, `cron/` JS/TS): bundled and uploaded at the
//!   `.js` path. Rebuilt only when one of the bundle's inputs changes,
//!   re-uploaded only when the bundle bytes change; a failed build is reported
//!   once and the last good bundle stays live; a deleted entry's bundle is
//!   removed. Passes never overlap; a request during a pass runs one more.
//! - Browser entries (JS/TS files directly in `client/`) are code entries
//!   whose bundle is uploaded under `public/` (`client/app.tsx` as
//!   `public/app.js`). Nothing else in `client/` is uploaded. `client/` is
//!   optional. An entry whose bundle would land on a file that exists in
//!   `public/` is reported and not built.
//!
//! Scanning skips names starting with `.` (files and directories) and
//! symlinks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use tokio::sync::{Notify, Semaphore};

use crate::project::{CONFIG, CREDS, ENV_FILE, SCAFFOLD_DIRS};
use crate::ui::Console;

pub use singlepage_bundler::{CLIENT_DIR, CODE_DIRS, bundled_path, is_code_entry};

/// The site's migrations directory.
pub const MIGRATIONS_DIR: &str = "migrations";
/// The directories `watch` syncs.
pub const SYNC_DIRS: [&str; 4] = [
    SCAFFOLD_DIRS[0],
    SCAFFOLD_DIRS[1],
    SCAFFOLD_DIRS[2],
    MIGRATIONS_DIR,
];
/// The directories `watch` watches: those it syncs, and the browser code it
/// bundles into `public/`.
pub const WATCH_DIRS: [&str; 5] = [
    SYNC_DIRS[0],
    SYNC_DIRS[1],
    SYNC_DIRS[2],
    SYNC_DIRS[3],
    CLIENT_DIR,
];
/// Sync directories a project usually doesn't have: not reported missing.
const OPTIONAL_DIRS: [&str; 1] = [MIGRATIONS_DIR];
/// Site-root files synced alongside them.
pub const EXTRA_FILES: [&str; 2] = [CONFIG, ENV_FILE];
/// At most this many transfers in flight.
pub const MAX_CONCURRENT: usize = 8;

/// Sends files to the server. `Err` is what follows `→` in the log line: the
/// HTTP status, or the transport error message.
pub trait Uploader: Send + Sync + 'static {
    fn put(&self, rel: &str, body: Vec<u8>) -> impl Future<Output = Result<(), String>> + Send;
    fn delete(&self, rel: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// Run the slot's pending migrations; `Ok` is the names that ran.
    fn migrate(&self) -> impl Future<Output = Result<Vec<String>, String>> + Send;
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

/// Why `.env` must not be synced, if it mustn't: it isn't a valid dotenv
/// file (as parsed by dotenvy), it defines `SINGLEPAGE_*` operator variables
/// (which would leak into the site's `ctx.env`), or it relies on `$VAR`
/// expansion, which the server doesn't do (it reads every `$` literally).
pub fn env_file_problem(text: &str) -> Option<String> {
    let mut operator_vars = Vec::new();
    let mut expanded = Vec::new();
    for entry in dotenvy::from_read_iter(text.as_bytes()) {
        match entry {
            Ok((name, value)) => {
                if name.starts_with("SINGLEPAGE_") {
                    operator_vars.push(name.clone());
                }
                expanded.push((name, value));
            }
            Err(e) => return Some(format!("it isn't a valid dotenv file: {e}")),
        }
    }
    if operator_vars.is_empty() {
        if literal_env(text).as_ref() != Some(&expanded) {
            return Some(format!(
                "the server reads `$` literally (no $VAR expansion), so a value with `$` outside single quotes wouldn't be what dotenv tools show; single-quote it (NAME='a$b') in {ENV_FILE}"
            ));
        }
        return None;
    }
    Some(format!(
        "it defines operator variables that would leak to the site:\n{}\n    Move SINGLEPAGE_* out of {ENV_FILE} (into ./{CREDS} or your shell environment); keep only site secrets in {ENV_FILE}.",
        operator_vars
            .iter()
            .map(|n| format!("      {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// The `.env` entries as the server reads them: dotenvy's syntax with every
/// `$` kept as written. `None` if that reading fails.
fn literal_env(text: &str) -> Option<Vec<(String, String)>> {
    const DOLLAR: char = '\u{FDD0}';
    if text.contains(DOLLAR) {
        return None;
    }
    let restore = |s: String| s.replace(DOLLAR, "$");
    dotenvy::from_read_iter(text.replace('$', &DOLLAR.to_string()).as_bytes())
        .map(|e| e.map(|(k, v)| (restore(k), restore(v))))
        .collect::<Result<_, _>>()
        .ok()
}

#[derive(Default)]
struct FileState {
    snapshot: HashMap<String, Sig>,
    dirty: HashSet<String>,
    running: HashSet<String>,
}

/// One scan of the project.
pub struct Scan {
    /// Byte-for-byte synced files with their signatures.
    pub files: HashMap<String, Sig>,
    /// Sync directories that couldn't be read (usually: don't exist).
    pub absent: Vec<&'static str>,
}

impl Scan {
    /// Whether `rel` lies in a directory this scan couldn't see.
    fn hides(&self, rel: &str) -> bool {
        under_any(rel, &self.absent)
    }
}

fn under_any(rel: &str, dirs: &[&str]) -> bool {
    dirs.iter()
        .any(|d| rel.strip_prefix(d).is_some_and(|r| r.starts_with('/')))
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
    /// uploaded path -> the entry it was built from
    source: HashMap<String, String>,
    built: HashMap<String, BuiltEntry>,
    /// entry -> last error shown (no repeats)
    reported: HashMap<String, String>,
}

#[derive(Default)]
struct PassState {
    running: bool,
    again: bool,
}

/// Migration runs: `wanted` is set when one should start (again).
#[derive(Default)]
struct MigrateState {
    running: bool,
    wanted: bool,
}

/// Whether the server has exactly the local migration files (`local`;
/// `None`: the directory can't be read, so nothing there is synced and the
/// server's files stand): each uploaded as it is now, and none it still has
/// that was deleted here.
fn migrations_synced(
    local: &Option<HashMap<String, Sig>>,
    snapshot: &HashMap<String, Sig>,
) -> bool {
    let Some(local) = local else {
        return true;
    };
    local
        .iter()
        .all(|(rel, sig)| snapshot.get(rel) == Some(sig))
        && snapshot
            .keys()
            .filter(|rel| is_migration(rel))
            .all(|rel| local.contains_key(rel))
}

fn is_migration(rel: &str) -> bool {
    rel.strip_prefix(MIGRATIONS_DIR)
        .is_some_and(|r| r.starts_with('/'))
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
    migrate: Mutex<MigrateState>,
    /// path -> the last transfer error logged for it (no repeats)
    failing: Mutex<HashMap<String, String>>,
    /// Sync directories reported missing (reported again once back).
    missing: Mutex<HashSet<&'static str>>,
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
            migrate: Mutex::default(),
            failing: Mutex::default(),
            missing: Mutex::default(),
            progress: Notify::new(),
        })
    }

    pub fn console(&self) -> &C {
        &self.con
    }

    /// Scan the project: every byte-for-byte synced file with its signature
    /// (code entries are left out: the code sync bundles and uploads them),
    /// and the sync directories that are missing. A directory going missing
    /// or coming back is logged once.
    pub fn scan(&self) -> Scan {
        let mut files = HashMap::new();
        let mut add = |rel: String| {
            if let Ok(m) = std::fs::metadata(self.project.join(&rel))
                && m.is_file()
            {
                files.insert(rel, sig_of(&m));
            }
        };
        let mut absent = Vec::new();
        for dir in SYNC_DIRS {
            match scan_dir(&self.project, dir) {
                Ok(found) => {
                    if lock(&self.missing).remove(dir) {
                        self.con.out(&format!("  ✓ {dir}/ is back"));
                    }
                    found
                        .into_iter()
                        .filter(|rel| !is_code_entry(rel))
                        .for_each(&mut add);
                }
                Err(e) => {
                    absent.push(dir);
                    let quiet = OPTIONAL_DIRS.contains(&dir) && e.kind() == io::ErrorKind::NotFound;
                    if !quiet && lock(&self.missing).insert(dir) {
                        let why = match e.kind() {
                            io::ErrorKind::NotFound => "doesn't exist".to_string(),
                            io::ErrorKind::NotADirectory => "isn't a directory".to_string(),
                            _ => format!("can't be read ({e})"),
                        };
                        self.con.err(&format!(
                            "  ! {dir}/ {why}: skipping it, and leaving its files on the server"
                        ));
                    }
                }
            }
        }
        for f in EXTRA_FILES {
            add(f.to_string());
        }
        Scan { files, absent }
    }

    /// The byte-for-byte files the next pass would upload, sorted (code
    /// entries are left out; see `upload_count`).
    pub fn local_files(&self) -> Vec<String> {
        let mut files: Vec<String> = self.scan().files.into_keys().collect();
        files.sort();
        files
    }

    /// How many files a full pass uploads: the byte-for-byte files plus the
    /// code entries it bundles.
    pub fn upload_count(&self) -> usize {
        self.scan().files.len() + self.code_entries().0.len()
    }

    /// One full pass: reconcile, then wait for it and a code pass to finish.
    pub async fn sync_once(self: &Arc<Self>) {
        self.reconcile();
        self.sync_code().await;
        self.settled().await;
    }

    /// Log a failed transfer, unless it failed the same way last time.
    fn failed(&self, rel: &str, message: String) {
        let mut failing = lock(&self.failing);
        if failing.get(rel) != Some(&message) {
            self.con.err(&message);
            failing.insert(rel.to_string(), message);
        }
    }

    fn succeeded(&self, rel: &str, message: String) {
        lock(&self.failing).remove(rel);
        self.con.out(&message);
    }

    /// Whether the sync directory holding `rel` exists (always true for the
    /// site-root files).
    fn dir_present(&self, rel: &str) -> bool {
        match rel.split_once('/') {
            Some((dir, _)) => self.project.join(dir).is_dir(),
            None => true,
        }
    }

    /// The `.env` guard: refuse to sync operator vars. True = skip the file.
    fn env_sync_blocked(&self, rel: &str) -> bool {
        if rel != ENV_FILE {
            return false;
        }
        let Ok(Some(text)) = crate::project::read_text(self.project.join(rel)) else {
            return false; // vanished or unreadable: the normal paths report it
        };
        let Some(problem) = env_file_problem(&text) else {
            return false;
        };
        self.con
            .err(&format!("  ✗ not syncing {ENV_FILE}: {problem}"));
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
                        self.failed(rel, format!("  ✗ upload {rel} → {e}"));
                        return false;
                    }
                }
            }
        };
        match self.up.put(rel, body).await {
            Ok(()) => {
                self.succeeded(rel, format!("  ↑ {label}"));
                true
            }
            Err(e) => {
                self.failed(rel, format!("  ✗ upload {label} → {e}"));
                false
            }
        }
    }

    async fn delete_path(&self, rel: &str) -> bool {
        match self.up.delete(rel).await {
            Ok(()) => {
                self.succeeded(rel, format!("  ✗ {rel} (deleted)"));
                true
            }
            Err(e) => {
                self.failed(rel, format!("  ✗ delete {rel} → {e}"));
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
                // Its directory vanished meanwhile: not a deletion.
                Err(_) if !self.dir_present(&rel) => continue,
                // A browser entry's bundle goes there now: the code pass
                // uploads over it, so the file isn't deleted from under it.
                Err(e) if e.kind() == io::ErrorKind::NotFound && self.is_bundle_output(&rel) => {
                    lock(&self.files).snapshot.remove(&rel);
                    continue;
                }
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
        // Read before taking the lock (it is file-system work).
        let local = is_migration(&rel).then(|| self.local_migrations());
        let run_migrations = {
            let mut f = lock(&self.files);
            f.running.remove(&rel);
            // The last migration transfer in flight starts a run, so the
            // server sees every file of a burst before it runs them. And
            // only once every local migration is on the server as it is
            // here: after a failed upload the server would otherwise run
            // the later files without the earlier one, which it then
            // refuses as out of order. The failed file's retry, when it
            // succeeds, starts the run instead.
            let wanted = local.is_some_and(|local| {
                !f.running
                    .iter()
                    .chain(f.dirty.iter())
                    .any(|r| is_migration(r))
                    && migrations_synced(&local, &f.snapshot)
            });
            if wanted {
                lock(&self.migrate).wanted = true;
            }
            wanted
        };
        if run_migrations {
            self.run_migrations().await;
        }
        self.progress.notify_waiters();
    }

    /// The local migration files with their signatures, or `None` when
    /// `migrations/` can't be read (then nothing under it is synced either,
    /// so the server's files are the ones it has).
    fn local_migrations(&self) -> Option<HashMap<String, Sig>> {
        let files = scan_dir(&self.project, MIGRATIONS_DIR).ok()?;
        Some(
            files
                .into_iter()
                .filter_map(|rel| {
                    let m = std::fs::metadata(self.project.join(&rel)).ok()?;
                    Some((rel, sig_of(&m)))
                })
                .collect(),
        )
    }

    /// Ask the server to run pending migrations, until no run is wanted. If
    /// a run is going, it picks up the request.
    async fn run_migrations(&self) {
        {
            let mut m = lock(&self.migrate);
            if m.running {
                return;
            }
            m.running = true;
        }
        loop {
            lock(&self.migrate).wanted = false;
            match self.up.migrate().await {
                Ok(ran) => {
                    lock(&self.failing).remove(MIGRATIONS_DIR);
                    for name in ran {
                        self.con.out(&format!("  ✓ ran {MIGRATIONS_DIR}/{name}"));
                    }
                }
                Err(e) => self.failed(
                    MIGRATIONS_DIR,
                    format!("  ✗ migrations → {e}\n      (the files stay uploaded; fix the file and save to run it again)"),
                ),
            }
            let mut m = lock(&self.migrate);
            if !m.wanted {
                m.running = false;
                break;
            }
        }
    }

    /// Rescan, diff against the baseline, and start workers for what differs;
    /// also kicks off a code pass. Returns once the work is started.
    pub fn reconcile(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.sync_code().await });
        let cur = self.scan();
        let mut todo = Vec::new();
        {
            let mut f = lock(&self.files);
            for (rel, sig) in &cur.files {
                if f.snapshot.get(rel) != Some(sig) {
                    todo.push(rel.clone());
                }
            }
            for rel in f.snapshot.keys() {
                if !cur.files.contains_key(rel) && !cur.hides(rel) {
                    todo.push(rel.clone()); // deleted locally
                }
            }
            f.dirty.extend(todo.iter().cloned());
        }
        for rel in todo {
            tokio::spawn(self.clone().pump(rel));
        }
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
            } || lock(&self.pass).running
                || {
                    let m = lock(&self.migrate);
                    m.running || m.wanted
                };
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

    /// Whether a code entry's bundle is uploaded as `rel`.
    fn is_bundle_output(&self, rel: &str) -> bool {
        self.code_entries()
            .0
            .iter()
            .any(|entry| bundled_path(entry) == rel)
    }

    /// The code entries, sorted, and the code directories that are missing.
    fn code_entries(&self) -> (Vec<String>, Vec<&'static str>) {
        let mut entries = Vec::new();
        let mut absent = Vec::new();
        for dir in CODE_DIRS {
            match scan_dir(&self.project, dir) {
                Ok(found) => entries.extend(found.into_iter().filter(|rel| is_code_entry(rel))),
                Err(_) => absent.push(dir),
            }
        }
        entries.sort();
        (entries, absent)
    }

    fn report(&self, rel: &str, error: &str) {
        let mut code = lock(&self.code);
        if code.reported.get(rel).map(String::as_str) == Some(error) {
            return;
        }
        code.reported.insert(rel.to_string(), error.to_string());
        drop(code);
        let indented: Vec<String> = error.lines().map(|l| format!("      {l}")).collect();
        self.con.err(&format!(
            "  ✗ build {rel} failed; the last good version stays on the server:\n{}",
            indented.join("\n")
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
            let mut code = lock(&self.code);
            code.source.insert(out.clone(), rel);
            code.uploaded.insert(out, h);
        }
    }

    async fn code_pass(self: &Arc<Self>) {
        let (entries, absent) = self.code_entries();
        let mut by_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rel in entries {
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
            } else if !is_code_entry(out) && self.project.join(out).is_file() {
                // A browser entry's bundle would replace a file of public/.
                self.report(
                    out,
                    &format!(
                        "{} and {out} would both upload as {out}; rename one",
                        sources[0]
                    ),
                );
            } else {
                set.spawn(self.clone().sync_entry(sources[0].clone(), out.clone()));
            }
        }
        while set.join_next().await.is_some() {}
        // Entries deleted locally (not just out of sight): remove their bundles.
        let mut gone: Vec<String> = {
            let code = lock(&self.code);
            code.uploaded
                .keys()
                .filter(|o| {
                    let source = code.source.get(*o).unwrap_or(o);
                    !by_out.contains_key(*o) && !under_any(source, &absent)
                })
                .cloned()
                .collect()
        };
        gone.sort();
        for out in gone {
            let ok = {
                let _permit = self.sem.acquire().await;
                self.delete_path(&out).await
            };
            if ok {
                let mut code = lock(&self.code);
                code.uploaded.remove(&out);
                code.source.remove(&out);
            }
        }
        lock(&self.code)
            .built
            .retain(|rel, _| by_out.contains_key(&bundled_path(rel)));
    }
}

#[cfg(test)]
mod tests;
