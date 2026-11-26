//! Storage against real SQLite files: the two-file layout, schema stamps,
//! quota accounting, events, logs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use singlepage_server::config::KvQuota;
use singlepage_server::events::{KvChange, LogEntry, StorageEvents};
use singlepage_server::storage::{ClientWrite, KvClass, Storage, StorageError};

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
    (Storage::new(dir.to_owned(), quota, rec.clone()), rec)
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
    c.query_row("SELECT bytes, keys FROM usage WHERE pool = ?", [pool], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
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
    assert_eq!(tables(&site_db), ["logs", "meta"]);
    assert_eq!(tables(&kv_db), ["kv", "usage"]);
    for (db, id, version) in [(&site_db, 0x5350_7374, 1), (&kv_db, 0x5350_6b76, 2)] {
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
    assert_eq!(st.kv_client_set("c", "open", "1").expect("set"), ClientWrite::Done);
    assert_eq!(st.kv_client_remove("c", "open").expect("rm"), ClientWrite::Done);
    assert_eq!(st.kv_client_remove("c", "gone").expect("rm"), ClientWrite::Done);
    assert_eq!(rec.take(), ["c set open=1", "c delete open"]);

    // A key the backend classified after the client's check (e.g. while the
    // request body was arriving) is refused and left unchanged.
    st.kv_set("c", "ro", "\"backend\"", Some(KvClass::Readonly)).expect("set");
    st.kv_set("c", "pv", "\"secret\"", Some(KvClass::Private)).expect("set");
    rec.take();
    assert_eq!(st.kv_client_set("c", "ro", "2").expect("set"), ClientWrite::ReadOnly);
    assert_eq!(st.kv_client_set("c", "pv", "2").expect("set"), ClientWrite::Private);
    assert_eq!(st.kv_client_remove("c", "ro").expect("rm"), ClientWrite::ReadOnly);
    assert_eq!(st.kv_client_remove("c", "pv").expect("rm"), ClientWrite::Private);
    assert_eq!(st.kv_get("c", "ro").expect("get").as_deref(), Some("\"backend\""));
    assert_eq!(st.kv_get("c", "pv").expect("get").as_deref(), Some("\"secret\""));
    assert!(rec.take().is_empty());

    // Validation and quotas still apply to client writes.
    assert!(matches!(st.kv_client_set("c", "k", "not json"), Err(StorageError::NotJson)));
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

#[test]
fn uses_a_version_2_site_db_without_changing_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = site(dir.path(), "next").join("data");
    std::fs::create_dir(&data).expect("mkdir");
    let db = data.join("site.sqlite");
    Connection::open(&db)
        .expect("open")
        .execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
             CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, source TEXT NOT NULL,
                                level TEXT NOT NULL, message TEXT NOT NULL) STRICT;
             CREATE TABLE stats (hour INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL,
                                 calls INTEGER NOT NULL, errors INTEGER NOT NULL, total_ms INTEGER NOT NULL,
                                 PRIMARY KEY (hour, kind, name)) STRICT, WITHOUT ROWID;
             INSERT INTO stats VALUES (1, 'page', 'index.html', 3, 0, 0);
             PRAGMA application_id = 0x53507374;
             PRAGMA user_version = 2;",
        )
        .expect("seed");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.meta_set("next", "deployed_at", "5").expect("meta");
    st.append_log("next", "cron", "log", "hi").expect("log");
    assert_eq!(pragma(&db, "user_version"), 2);
    assert_eq!(tables(&db), ["logs", "meta", "stats"]);
    let calls: i64 = Connection::open(&db)
        .expect("open")
        .query_row("SELECT calls FROM stats", [], |r| r.get(0))
        .expect("row");
    assert_eq!(calls, 3);
    // A new file is still version 1; version 3 is still refused.
    site(dir.path(), "new");
    st.open_site("new").expect("open");
    assert_eq!(pragma(&site_db(dir.path(), "new"), "user_version"), 1);
    Connection::open(&db).expect("open").execute_batch("PRAGMA user_version = 3;").expect("bump");
    st.close_site("next");
    assert!(matches!(st.meta_get("next", "deployed_at"), Err(StorageError::Schema { .. })));
}
