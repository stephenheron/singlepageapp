//! Storage against real SQLite files: the two-file layout, schema stamps and
//! upgrades, quota accounting, events, logs, stats.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use singlepage_server::config::KvQuota;
use singlepage_server::events::{KvChange, LogEntry, StorageEvents};
use singlepage_server::stats::{By, Counts, HOUR_MS, Kind, Stats, StatsRow, Tally};
use singlepage_server::storage::{ClientWrite, KvClass, Storage, StorageError, now_ms};

const DEFAULT_QUOTA: KvQuota = KvQuota {
    bytes: 5 * 1024 * 1024,
    rows: 10_000,
    user_pool_bytes: 5 * 1024 * 1024,
    user_pool_rows: 10_000,
    user_keys: 100,
    user_bytes: 1024 * 1024,
};

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<String>>,
}

impl StorageEvents for Recorder {
    fn kv_changed(&self, site: &str, change: KvChange<'_>) {
        let e = match change {
            KvChange::Set { key, value } => format!("{site} set {key}={value}"),
            KvChange::Delete { key } => format!("{site} delete {key}"),
        };
        self.events.lock().expect("lock").push(e);
    }
    fn log_appended(&self, site: &str, entry: &LogEntry) {
        self.events.lock().expect("lock").push(format!(
            "{site} log {} {} {}",
            entry.source, entry.level, entry.message
        ));
    }
}

impl Recorder {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.events.lock().expect("lock"))
    }
}

fn storage(dir: &Path, quota: KvQuota) -> (Storage, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    (
        Storage::new(dir.to_owned(), quota, u64::MAX, rec.clone()),
        rec,
    )
}

fn site(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

fn site_db(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).join("data/site.sqlite")
}

fn kv_db(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).join("data/kv.sqlite")
}

fn tables(db: &Path) -> Vec<String> {
    let c = Connection::open(db).expect("open");
    let mut stmt = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .expect("prepare");
    stmt.query_map([], |r| r.get(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect()
}

fn pragma(db: &Path, name: &str) -> i64 {
    let c = Connection::open(db).expect("open");
    c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        .expect("pragma")
}

/// A `usage` pool's row (`site` or `user`): (bytes, keys).
fn usage(db: &Path, pool: &str) -> (i64, i64) {
    let c = Connection::open(db).expect("open");
    c.query_row(
        "SELECT bytes, keys FROM usage WHERE pool = ?",
        [pool],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .expect("usage")
}

/// What a pool's `usage` row should be, summed from the rows themselves.
fn summed(db: &Path, pool: &str) -> (i64, i64) {
    let c = Connection::open(db).expect("open");
    let filter = if pool == "user" { "" } else { "NOT" };
    c.query_row(
        &format!(
            "SELECT COALESCE(SUM(octet_length(key) + octet_length(value)), 0), COUNT(*) \
             FROM kv WHERE {filter} (key >= 'user:' AND key < 'user;')"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .expect("sum")
}

#[test]
fn a_new_site_gets_two_stamped_databases() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.open_site("s").expect("open");

    let (site_db, kv_db) = (site_db(dir.path(), "s"), kv_db(dir.path(), "s"));
    assert_eq!(tables(&site_db), ["logs", "meta", "stats"]);
    assert_eq!(tables(&kv_db), ["kv", "usage"]);
    for (db, id, version) in [(&site_db, 0x5350_7374, 2), (&kv_db, 0x5350_6b76, 2)] {
        assert_eq!(pragma(db, "application_id"), id, "{}", db.display());
        assert_eq!(pragma(db, "user_version"), version, "{}", db.display());
        let c = Connection::open(db).expect("open");
        let mode: String = c
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("mode");
        assert_eq!(mode, "wal");
    }
    assert_eq!(usage(&kv_db, "site"), (0, 0));
    assert_eq!(usage(&kv_db, "user"), (0, 0));
    // Nothing else appears in data/ (WAL side files aside).
    let mut files: Vec<String> = std::fs::read_dir(dir.path().join("s/data"))
        .expect("ls")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
        .filter(|n| !n.ends_with("-wal") && !n.ends_with("-shm"))
        .collect();
    files.sort();
    assert_eq!(files, ["kv.sqlite", "site.sqlite"]);
}

#[test]
fn data_lands_in_the_file_that_owns_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.kv_set("s", "k", "\"v\"", Some(KvClass::Readonly))
        .expect("set");
    st.meta_set("s", "deploy_key_hash", "abc").expect("meta");
    st.append_log("s", "server/f.js", "warn", "hello")
        .expect("log");

    let site_conn = Connection::open(site_db(dir.path(), "s")).expect("open");
    let meta: String = site_conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'deploy_key_hash'",
            [],
            |r| r.get(0),
        )
        .expect("meta row");
    assert_eq!(meta, "abc");
    let log: (String, String, String) = site_conn
        .query_row("SELECT source, level, message FROM logs", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("log row");
    assert_eq!(log, ("server/f.js".into(), "warn".into(), "hello".into()));

    let kv_conn = Connection::open(kv_db(dir.path(), "s")).expect("open");
    let row: (String, String) = kv_conn
        .query_row("SELECT value, class FROM kv WHERE key = 'k'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("kv row");
    assert_eq!(row, ("\"v\"".into(), "readonly".into()));
    assert_eq!(usage(&kv_db(dir.path(), "s"), "site"), (4, 1));
}

#[test]
fn state_survives_reopening() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "p");
    {
        let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
        st.kv_set("p", "secret", "1", Some(KvClass::Private))
            .expect("set");
        st.kv_set("p", "open", "[1,2]", None).expect("set");
        st.meta_set("p", "deployed_at", "42").expect("meta");
        st.append_log("p", "cron", "log", "one").expect("log");
    }
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            bytes: 1000,
            rows: 3,
            ..KvQuota::UNLIMITED
        },
    );
    assert_eq!(st.kv_keys("p").expect("keys"), ["open", "secret"]);
    assert_eq!(st.kv_class("p", "secret").expect("c"), KvClass::Private);
    assert_eq!(
        st.kv_get("p", "open").expect("get").as_deref(),
        Some("[1,2]")
    );
    assert_eq!(
        st.meta_get_if_exists("p", "deployed_at")
            .expect("meta")
            .as_deref(),
        Some("42")
    );
    // The counters carried over: two keys exist, the cap is three.
    st.kv_set("p", "third", "1", None).expect("third");
    assert!(matches!(
        st.kv_set("p", "fourth", "1", None),
        Err(StorageError::Quota(m)) if m == "site key limit exceeded (3 keys)"
    ));
}

#[test]
fn refuses_files_it_does_not_know() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = site(dir.path(), "v").join("data");
    std::fs::create_dir(&data).expect("mkdir");
    let seed = |file: &str, sql: &str| {
        let path = data.join(file);
        let _ = std::fs::remove_file(&path);
        Connection::open(&path)
            .expect("open")
            .execute_batch(sql)
            .expect("seed");
    };
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    let schema_error = |st: &Storage| match st.kv_get("v", "k") {
        Err(StorageError::Schema { path, problem }) => {
            format!(
                "{}: {problem}",
                path.file_name().expect("name").to_string_lossy()
            )
        }
        other => panic!("expected a schema error, got {other:?}"),
    };

    // A newer schema version.
    seed(
        "kv.sqlite",
        "PRAGMA application_id = 0x53506b76; PRAGMA user_version = 3; CREATE TABLE kv (k);",
    );
    assert_eq!(
        schema_error(&st),
        "kv.sqlite: schema version 3; this server reads version 2"
    );
    // An older one (version 1 had a single usage row, before the pools).
    seed(
        "kv.sqlite",
        "PRAGMA application_id = 0x53506b76; PRAGMA user_version = 1; CREATE TABLE kv (k);",
    );
    assert_eq!(
        schema_error(&st),
        "kv.sqlite: schema version 1; this server reads version 2"
    );
    // Some other database with tables but no stamp (an old single-file
    // layout copied in, say).
    seed("kv.sqlite", "CREATE TABLE kv (key TEXT, value TEXT);");
    assert_eq!(
        schema_error(&st),
        "kv.sqlite: not a singlepage kv.sqlite file (application_id 0x0)"
    );
    // The site file in the kv file's place.
    seed(
        "kv.sqlite",
        "PRAGMA application_id = 0x53507374; PRAGMA user_version = 1; CREATE TABLE meta (k);",
    );
    assert!(
        schema_error(&st).contains("not a singlepage kv.sqlite file (application_id 0x53507374)")
    );
    // The error names the full path, and the file is left alone.
    let full = st.kv_get("v", "k").expect_err("refused").to_string();
    assert!(
        full.starts_with(&data.join("kv.sqlite").display().to_string()),
        "{full}"
    );
    assert_eq!(
        pragma(&data.join("kv.sqlite"), "application_id"),
        0x5350_7374
    );

    // An empty file (a crash before the schema was written) is new.
    seed("kv.sqlite", "");
    assert_eq!(st.kv_get("v", "k").expect("get"), None);
    assert_eq!(pragma(&data.join("kv.sqlite"), "user_version"), 2);
}

/// `site.sqlite` as version 1 created it (frozen: never change this).
const SITE_DB_V1: &str = "CREATE TABLE meta (
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL
          ) STRICT;
          CREATE TABLE logs (
              id INTEGER PRIMARY KEY,
              ts INTEGER NOT NULL,
              source TEXT NOT NULL,
              level TEXT NOT NULL,
              message TEXT NOT NULL
          ) STRICT;
          PRAGMA application_id = 0x53507374;
          PRAGMA user_version = 1;";

/// Every table and index, as `(name, sql)` with whitespace collapsed.
fn schema_of(db: &Path) -> Vec<(String, String)> {
    let c = Connection::open(db).expect("open");
    let mut stmt = c
        .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_schema ORDER BY name")
        .expect("prepare");
    stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))
        .expect("query")
        .map(|r| {
            let (name, sql) = r.expect("row");
            (name, sql.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

#[test]
fn upgrades_a_version_1_site_db_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = site(dir.path(), "old").join("data");
    std::fs::create_dir(&data).expect("mkdir");
    let db = data.join("site.sqlite");
    Connection::open(&db)
        .expect("open")
        .execute_batch(&format!(
            "{SITE_DB_V1}
             INSERT INTO meta VALUES ('deploy_key_hash', 'abc');
             INSERT INTO logs (ts, source, level, message) VALUES (1, 'server/f.js', 'log', 'kept');"
        ))
        .expect("seed");

    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    assert_eq!(
        st.meta_get("old", "deploy_key_hash")
            .expect("meta")
            .as_deref(),
        Some("abc")
    );
    st.append_log("old", "cron", "log", "new").expect("log");
    st.add_stats(
        "old",
        &[tally(now_ms() / HOUR_MS, Kind::Page, "index.html", 1)],
    )
    .expect("stats");
    assert_eq!(pragma(&db, "user_version"), 2);
    assert_eq!(pragma(&db, "application_id"), 0x5350_7374);
    let c = Connection::open(&db).expect("open");
    let logs: Vec<String> = c
        .prepare("SELECT message FROM logs ORDER BY id")
        .expect("prepare")
        .query_map([], |r| r.get(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(logs, ["kept", "new"]);

    // The upgraded file has exactly the schema of a new one.
    site(dir.path(), "new");
    st.open_site("new").expect("open");
    assert_eq!(schema_of(&db), schema_of(&site_db(dir.path(), "new")));
}

#[test]
fn refuses_site_dbs_it_has_no_steps_for_and_leaves_them_untouched() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = site(dir.path(), "v").join("data");
    std::fs::create_dir(&data).expect("mkdir");
    let db = data.join("site.sqlite");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    for (seed, problem, id, version) in [
        (
            "PRAGMA application_id = 0x53507374; PRAGMA user_version = 3; CREATE TABLE meta (k);",
            "schema version 3; this server reads version 2",
            0x5350_7374,
            3,
        ),
        (
            "PRAGMA application_id = 0x53507374; PRAGMA user_version = -1; CREATE TABLE meta (k);",
            "schema version -1; this server reads version 2",
            0x5350_7374,
            -1,
        ),
        (
            // The kv file in the site file's place, at a version site.sqlite
            // could upgrade from.
            "PRAGMA application_id = 0x53506b76; PRAGMA user_version = 1; CREATE TABLE kv (k);",
            "not a singlepage site.sqlite file (application_id 0x53506b76)",
            0x5350_6b76,
            1,
        ),
    ] {
        let _ = std::fs::remove_file(&db);
        Connection::open(&db)
            .expect("open")
            .execute_batch(seed)
            .expect("seed");
        st.close_site("v");
        match st.meta_get("v", "k") {
            Err(StorageError::Schema { problem: p, .. }) => assert_eq!(p, problem),
            other => panic!("expected a schema error, got {other:?}"),
        }
        assert_eq!(pragma(&db, "application_id"), id);
        assert_eq!(pragma(&db, "user_version"), version);
        assert_eq!(tables(&db), [if id == 0x5350_7374 { "meta" } else { "kv" }]);
    }
}

#[test]
fn quotas_count_utf8_bytes_and_free_on_overwrite_and_delete() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "q");
    let (st, rec) = storage(
        dir.path(),
        KvQuota {
            bytes: 1000,
            rows: 4,
            ..KvQuota::UNLIMITED
        },
    );
    let quota = |r: Result<(), StorageError>| match r {
        Err(StorageError::Quota(m)) => m,
        other => panic!("expected a quota error, got {other:?}"),
    };
    // A JSON string value of `n` bytes.
    let text = |n: usize| format!("\"{}\"", "a".repeat(n - 2));
    // Same arithmetic as conformance/kv.test.ts "total bytes ... are capped".
    st.kv_set("q", "k1", &text(498), None).expect("k1");
    st.kv_set("q", "k2", &format!("\"{}\"", "é".repeat(248)), None)
        .expect("k2");
    assert_eq!(
        quota(st.kv_set("q", "k3", "0", None)),
        "site storage limit exceeded (1000 bytes)"
    );
    st.kv_set("q", "k1", &text(488), None).expect("shrink");
    st.kv_set("q", "k3", &text(8), None).expect("k3");
    quota(st.kv_set("q", "k3", &text(9), None));
    st.kv_remove("q", "k2").expect("rm");
    st.kv_set("q", "k3", &text(508), None).expect("grow");
    quota(st.kv_set("q", "k4", "1", None));
    // Removing a missing key changes nothing.
    st.kv_remove("q", "nope").expect("rm missing");
    let db = kv_db(dir.path(), "q");
    assert_eq!(usage(&db, "site"), (1000, 2));
    // A refused write changed nothing and announced nothing.
    assert_eq!(st.kv_get("q", "k4").expect("get"), None);
    assert_eq!(st.kv_get("q", "k3").expect("get"), Some(text(508)));
    assert!(!rec.take().iter().any(|e| e.contains("k4")));
    // The counters always equal the rows.
    assert_eq!(summed(&db, "site"), usage(&db, "site"));

    // Per-user keys: the cap is per user:<id>: prefix; overwrites are fine.
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "u");
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            user_keys: 2,
            ..KvQuota::UNLIMITED
        },
    );
    st.kv_set("u", "user:a:1", "1", Some(KvClass::Private))
        .expect("1");
    st.kv_set("u", "user:a:2", "1", Some(KvClass::Private))
        .expect("2");
    assert_eq!(
        quota(st.kv_set("u", "user:a:3", "1", None)),
        "per-user key limit exceeded (2 keys)"
    );
    st.kv_set("u", "user:a:1", "2", None).expect("overwrite");
    st.kv_set("u", "user:b:1", "1", None).expect("other user");
    // Ids are matched exactly: "user:%:" and "USER:a:" count only themselves.
    st.kv_set("u", "user:%:1", "1", None).expect("%");
    st.kv_set("u", "user:%:2", "1", None).expect("% again");
    st.kv_set("u", "USER:a:3", "1", None).expect("other case");
    st.kv_set("u", "user:ab:1", "1", None).expect("longer id");
}

#[test]
fn classes_events_and_visibility() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "c");
    let (st, rec) = storage(dir.path(), DEFAULT_QUOTA);
    st.kv_set("c", "secret", "1", Some(KvClass::Private))
        .expect("set");
    st.kv_set("c", "config", "{}", Some(KvClass::Readonly))
        .expect("set");
    st.kv_set("c", "plain", "1", None).expect("set");
    st.kv_set("c", "user:u:k", "1", Some(KvClass::Readwrite))
        .expect("set");
    st.kv_set("c", "USER:u:k", "1", None).expect("set");
    // A plain set keeps the class; a private key's writes are never announced.
    st.kv_set("c", "config", "2", None).expect("set");
    st.kv_set("c", "secret", "2", None).expect("set");
    assert_eq!(st.kv_class("c", "config").expect("c"), KvClass::Readonly);
    st.kv_set_class("c", "plain", KvClass::Private)
        .expect("set class");
    st.kv_set_class("c", "ghost", KvClass::Private)
        .expect("no-op");
    assert_eq!(st.kv_get("c", "ghost").expect("get"), None);
    st.kv_remove("c", "plain").expect("rm private");
    st.kv_remove("c", "ghost").expect("rm absent");
    st.kv_set("c", "temp", "1", None).expect("set");
    st.kv_remove("c", "temp").expect("rm");
    // Neither the private key's removal nor the absent one is announced.
    assert_eq!(
        rec.take(),
        [
            "c set config={}",
            "c set plain=1",
            "c set user:u:k=1",
            "c set USER:u:k=1",
            "c set config=2",
            "c set temp=1",
            "c delete temp",
        ]
    );
    // Values must be JSON; the stored text is kept byte for byte.
    for bad in ["", "plain", "{", "1 2", "'x'", "NaN"] {
        assert!(
            matches!(st.kv_set("c", "j", bad, None), Err(StorageError::NotJson)),
            "{bad:?}"
        );
    }
    st.kv_set("c", "j", " {\"b\": 1.50} ", None).expect("json");
    assert_eq!(
        st.kv_get("c", "j").expect("get").as_deref(),
        Some(" {\"b\": 1.50} ")
    );
    st.kv_remove("c", "j").expect("rm");
    // The user: prefix is case-sensitive: USER:u:k is an ordinary key.
    assert_eq!(
        st.kv_visible_keys("c").expect("keys"),
        ["USER:u:k", "config"]
    );
    assert_eq!(
        st.kv_keys("c").expect("keys"),
        ["USER:u:k", "config", "secret", "user:u:k"]
    );
}

#[test]
fn client_writes_respect_the_class_at_write_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "c");
    let (st, rec) = storage(dir.path(), DEFAULT_QUOTA);

    // Absent and readwrite keys: written, removed and announced.
    assert_eq!(
        st.kv_client_set("c", "open", "1").expect("set"),
        ClientWrite::Done
    );
    assert_eq!(
        st.kv_client_remove("c", "open").expect("rm"),
        ClientWrite::Done
    );
    assert_eq!(
        st.kv_client_remove("c", "gone").expect("rm"),
        ClientWrite::Done
    );
    assert_eq!(rec.take(), ["c set open=1", "c delete open"]);

    // A key the backend classified after the client's check (e.g. while the
    // request body was arriving) is refused and left unchanged.
    st.kv_set("c", "ro", "\"backend\"", Some(KvClass::Readonly))
        .expect("set");
    st.kv_set("c", "pv", "\"secret\"", Some(KvClass::Private))
        .expect("set");
    rec.take();
    assert_eq!(
        st.kv_client_set("c", "ro", "2").expect("set"),
        ClientWrite::ReadOnly
    );
    assert_eq!(
        st.kv_client_set("c", "pv", "2").expect("set"),
        ClientWrite::Private
    );
    assert_eq!(
        st.kv_client_remove("c", "ro").expect("rm"),
        ClientWrite::ReadOnly
    );
    assert_eq!(
        st.kv_client_remove("c", "pv").expect("rm"),
        ClientWrite::Private
    );
    assert_eq!(
        st.kv_get("c", "ro").expect("get").as_deref(),
        Some("\"backend\"")
    );
    assert_eq!(
        st.kv_get("c", "pv").expect("get").as_deref(),
        Some("\"secret\"")
    );
    assert!(rec.take().is_empty());

    // Validation and quotas still apply to client writes.
    assert!(matches!(
        st.kv_client_set("c", "k", "not json"),
        Err(StorageError::NotJson)
    ));
}

#[test]
fn logs_keep_the_last_thousand() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "l");
    let (st, rec) = storage(dir.path(), DEFAULT_QUOTA);
    for i in 0..1005 {
        st.append_log("l", "cron", "log", &format!("line {i}"))
            .expect("log");
    }
    assert_eq!(rec.take().len(), 1005);
    let c = Connection::open(site_db(dir.path(), "l")).expect("open");
    let (n, min, max): (i64, i64, i64) = c
        .query_row("SELECT COUNT(*), MIN(id), MAX(id) FROM logs", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("count");
    assert_eq!((n, min, max), (1000, 6, 1005));
    let first: String = c
        .query_row("SELECT message FROM logs WHERE id = 6", [], |r| r.get(0))
        .expect("first");
    assert_eq!(first, "line 5");
}

#[test]
fn never_creates_a_site_directory_and_reads_meta_without_creating() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    assert!(matches!(st.open_site("ghost"), Err(StorageError::NoSite)));
    assert!(!dir.path().join("ghost").exists());

    site(dir.path(), "s");
    assert_eq!(st.meta_get_if_exists("s", "deployed_at").expect("m"), None);
    assert!(!dir.path().join("s/data").exists());
    st.meta_set("s", "deployed_at", "5").expect("set");
    assert_eq!(
        st.meta_get_if_exists("s", "deployed_at")
            .expect("m")
            .as_deref(),
        Some("5")
    );
}

#[test]
fn close_site_lets_a_recreated_site_start_fresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "p");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.kv_set("p", "k", "\"old\"", None).expect("set");
    st.meta_set("p", "deploy_key_hash", "old").expect("meta");
    st.close_site("p");
    std::fs::remove_dir_all(dir.path().join("p")).expect("rm");
    assert!(matches!(st.kv_get("p", "k"), Err(StorageError::NoSite)));
    assert!(matches!(
        st.meta_get("p", "deploy_key_hash"),
        Err(StorageError::NoSite)
    ));
    site(dir.path(), "p");
    assert_eq!(st.kv_get("p", "k").expect("get"), None);
    assert!(st.kv_keys("p").expect("keys").is_empty());
    assert_eq!(st.meta_get("p", "deploy_key_hash").expect("meta"), None);
}

#[test]
fn visitors_and_the_site_have_separate_pools() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "p");
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            bytes: 20,
            rows: 2,
            user_pool_bytes: 50,
            user_pool_rows: 3,
            ..KvQuota::UNLIMITED
        },
    );
    let quota = |r: Result<(), StorageError>| match r {
        Err(StorageError::Quota(m)) => m,
        other => panic!("expected a quota error, got {other:?}"),
    };
    // Visitors fill their pool: 3 keys of 12 bytes ("user:a:k" + "1234").
    for id in ["a", "b", "c"] {
        st.kv_set("p", &format!("user:{id}:k"), "1234", None)
            .expect("user key");
    }
    assert_eq!(
        quota(st.kv_set("p", "user:d:k", "1", None)),
        "key limit for all users exceeded (3 keys)"
    );
    assert_eq!(
        quota(st.kv_set("p", "user:a:k", &"9".repeat(20), None)),
        "storage limit for all users exceeded (50 bytes)"
    );
    // ...and the site can still write its own keys, up to its own caps.
    st.kv_set("p", "score", "1", None).expect("site key");
    st.kv_set("p", "name", "\"ab\"", None).expect("site key");
    assert_eq!(
        quota(st.kv_set("p", "third", "1", None)),
        "site key limit exceeded (2 keys)"
    );
    assert_eq!(
        quota(st.kv_set("p", "score", &"9".repeat(20), None)),
        "site storage limit exceeded (20 bytes)"
    );
    // Freeing a user key frees the user pool, not the site's.
    st.kv_remove("p", "user:c:k").expect("rm");
    st.kv_set("p", "user:d:k", "1", None).expect("room again");
    quota(st.kv_set("p", "third", "1", None));

    let db = kv_db(dir.path(), "p");
    assert_eq!(usage(&db, "site"), (14, 2));
    assert_eq!(usage(&db, "user"), (33, 3));
    assert_eq!(summed(&db, "site"), usage(&db, "site"));
    assert_eq!(summed(&db, "user"), usage(&db, "user"));
}

#[test]
fn each_visitor_has_a_byte_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "b");
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            user_bytes: 30,
            ..KvQuota::UNLIMITED
        },
    );
    let quota = |r: Result<(), StorageError>| match r {
        Err(StorageError::Quota(m)) => m,
        other => panic!("expected a quota error, got {other:?}"),
    };
    // "user:a:1" + 10 bytes = 18; a second key of 13 bytes would make 31.
    st.kv_set("b", "user:a:1", &"1".repeat(10), None)
        .expect("first");
    assert_eq!(
        quota(st.kv_set("b", "user:a:2", "12345", None)),
        "per-user storage limit exceeded (30 bytes)"
    );
    // Growing an existing key counts too; the refused writes changed nothing.
    quota(st.kv_set("b", "user:a:1", &"1".repeat(23), None));
    assert_eq!(st.kv_get("b", "user:a:2").expect("get"), None);
    assert_eq!(
        st.kv_get("b", "user:a:1").expect("get"),
        Some("1".repeat(10))
    );
    // Exactly at the cap is fine, and other users have their own.
    st.kv_set("b", "user:a:2", "1234", None)
        .expect("exactly 30");
    st.kv_set("b", "user:b:1", &"1".repeat(22), None)
        .expect("other user");
    // Keys outside a user namespace aren't counted against anyone.
    st.kv_set("b", "user:ab:1", &"1".repeat(21), None)
        .expect("longer id");
    st.kv_set("b", "site", &"1".repeat(100), None)
        .expect("site key");
}

fn tally(hour: i64, kind: Kind, name: &str, calls: i64) -> Tally {
    Tally {
        hour,
        kind,
        name: name.to_owned(),
        counts: Counts {
            calls,
            errors: 0,
            total_ms: 0,
        },
    }
}

/// `(period, kind, name, calls, errors, total_ms)` of each row.
fn stat_rows(
    st: &Storage,
    site: &str,
    from_hour: i64,
    by: By,
) -> Vec<(String, String, String, i64, i64, i64)> {
    st.stats(site, from_hour, by)
        .expect("stats")
        .into_iter()
        .map(
            |StatsRow {
                 period,
                 kind,
                 name,
                 calls,
                 errors,
                 total_ms,
             }| { (period, kind, name, calls, errors, total_ms) },
        )
        .collect()
}

#[test]
fn stats_add_up_per_hour_and_sum_per_day() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    // 14:00 UTC yesterday, recent enough to be kept.
    let day = now_ms() / HOUR_MS / 24 - 1;
    let h = day * 24 + 14;
    let fn_call = |hour, calls, errors, total_ms| Tally {
        hour,
        kind: Kind::Fn,
        name: "server/api/x.js".into(),
        counts: Counts {
            calls,
            errors,
            total_ms,
        },
    };
    st.add_stats(
        "s",
        &[tally(h, Kind::Page, "index.html", 3), fn_call(h, 2, 1, 50)],
    )
    .expect("add");
    st.add_stats(
        "s",
        &[
            tally(h, Kind::Page, "index.html", 2),
            tally(h + 1, Kind::Page, "index.html", 4),
            fn_call(h + 9, 1, 0, 7),
            // The next day.
            tally(h + 10, Kind::Page, "index.html", 1),
        ],
    )
    .expect("add");

    let date = |d: i64| {
        let c = Connection::open_in_memory().expect("mem");
        c.query_row(
            "SELECT strftime('%Y-%m-%d', ? * 86400, 'unixepoch')",
            [d],
            |r| r.get::<_, String>(0),
        )
        .expect("date")
    };
    let (d0, d1) = (date(day), date(day + 1));
    let hourly = stat_rows(&st, "s", h, By::Hour);
    let at = |hour: i64| format!("{}T{:02}:00Z", date(hour / 24), hour % 24);
    assert_eq!(
        hourly,
        [
            (at(h), "fn".into(), "server/api/x.js".into(), 2, 1, 50),
            (at(h), "page".into(), "index.html".into(), 5, 0, 0),
            (at(h + 1), "page".into(), "index.html".into(), 4, 0, 0),
            (at(h + 9), "fn".into(), "server/api/x.js".into(), 1, 0, 7),
            (at(h + 10), "page".into(), "index.html".into(), 1, 0, 0),
        ]
    );
    assert!(at(h).ends_with("T14:00Z"), "{}", at(h));
    assert_eq!(
        stat_rows(&st, "s", h, By::Day),
        [
            (d0.clone(), "fn".into(), "server/api/x.js".into(), 3, 1, 57),
            (d0.clone(), "page".into(), "index.html".into(), 9, 0, 0),
            (d1, "page".into(), "index.html".into(), 1, 0, 0),
        ]
    );
    // The window starts at `from_hour`.
    assert_eq!(stat_rows(&st, "s", h + 2, By::Hour).len(), 2);
    // Day sums equal the hourly rows.
    let total = |rows: Vec<(String, String, String, i64, i64, i64)>| {
        rows.iter()
            .fold((0, 0, 0), |(c, e, t), r| (c + r.3, e + r.4, t + r.5))
    };
    assert_eq!(
        total(stat_rows(&st, "s", 0, By::Day)),
        total(stat_rows(&st, "s", 0, By::Hour))
    );
}

#[test]
fn stats_cap_names_per_hour_and_drop_old_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    let now = now_ms() / HOUR_MS;
    let pages: Vec<Tally> = (0..500)
        .map(|i| tally(now, Kind::Page, &format!("p{i}.html"), 1))
        .collect();
    st.add_stats("s", &pages).expect("add");
    // Names past the cap go to (other); names that have a row keep adding to
    // it; functions have their own 500.
    st.add_stats(
        "s",
        &[
            tally(now, Kind::Page, "late.html", 2),
            tally(now, Kind::Page, "later.html", 3),
            tally(now, Kind::Page, "p7.html", 1),
            tally(now, Kind::Fn, "server/f.js", 1),
            tally(now - 1, Kind::Page, "late.html", 1),
        ],
    )
    .expect("add");
    let rows = stat_rows(&st, "s", 0, By::Hour);
    let find = |hour: i64, kind: &str, name: &str| {
        rows.iter()
            .find(|r| {
                r.0.ends_with(&format!("T{:02}:00Z", hour % 24)) && r.1 == kind && r.2 == name
            })
            .map(|r| r.3)
    };
    assert_eq!(
        rows.iter()
            .filter(|r| r.1 == "page" && r.0.ends_with(&format!("T{:02}:00Z", now % 24)))
            .count(),
        501
    );
    assert_eq!(find(now, "page", "(other)"), Some(5));
    assert_eq!(find(now, "page", "late.html"), None);
    assert_eq!(find(now, "page", "p7.html"), Some(2));
    assert_eq!(find(now, "fn", "server/f.js"), Some(1));
    assert_eq!(find(now - 1, "page", "late.html"), Some(1));

    // Rows older than 90 days go with the next write.
    let db = site_db(dir.path(), "s");
    let old = now - 90 * 24 - 1;
    Connection::open(&db)
        .expect("open")
        .execute(
            "INSERT INTO stats VALUES (?1, 'page', 'old.html', 1, 0, 0), (?2, 'page', 'kept.html', 1, 0, 0)",
            [old, old + 2],
        )
        .expect("seed");
    st.add_stats("s", &[tally(now, Kind::Page, "index.html", 1)])
        .expect("add");
    let c = Connection::open(&db).expect("open");
    let names: Vec<String> = c
        .prepare("SELECT name FROM stats WHERE hour < ? ORDER BY hour")
        .expect("prepare")
        .query_map([now - 1], |r| r.get(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(names, ["kept.html"]);
}

#[test]
fn a_flush_credits_the_hour_a_request_was_recorded_in() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    let stats = Stats::new();
    // Recorded a millisecond before an hour ends; flushed (now) after it.
    let hour = now_ms() / HOUR_MS - 1;
    let before = (hour + 1) * HOUR_MS - 1;
    let ms = std::time::Duration::from_millis;
    stats.record_at(before, "s", Kind::Fn, "server/f.js", ms(30), true);
    stats.record_at(before + 1, "s", Kind::Fn, "server/f.js", ms(20), false);
    stats.record_at(before, "preview--s", Kind::Page, "index.html", ms(0), false);
    // A site that is gone has its counts dropped, without affecting others.
    stats.record_at(before, "ghost", Kind::Page, "index.html", ms(0), false);
    stats.flush(&st);

    let rows = stat_rows(&st, "s", 0, By::Hour);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0].3, rows[0].4, rows[0].5), (1, 1, 30));
    assert_eq!((rows[1].3, rows[1].4, rows[1].5), (1, 0, 20));
    assert!(rows[0].0 < rows[1].0, "{rows:?}");
    assert!(!dir.path().join("ghost").exists());
    assert!(!dir.path().join("s/preview").exists());

    // Flushing again writes nothing more; flushing one site leaves the rest.
    stats.flush(&st);
    stats.record_at(before, "s", Kind::Page, "index.html", ms(0), false);
    site(dir.path(), "t");
    stats.record_at(before, "t", Kind::Page, "index.html", ms(0), false);
    stats.flush_site(&st, "s");
    assert_eq!(stat_rows(&st, "s", 0, By::Hour).len(), 3);
    assert!(stat_rows(&st, "t", 0, By::Hour).is_empty());
    stats.flush(&st);
    assert_eq!(stat_rows(&st, "t", 0, By::Hour).len(), 1);
}
