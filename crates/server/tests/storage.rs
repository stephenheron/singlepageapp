//! Storage against real SQLite files: schema and migration compatibility with
//! databases the Bun server wrote, quota accounting, events, logs.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use singlepage_server::config::KvQuota;
use singlepage_server::events::{KvChange, LogEntry, StorageEvents};
use singlepage_server::kv::{KvClass, KvError, Storage};

const DEFAULT_QUOTA: KvQuota = KvQuota {
    bytes: 5 * 1024 * 1024,
    rows: 10_000,
    user_keys: 100,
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

fn site(dir: &Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

fn columns(db: &Path) -> Vec<String> {
    let c = Connection::open(db).expect("open");
    let mut stmt = c.prepare("PRAGMA table_info(kv)").expect("prepare");
    stmt.query_map([], |r| r.get::<_, String>("name"))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect()
}

fn meta(db: &Path, key: &str) -> Option<String> {
    let c = Connection::open(db).expect("open");
    c.query_row("SELECT value FROM meta WHERE key = ?", [key], |r| r.get(0))
        .ok()
}

#[test]
fn fresh_database_matches_bun_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "s");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.ensure_db("s").expect("ensure");
    let db = dir.path().join("s/data/db.sqlite");
    let c = Connection::open(&db).expect("open");
    let mode: String = c
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("mode");
    assert_eq!(mode, "wal");
    // Exactly what a Bun-created database holds (see tests/fixtures).
    let fixture = Connection::open(fixture_copy(dir.path()).as_path()).expect("fixture");
    let schema = |c: &Connection| -> Vec<Option<String>> {
        let mut s = c
            .prepare("SELECT sql FROM sqlite_master ORDER BY name")
            .expect("prepare");
        s.query_map([], |r| r.get(0))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    };
    assert_eq!(schema(&c), schema(&fixture));
    assert_eq!(meta(&db, "kv_bytes").as_deref(), Some("0"));
    assert_eq!(meta(&db, "kv_rows").as_deref(), Some("0"));
}

/// Copy the Bun-written database fixture into a site dir named "fixture".
fn fixture_copy(root: &Path) -> std::path::PathBuf {
    let data = root.join("fixture/data");
    std::fs::create_dir_all(&data).expect("mkdir");
    let dst = data.join("db.sqlite");
    if !dst.exists() {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bun-site.sqlite"),
            &dst,
        )
        .expect("copy fixture");
    }
    dst
}

#[test]
fn opens_a_database_written_by_the_bun_server() {
    // tests/fixtures/bun-site.sqlite: a site created by the Bun server, with
    // keys of every class written over /__kv and from server code, two log
    // lines, a deploy key (tests/fixtures/bun-site.deploy-key) and
    // deployed_at.
    let dir = tempfile::tempdir().expect("tempdir");
    let db = fixture_copy(dir.path());
    let (st, rec) = storage(dir.path(), DEFAULT_QUOTA);
    assert_eq!(
        st.kv_keys("fixture").expect("keys"),
        ["bom", "config", "list", "open", "secret", "ключ✓"]
    );
    assert_eq!(
        st.kv_visible_keys("fixture").expect("keys"),
        ["bom", "config", "list", "open", "ключ✓"]
    );
    assert_eq!(
        st.kv_class("fixture", "secret").expect("c"),
        KvClass::Private
    );
    assert_eq!(
        st.kv_class("fixture", "config").expect("c"),
        KvClass::Readonly
    );
    assert_eq!(
        st.kv_class("fixture", "open").expect("c"),
        KvClass::Readwrite
    );
    assert_eq!(
        st.kv_get("fixture", "config").expect("get").as_deref(),
        Some(r#"{"theme":"dark"}"#)
    );
    assert_eq!(
        st.kv_get("fixture", "ключ✓").expect("get").as_deref(),
        Some(r#""unicode""#)
    );
    let key = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bun-site.deploy-key"),
    )
    .expect("key");
    assert_eq!(
        st.meta_get("fixture", "deploy_key_hash")
            .expect("meta")
            .as_deref(),
        Some(singlepage_server::api::hash_key(key.trim()).as_str())
    );
    // Counters carry on from Bun's values (77 bytes, 6 rows).
    assert_eq!(meta(&db, "kv_bytes").as_deref(), Some("77"));
    st.kv_set("fixture", "new", "12345", None).expect("set");
    st.kv_remove("fixture", "bom").expect("rm");
    assert_eq!(meta(&db, "kv_bytes").as_deref(), Some("80")); // 77 + 3+5 - 3+2
    assert_eq!(meta(&db, "kv_rows").as_deref(), Some("6"));
    st.append_log("fixture", "server/x.js", "log", "third")
        .expect("log");
    let c = Connection::open(&db).expect("open");
    let logs: Vec<(i64, String)> = c
        .prepare("SELECT id, message FROM logs ORDER BY id")
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(
        logs,
        [
            (1, "hello from setup".to_owned()),
            (2, "an error line".to_owned()),
            (3, "third".to_owned())
        ]
    );
    assert_eq!(
        rec.take(),
        [
            "fixture set new=12345",
            "fixture delete bom",
            "fixture log server/x.js log third"
        ]
    );
}

#[test]
fn migrates_a_legacy_database() {
    // A kv table from before visibility classes and a meta table from before
    // quotas, as in conformance/persistence.test.ts.
    let dir = tempfile::tempdir().expect("tempdir");
    let data = site(dir.path(), "old").join("data");
    std::fs::create_dir(&data).expect("mkdir");
    let db = data.join("db.sqlite");
    {
        let c = Connection::open(&db).expect("open");
        c.execute_batch(
            "CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO kv VALUES ('old', '\"legacy\"', 1);
             INSERT INTO kv VALUES ('old2', '1234567890', 2);
             INSERT INTO kv VALUES ('ünï', 'é', 3);
             INSERT INTO meta VALUES ('deploy_key_hash', 'abc');",
        )
        .expect("seed");
    }
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            bytes: 1000,
            rows: 4,
            user_keys: 100,
        },
    );
    assert_eq!(
        st.kv_class("old", "old").expect("class"),
        KvClass::Readwrite
    );
    assert_eq!(columns(&db), ["key", "value", "updated_at", "class"]);
    // Seeded from the rows: old(3)+8, old2(4)+10, ünï(5)+é(2) = 32 bytes, 3 rows.
    assert_eq!(meta(&db, "kv_bytes").as_deref(), Some("32"));
    assert_eq!(meta(&db, "kv_rows").as_deref(), Some("3"));
    assert_eq!(
        st.meta_get("old", "deploy_key_hash")
            .expect("meta")
            .as_deref(),
        Some("abc")
    );
    st.kv_set("old", "fourth", "1", None).expect("4th row fits");
    assert!(matches!(
        st.kv_set("old", "fifth", "1", None),
        Err(KvError::Quota(m)) if m == "site key limit exceeded (4 keys)"
    ));
    let c = Connection::open(&db).expect("open");
    let tables: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .expect("prepare")
        .query_map([], |r| r.get(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(tables, ["kv", "logs", "meta", "sqlite_sequence"]);
}

#[test]
fn quotas_count_utf8_bytes_and_free_on_overwrite_and_delete() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "q");
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            bytes: 1000,
            rows: 4,
            user_keys: 2,
        },
    );
    let quota = |r: Result<(), KvError>| match r {
        Err(KvError::Quota(m)) => m,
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
    let db = dir.path().join("q/data/db.sqlite");
    assert_eq!(meta(&db, "kv_bytes").as_deref(), Some("1000"));
    assert_eq!(meta(&db, "kv_rows").as_deref(), Some("2"));

    // Per-user keys: the cap is per user:<id>: prefix; overwrites are fine.
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "u");
    let (st, _) = storage(
        dir.path(),
        KvQuota {
            bytes: 1_000_000_000,
            rows: 1_000_000_000,
            user_keys: 2,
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
        assert!(matches!(st.kv_set("c", "j", bad, None), Err(KvError::NotJson)), "{bad:?}");
    }
    st.kv_set("c", "j", " {\"b\": 1.50} ", None).expect("json");
    assert_eq!(st.kv_get("c", "j").expect("get").as_deref(), Some(" {\"b\": 1.50} "));
    st.kv_remove("c", "j").expect("rm");
    // The user: prefix is case-sensitive: USER:u:k is an ordinary key.
    assert_eq!(st.kv_visible_keys("c").expect("keys"), ["USER:u:k", "config"]);
    assert_eq!(
        st.kv_keys("c").expect("keys"),
        ["USER:u:k", "config", "secret", "user:u:k"]
    );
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
    let c = Connection::open(dir.path().join("l/data/db.sqlite")).expect("open");
    let (n, min, max): (i64, i64, i64) = c
        .query_row("SELECT COUNT(*), MIN(id), MAX(id) FROM logs", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("count");
    assert_eq!((n, min, max), (1000, 6, 1005));
}

#[test]
fn never_creates_a_site_directory_and_reads_meta_without_creating() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    assert!(matches!(st.ensure_db("ghost"), Err(KvError::NoSite)));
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
fn close_db_lets_a_recreated_site_start_fresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    site(dir.path(), "p");
    let (st, _) = storage(dir.path(), DEFAULT_QUOTA);
    st.kv_set("p", "k", "\"old\"", None).expect("set");
    st.close_db("p");
    std::fs::remove_dir_all(dir.path().join("p")).expect("rm");
    assert!(matches!(st.kv_get("p", "k"), Err(KvError::NoSite)));
    site(dir.path(), "p");
    assert_eq!(st.kv_get("p", "k").expect("get"), None);
    assert!(st.kv_keys("p").expect("keys").is_empty());
}
