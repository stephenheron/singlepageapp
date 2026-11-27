//! Sync-engine tests with a fake uploader and a fake bundler.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use super::*;

#[derive(Default)]
struct Log {
    out: Mutex<Vec<String>>,
    err: Mutex<Vec<String>>,
}

#[derive(Clone, Default)]
struct Cap(Arc<Log>);

impl Console for Cap {
    fn out(&self, t: &str) {
        lock(&self.0.out).push(t.to_string());
    }
    fn err(&self, t: &str) {
        lock(&self.0.err).push(t.to_string());
    }
}

impl Cap {
    fn take(&self) -> (Vec<String>, Vec<String>) {
        let mut o = std::mem::take(&mut *lock(&self.0.out));
        let mut e = std::mem::take(&mut *lock(&self.0.err));
        o.sort();
        e.sort();
        (o, e)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Put(String, String),
    Delete(String),
    /// A migration run, with the files it ran.
    Migrate(Vec<String>),
}

#[derive(Clone, Default)]
struct FakeUp {
    calls: Arc<Mutex<Vec<Call>>>,
    /// Paths whose next request fails (once each).
    fail_once: Arc<Mutex<HashSet<String>>>,
    /// Paths whose requests fail until removed from here.
    failing: Arc<Mutex<HashSet<String>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    /// Migration files the fake server has (uploaded and not deleted).
    has: Arc<Mutex<HashSet<String>>>,
    /// Migration files the fake server has run.
    ran: Arc<Mutex<HashSet<String>>>,
    /// The next migration runs fail with this, until cleared.
    migrate_error: Arc<Mutex<Option<String>>>,
}

impl FakeUp {
    fn take(&self) -> Vec<Call> {
        let mut c = std::mem::take(&mut *lock(&self.calls));
        c.sort_by_key(|c| format!("{c:?}"));
        c
    }
    async fn record(&self, call: Call, rel: &str) -> Result<(), String> {
        let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(n, Ordering::SeqCst);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if lock(&self.fail_once).remove(rel) || lock(&self.failing).contains(rel) {
            return Err("500".into());
        }
        if let Some(name) = rel.strip_prefix("migrations/") {
            match &call {
                Call::Put(..) => lock(&self.has).insert(name.to_owned()),
                _ => lock(&self.has).remove(name),
            };
        }
        lock(&self.calls).push(call);
        Ok(())
    }
}

impl Uploader for FakeUp {
    async fn put(&self, rel: &str, body: Vec<u8>) -> Result<(), String> {
        let body = String::from_utf8_lossy(&body).into_owned();
        self.record(Call::Put(rel.into(), body), rel).await
    }
    async fn delete(&self, rel: &str) -> Result<(), String> {
        self.record(Call::Delete(rel.into()), rel).await
    }
    /// Runs every uploaded migration it hasn't run, in name order.
    async fn migrate(&self) -> Result<Vec<String>, String> {
        tokio::time::sleep(Duration::from_millis(2)).await;
        if let Some(e) = lock(&self.migrate_error).clone() {
            return Err(e);
        }
        let has: Vec<String> = lock(&self.has).iter().cloned().collect();
        let mut ran = lock(&self.ran);
        let mut now: Vec<String> = has.into_iter().filter(|n| ran.insert(n.clone())).collect();
        now.sort();
        lock(&self.calls).push(Call::Migrate(now.clone()));
        Ok(now)
    }
}

/// Bundles `entry` as its own text plus the text of every `import <path>`
/// line (project-relative); `ERROR` anywhere fails the build.
#[derive(Clone, Default)]
struct FakeBundler {
    builds: Arc<Mutex<Vec<String>>>,
}

impl FakeBundler {
    fn take(&self) -> Vec<String> {
        let mut b = std::mem::take(&mut *lock(&self.builds));
        b.sort();
        b
    }
}

impl Bundler for FakeBundler {
    fn bundle(&self, rel: &str, project: &Path) -> Result<Built, String> {
        lock(&self.builds).push(rel.to_string());
        let src = std::fs::read_to_string(project.join(rel)).map_err(|e| e.to_string())?;
        let mut code = format!("// {rel}\n");
        let mut inputs = vec![project.join(rel)];
        for line in src.lines() {
            if let Some(dep) = line.strip_prefix("import ") {
                let text = std::fs::read_to_string(project.join(dep)).map_err(|e| e.to_string())?;
                code.push_str(&text);
                inputs.push(PathBuf::from(dep)); // relative: the engine resolves it
            } else {
                code.push_str(line);
            }
        }
        if code.contains("ERROR") {
            return Err(format!("{rel}:1:1: bad thing\nsecond line"));
        }
        Ok(Built { code, inputs })
    }
}

struct T {
    dir: tempfile::TempDir,
    up: FakeUp,
    bundler: FakeBundler,
    con: Cap,
    engine: Arc<Engine<FakeUp, FakeBundler, Cap>>,
}

impl T {
    fn new() -> T {
        let dir = tempfile::tempdir().expect("tempdir");
        for d in SYNC_DIRS {
            std::fs::create_dir_all(dir.path().join(d)).expect("mkdir");
        }
        let (up, bundler, con) = (FakeUp::default(), FakeBundler::default(), Cap::default());
        let engine = Engine::new(
            dir.path().to_path_buf(),
            up.clone(),
            bundler.clone(),
            con.clone(),
        );
        T {
            dir,
            up,
            bundler,
            con,
            engine,
        }
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.dir.path().join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        let old = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
        std::fs::write(&p, text).expect("write");
        // Make sure the mtime moves even on coarse-grained file systems.
        if let Some(old) = old {
            let f = std::fs::File::options().write(true).open(&p).expect("open");
            f.set_modified(old + Duration::from_secs(1))
                .expect("set mtime");
        }
    }

    fn touch(&self, rel: &str) {
        let f = std::fs::File::options()
            .write(true)
            .open(self.dir.path().join(rel))
            .expect("open");
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .expect("set mtime");
    }

    fn rm(&self, rel: &str) {
        std::fs::remove_file(self.dir.path().join(rel)).expect("rm");
    }

    async fn initial(&self) -> Vec<String> {
        let files = self.engine.local_files();
        self.engine.sync_once().await;
        files
    }

    async fn reconcile(&self) {
        self.engine.sync_once().await;
    }

    fn rmdir(&self, rel: &str) {
        std::fs::remove_dir_all(self.dir.path().join(rel)).expect("rm -r");
    }
}

fn put(rel: &str, body: &str) -> Call {
    Call::Put(rel.into(), body.into())
}

#[tokio::test]
async fn initial_sync_skips_hidden_files_symlinks_and_other_dirs() {
    let t = T::new();
    t.write("public/index.html", "hi");
    t.write("public/sub/a.css", "a");
    t.write("public/.hidden", "no");
    t.write("public/.well-known/x.txt", "no");
    t.write("public/node_modules/pkg/i.js", "yes");
    t.write("server/data.json", "{}");
    t.write("server/types.d.ts", "declare const x: 1;");
    t.write("server/hello.ts", "export default 1");
    t.write("cron/job.js", "export default 2");
    t.write("singlepage.json", "{}");
    t.write("other/ignored.txt", "no");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        t.dir.path().join("public/index.html"),
        t.dir.path().join("public/link.html"),
    )
    .expect("symlink");

    let files = t.initial().await;
    assert_eq!(
        files,
        [
            "public/index.html",
            "public/node_modules/pkg/i.js",
            "public/sub/a.css",
            "server/data.json",
            "server/types.d.ts",
            "singlepage.json",
        ]
    );
    let calls = t.up.take();
    assert!(calls.contains(&put("public/index.html", "hi")));
    assert!(calls.contains(&put(
        "server/hello.js",
        "// server/hello.ts\nexport default 1"
    )));
    assert!(calls.contains(&put("cron/job.js", "// cron/job.js\nexport default 2")));
    assert_eq!(calls.len(), 8);
    let (out, err) = t.con.take();
    assert!(err.is_empty(), "{err:?}");
    assert!(out.contains(&"  ↑ server/hello.js (bundled from server/hello.ts)".to_string()));
    assert!(out.contains(&"  ↑ cron/job.js (bundled)".to_string()));
    assert!(out.contains(&"  ↑ public/index.html".to_string()));
}

#[tokio::test]
async fn a_missing_sync_dir_is_skipped_at_startup() {
    let t = T::new();
    t.rmdir("cron");
    t.write("public/a.txt", "a");
    assert_eq!(t.initial().await, ["public/a.txt"]);
    assert_eq!(t.up.take(), [put("public/a.txt", "a")]);
    let (_, err) = t.con.take();
    assert_eq!(
        err,
        ["  ! cron/ doesn't exist: skipping it, and leaving its files on the server"]
    );
}

#[tokio::test]
async fn a_vanished_sync_dir_keeps_its_remote_files_until_it_is_back() {
    let t = T::new();
    t.write("public/a.txt", "a");
    t.write("public/b.txt", "b");
    t.write("server/data.json", "{}");
    t.write("server/fn.ts", "F;");
    t.initial().await;
    t.up.take();
    t.con.take();

    // Both directories go away: nothing is deleted, each is reported once.
    t.rmdir("public");
    t.rmdir("server");
    t.reconcile().await;
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
    let (out, err) = t.con.take();
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(
        err,
        [
            "  ! public/ doesn't exist: skipping it, and leaving its files on the server",
            "  ! server/ doesn't exist: skipping it, and leaving its files on the server",
        ]
    );

    // public/ comes back with one file changed and one gone: normal sync.
    t.write("public/a.txt", "a2");
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            Call::Delete("public/b.txt".into()),
            put("public/a.txt", "a2")
        ]
    );
    let (out, err) = t.con.take();
    assert!(out.contains(&"  ✓ public/ is back".to_string()), "{out:?}");
    assert!(err.is_empty(), "{err:?}");

    // server/ comes back empty: its file and its bundle are deleted.
    std::fs::create_dir(t.dir.path().join("server")).expect("mkdir");
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            Call::Delete("server/data.json".into()),
            Call::Delete("server/fn.js".into())
        ]
    );
}

#[tokio::test]
async fn failed_initial_uploads_are_retried_on_the_next_pass() {
    let t = T::new();
    t.write("public/a.txt", "a");
    t.write("server/fn.ts", "F;");
    lock(&t.up.failing).insert("public/a.txt".into());
    lock(&t.up.failing).insert("server/fn.js".into());
    t.initial().await;
    assert_eq!(t.up.take(), []);
    lock(&t.up.failing).clear();
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            put("public/a.txt", "a"),
            put("server/fn.js", "// server/fn.ts\nF;")
        ]
    );
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
}

#[tokio::test]
async fn a_failing_transfer_is_logged_once_until_it_succeeds() {
    let t = T::new();
    t.write("public/a.txt", "a");
    lock(&t.up.failing).insert("public/a.txt".into());
    t.initial().await;
    t.reconcile().await;
    t.reconcile().await;
    assert_eq!(
        t.con.take(),
        (vec![], vec!["  ✗ upload public/a.txt → 500".into()])
    );
    lock(&t.up.failing).clear();
    t.reconcile().await;
    assert_eq!(t.con.take(), (vec!["  ↑ public/a.txt".into()], vec![]));
}

#[tokio::test]
async fn changes_new_files_and_deletes_are_propagated() {
    let t = T::new();
    t.write("public/a.txt", "1");
    t.write("public/b.txt", "1");
    t.initial().await;
    t.up.take();
    t.con.take();

    // Nothing changed: nothing sent.
    t.reconcile().await;
    assert_eq!(t.up.take(), []);

    t.write("public/a.txt", "2");
    t.write("public/new/dir/c.txt", "3");
    t.rm("public/b.txt");
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            Call::Delete("public/b.txt".into()),
            put("public/a.txt", "2"),
            put("public/new/dir/c.txt", "3"),
        ]
    );
    let (out, _) = t.con.take();
    assert_eq!(
        out,
        [
            "  ↑ public/a.txt",
            "  ↑ public/new/dir/c.txt",
            "  ✗ public/b.txt (deleted)"
        ]
    );
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
}

#[tokio::test]
async fn failed_transfers_are_retried_on_the_next_reconcile() {
    let t = T::new();
    t.initial().await;
    t.write("public/a.txt", "1");
    lock(&t.up.fail_once).insert("public/a.txt".into());
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
    let (_, err) = t.con.take();
    assert_eq!(err, ["  ✗ upload public/a.txt → 500"]);
    t.reconcile().await;
    assert_eq!(t.up.take(), [put("public/a.txt", "1")]);
}

#[tokio::test]
async fn uploads_are_bounded_by_the_concurrency_limit() {
    let t = T::new();
    for i in 0..40 {
        t.write(&format!("public/f{i}.txt"), "x");
    }
    t.initial().await;
    assert_eq!(t.up.take().len(), 40);
    let max = t.up.max_in_flight.load(Ordering::SeqCst);
    assert!(max <= MAX_CONCURRENT && max > 1, "max in flight {max}");
}

#[tokio::test]
async fn env_guard_refuses_operator_vars_without_retrying() {
    let t = T::new();
    t.write(
        ".env",
        "OK=1\nexport SINGLEPAGE_APP_TOKEN=x\nSINGLEPAGE_DEPLOY_KEY=y\n#SINGLEPAGE_C=1\n",
    );
    t.initial().await;
    assert_eq!(t.up.take(), []);
    let (_, err) = t.con.take();
    assert_eq!(
        err,
        [
            "  ✗ not syncing .env: it defines operator variables that would leak to the site:\n      SINGLEPAGE_APP_TOKEN\n      SINGLEPAGE_DEPLOY_KEY\n    Move SINGLEPAGE_* out of .env (into ./.singlepage.credentials.json or your shell environment); keep only site secrets in .env."
        ]
    );
    // Skipped counts as reconciled: no repeat on the next pass.
    t.reconcile().await;
    assert_eq!(t.con.take(), (vec![], vec![]));
    // Once clean, it syncs.
    t.write(".env", "OK=1\n");
    t.reconcile().await;
    assert_eq!(t.up.take(), [put(".env", "OK=1\n")]);
}

#[test]
fn env_file_problems() {
    assert_eq!(
        env_file_problem("A=1\n# SINGLEPAGE_X=1\nB=\"two words\"\n"),
        None
    );
    let p = env_file_problem("A=1\nSINGLEPAGE_X=1\nexport SINGLEPAGE_Y=2\nXSINGLEPAGE_V=1\n")
        .expect("operator vars");
    assert!(
        p.contains("      SINGLEPAGE_X\n      SINGLEPAGE_Y\n"),
        "{p}"
    );
    assert!(!p.contains("XSINGLEPAGE_V"), "{p}");
    let p = env_file_problem("A=1\nnot a dotenv line\n").expect("invalid");
    assert!(p.starts_with("it isn't a valid dotenv file: "), "{p}");
}

#[tokio::test]
async fn code_is_rebuilt_only_when_an_input_changes() {
    let t = T::new();
    t.write("shared/util.ts", "util-v1;");
    t.write("server/a.ts", "import shared/util.ts\nA;");
    t.write("server/b.ts", "B;");
    t.initial().await;
    assert_eq!(t.bundler.take(), ["server/a.ts", "server/b.ts"]);
    t.up.take();

    // No change: no rebuild, no upload.
    t.reconcile().await;
    assert_eq!(t.bundler.take(), Vec::<String>::new());
    assert_eq!(t.up.take(), []);

    // A shared input changes: only its dependent rebuilds and re-uploads.
    t.write("shared/util.ts", "util-v2;");
    t.reconcile().await;
    assert_eq!(t.bundler.take(), ["server/a.ts"]);
    assert_eq!(
        t.up.take(),
        [put("server/a.js", "// server/a.ts\nutil-v2;A;")]
    );

    // Touched but byte-identical bundle: rebuilt, not re-uploaded.
    t.touch("server/b.ts");
    t.reconcile().await;
    assert_eq!(t.bundler.take(), ["server/b.ts"]);
    assert_eq!(t.up.take(), []);
}

#[tokio::test]
async fn failed_build_keeps_the_last_good_bundle() {
    let t = T::new();
    t.write("server/a.ts", "good;");
    t.initial().await;
    t.up.take();
    t.con.take();

    t.write("server/a.ts", "ERROR;");
    t.reconcile().await;
    t.reconcile().await; // retried every pass, reported once
    assert_eq!(t.up.take(), []);
    let (out, err) = t.con.take();
    assert!(out.is_empty());
    assert_eq!(
        err,
        [
            "  ✗ build server/a.ts failed; the last good version stays on the server:\n      server/a.ts:1:1: bad thing\n      second line"
        ]
    );
    assert!(t.bundler.take().len() >= 2);

    t.write("server/a.ts", "fixed;");
    t.reconcile().await;
    assert_eq!(t.up.take(), [put("server/a.js", "// server/a.ts\nfixed;")]);
    let (out, _) = t.con.take();
    assert_eq!(
        out,
        [
            "  ↑ server/a.js (bundled from server/a.ts)",
            "  ✓ build server/a.ts fixed"
        ]
    );
}

#[tokio::test]
async fn deleted_entry_removes_its_bundle() {
    let t = T::new();
    t.write("server/a.ts", "A;");
    t.write("cron/b.js", "B;");
    t.initial().await;
    t.up.take();
    t.rm("server/a.ts");
    t.reconcile().await;
    assert_eq!(t.up.take(), [Call::Delete("server/a.js".into())]);
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
}

#[tokio::test]
async fn colliding_entries_are_reported() {
    let t = T::new();
    t.write("server/a.ts", "A;");
    t.write("server/a.js", "B;");
    t.initial().await;
    assert_eq!(t.up.take(), []);
    let (_, err) = t.con.take();
    assert_eq!(
        err,
        [
            "  ✗ build server/a.js failed; the last good version stays on the server:\n      server/a.js and server/a.ts would both upload as server/a.js; rename one"
        ]
    );
}

#[tokio::test]
async fn directory_events_and_rapid_rewrites_settle_on_the_latest_content() {
    let t = T::new();
    t.initial().await;
    for i in 0..5 {
        t.write("public/x.txt", &format!("v{i}"));
        t.engine.reconcile();
    }
    t.engine.settled().await;
    t.reconcile().await;
    let calls = t.up.take();
    assert_eq!(calls.last(), Some(&put("public/x.txt", "v4")));
}

#[test]
fn env_files_relying_on_dollar_expansion_are_refused() {
    assert_eq!(env_file_problem("A=1\nexport B='x y'\nC=\"q\"\n"), None);
    // `$` inside single quotes means the same to dotenvy and to the server.
    assert_eq!(env_file_problem("P='pa$$word'\n"), None);
    for expands in ["P=pa$word\n", "P=\"${HOME}\"\n", "P=a\\$b\n"] {
        let why = env_file_problem(expands).expect(expands);
        assert!(why.contains("no $VAR expansion"), "{expands}: {why}");
    }
}

#[tokio::test]
async fn migrations_run_once_after_the_last_migration_upload() {
    let t = T::new();
    t.write("public/index.html", "hi");
    t.write("migrations/0001_a.sql", "CREATE TABLE a (x);");
    t.write("migrations/0002_b.sql", "CREATE TABLE b (x);");
    t.write("migrations/0003_c.sql", "CREATE TABLE c (x);");
    t.initial().await;
    let calls = lock(&t.up.calls).clone();
    // One run, after every migration file was uploaded.
    let runs: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c, Call::Migrate(_)))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(runs.len(), 1, "{calls:?}");
    let last_migration_put = calls
        .iter()
        .rposition(|c| matches!(c, Call::Put(rel, _) if rel.starts_with("migrations/")))
        .expect("puts");
    assert!(runs[0] > last_migration_put, "{calls:?}");
    assert_eq!(
        calls[runs[0]],
        Call::Migrate(vec![
            "0001_a.sql".into(),
            "0002_b.sql".into(),
            "0003_c.sql".into()
        ])
    );
    let (out, err) = t.con.take();
    assert!(err.is_empty(), "{err:?}");
    for name in ["0001_a.sql", "0002_b.sql", "0003_c.sql"] {
        assert!(
            out.contains(&format!("  ✓ ran migrations/{name}")),
            "{out:?}"
        );
    }
    t.up.take();

    // Other changes don't run migrations; a new migration does.
    t.write("public/index.html", "hi again");
    t.reconcile().await;
    assert_eq!(t.up.take(), [put("public/index.html", "hi again")]);
    t.write("migrations/0004_d.sql", "CREATE TABLE d (x);");
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            Call::Migrate(vec!["0004_d.sql".into()]),
            put("migrations/0004_d.sql", "CREATE TABLE d (x);"),
        ]
    );
}

#[tokio::test]
async fn a_failed_migration_run_is_reported_once_and_retried_on_the_next_change() {
    let t = T::new();
    *lock(&t.up.migrate_error) = Some("400: migrations/0001_a.sql failed: no such table: x".into());
    t.write("migrations/0001_a.sql", "INSERT INTO x VALUES (1);");
    t.initial().await;
    let (_, err) = t.con.take();
    assert_eq!(
        err,
        [
            "  ✗ migrations → 400: migrations/0001_a.sql failed: no such table: x\n      (the files stay uploaded; fix the file and save to run it again)"
        ]
    );
    *lock(&t.up.migrate_error) = None;
    t.write("migrations/0001_a.sql", "CREATE TABLE x (y);");
    t.reconcile().await;
    let (out, err) = t.con.take();
    assert!(err.is_empty(), "{err:?}");
    assert!(
        out.contains(&"  ✓ ran migrations/0001_a.sql".to_owned()),
        "{out:?}"
    );
}

#[tokio::test]
async fn a_project_without_migrations_says_nothing_about_them() {
    let t = T::new();
    t.rmdir("migrations");
    t.write("public/index.html", "hi");
    t.initial().await;
    let (_, err) = t.con.take();
    assert!(err.is_empty(), "{err:?}");
    assert!(!t.up.take().iter().any(|c| matches!(c, Call::Migrate(_))));
}

#[tokio::test]
async fn migrations_wait_for_a_failed_upload_to_succeed() {
    let t = T::new();
    t.write("migrations/0001_a.sql", "CREATE TABLE a (x);");
    t.write("migrations/0002_b.sql", "CREATE TABLE b (x);");
    lock(&t.up.fail_once).insert("migrations/0001_a.sql".into());
    t.initial().await;
    // 0002 is on the server but 0001 isn't: running now would run 0002 alone.
    assert_eq!(
        t.up.take(),
        [put("migrations/0002_b.sql", "CREATE TABLE b (x);")]
    );
    t.con.take();
    // The retry uploads 0001, and only then do both run, in order.
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [
            Call::Migrate(vec!["0001_a.sql".into(), "0002_b.sql".into()]),
            put("migrations/0001_a.sql", "CREATE TABLE a (x);"),
        ]
    );
}

#[tokio::test]
async fn migrations_wait_for_a_failed_delete_too() {
    let t = T::new();
    t.write("migrations/0001_a.sql", "CREATE TABLE a (x);");
    t.write("migrations/0002_b.sql", "CREATE TABLE b (x);");
    t.initial().await;
    t.up.take();
    // 0002 is deleted locally, but its delete fails, while 0003 uploads.
    t.rm("migrations/0002_b.sql");
    t.write("migrations/0003_c.sql", "CREATE TABLE c (x);");
    lock(&t.up.fail_once).insert("migrations/0002_b.sql".into());
    t.reconcile().await;
    assert!(!t.up.take().iter().any(|c| matches!(c, Call::Migrate(_))));
    t.reconcile().await;
    let calls = t.up.take();
    assert!(
        calls.contains(&Call::Delete("migrations/0002_b.sql".into())),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c, Call::Migrate(_))),
        "{calls:?}"
    );
}

#[tokio::test]
async fn client_entries_are_bundled_into_public() {
    let t = T::new();
    t.write("public/index.html", "<p>home</p>");
    t.write("client/app.tsx", "import client/parts/button.tsx\nAPP;");
    t.write("client/parts/button.tsx", "button-v1;");
    t.write("client/style.css", "body {}");
    t.write("client/types.d.ts", "types;");
    t.initial().await;
    // Only the entries are built, and nothing in client/ is uploaded as it is.
    assert_eq!(t.bundler.take(), ["client/app.tsx"]);
    assert_eq!(
        t.up.take(),
        [
            put("public/app.js", "// client/app.tsx\nbutton-v1;APP;"),
            put("public/index.html", "<p>home</p>"),
        ]
    );
    let (out, err) = t.con.take();
    assert_eq!(
        out,
        [
            "  ↑ public/app.js (bundled from client/app.tsx)",
            "  ↑ public/index.html"
        ]
    );
    assert!(err.is_empty(), "{err:?}");

    // A file the entry imports changes: the bundle is rebuilt and re-uploaded.
    t.write("client/parts/button.tsx", "button-v2;");
    t.reconcile().await;
    assert_eq!(t.bundler.take(), ["client/app.tsx"]);
    assert_eq!(
        t.up.take(),
        [put("public/app.js", "// client/app.tsx\nbutton-v2;APP;")]
    );

    // client/ out of sight: its bundle stays. Back without the entry: removed.
    t.rmdir("client");
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
    t.write("client/parts/button.tsx", "button-v2;");
    t.reconcile().await;
    assert_eq!(t.up.take(), [Call::Delete("public/app.js".into())]);
    t.reconcile().await;
    assert_eq!(t.up.take(), []);
}

#[tokio::test]
async fn a_client_entry_does_not_replace_a_file_of_public() {
    let t = T::new();
    t.write("public/app.js", "hand-written;");
    t.write("client/app.ts", "APP;");
    t.initial().await;
    assert_eq!(t.bundler.take(), Vec::<String>::new());
    assert_eq!(t.up.take(), [put("public/app.js", "hand-written;")]);
    let (_, err) = t.con.take();
    assert_eq!(
        err,
        [
            "  ✗ build public/app.js failed; the last good version stays on the server:\n      client/app.ts and public/app.js would both upload as public/app.js; rename one"
        ]
    );

    // The file gives way to the entry: the bundle replaces it, and the
    // file's removal doesn't delete the bundle.
    t.rm("public/app.js");
    t.reconcile().await;
    t.reconcile().await;
    assert_eq!(
        t.up.take(),
        [put("public/app.js", "// client/app.ts\nAPP;")]
    );
}
