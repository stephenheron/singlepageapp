//! The server side of the sandbox: [`ServerHost`] implements
//! [`SandboxHost`] over the same storage, log and `.env` code the HTTP routes
//! use, so a `ctx.kv.set` from site code is checked against the same quotas
//! and classes, and announced on `/__events` exactly like a `PUT /__kv/<key>`.
//!
//! Every method runs on a sandbox worker thread (never on the async runtime),
//! so the blocking SQLite calls need no `spawn_blocking`.

use std::path::PathBuf;
use std::time::Instant;

use singlepage_sandbox::{HostError, SandboxHost, SqlOutcome, SqlStatement};

use crate::env::EnvCache;
use crate::sites;
use crate::storage::{KvClass, Storage, StorageError};

pub struct ServerHost {
    sites_dir: PathBuf,
    storage: Storage,
    env: EnvCache,
}

impl ServerHost {
    pub fn new(sites_dir: PathBuf, storage: Storage, env: EnvCache) -> ServerHost {
        ServerHost {
            sites_dir,
            storage,
            env,
        }
    }
}

/// A storage failure as user code sees it: the thrown `Error`'s message.
/// Quota errors keep their kind (the sandbox reports them as quota errors).
fn host_error(e: StorageError) -> HostError {
    match e {
        StorageError::Quota(msg) => HostError::quota(msg),
        other => HostError::other(other.to_string()),
    }
}

impl SandboxHost for ServerHost {
    fn site_dir(&self, site: &str) -> PathBuf {
        sites::site_dir(&self.sites_dir, site)
    }

    fn kv_get(&self, site: &str, key: &str) -> Result<Option<String>, HostError> {
        self.storage.kv_get(site, key).map_err(host_error)
    }

    fn kv_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
        class: Option<&str>,
    ) -> Result<(), HostError> {
        let class = KvClass::parse_optional(class).map_err(host_error)?;
        self.storage
            .kv_set(site, key, value, class)
            .map_err(host_error)
    }

    fn kv_set_class(&self, site: &str, key: &str, class: &str) -> Result<(), HostError> {
        let class = KvClass::parse(class).map_err(host_error)?;
        self.storage
            .kv_set_class(site, key, class)
            .map_err(host_error)
    }

    fn kv_remove(&self, site: &str, key: &str) -> Result<(), HostError> {
        self.storage.kv_remove(site, key).map_err(host_error)
    }

    fn kv_keys(&self, site: &str) -> Result<Vec<String>, HostError> {
        self.storage.kv_keys(site).map_err(host_error)
    }

    fn sql_run(
        &self,
        site: &str,
        statements: &[SqlStatement],
        deadline: Instant,
    ) -> Result<Vec<SqlOutcome>, HostError> {
        self.storage
            .sql_run(site, statements, deadline)
            .map_err(host_error)
    }

    fn sql_exec(&self, site: &str, script: &str, deadline: Instant) -> Result<(), HostError> {
        self.storage
            .sql_exec(site, script, deadline)
            .map_err(host_error)
    }

    fn append_log(&self, site: &str, source: &str, level: &str, message: &str) {
        // `appendLog` from the sandbox never throws into user code; a site
        // deleted mid-run just loses the line.
        if let Err(e) = self.storage.append_log(site, source, level, message) {
            eprintln!("log append failed for {site}: {e}");
        }
    }

    fn read_env(&self, site: &str) -> Vec<(String, String)> {
        self.env
            .read(site)
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::KvQuota;
    use crate::events::{KvChange, StorageEvents};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl StorageEvents for Recorder {
        fn kv_changed(&self, site: &str, change: KvChange<'_>) {
            let line = match change {
                KvChange::Set { key, value } => format!("{site} set {key}={value}"),
                KvChange::Delete { key } => format!("{site} delete {key}"),
            };
            self.0.lock().expect("lock").push(line);
        }
    }

    fn host(quota: KvQuota) -> (tempfile::TempDir, ServerHost, Arc<Recorder>) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("site dir");
        let events = Arc::new(Recorder::default());
        let storage = Storage::new(dir.path().to_path_buf(), quota, u64::MAX, events.clone());
        let env = EnvCache::new(dir.path().to_path_buf());
        let h = ServerHost::new(dir.path().to_path_buf(), storage, env);
        (dir, h, events)
    }

    fn quota() -> KvQuota {
        KvQuota::UNLIMITED
    }

    #[test]
    fn kv_round_trip_with_classes_and_events() {
        let (_dir, h, events) = host(quota());
        h.kv_set("s", "a", "1", None).expect("set");
        h.kv_set("s", "p", "\"secret\"", Some("private"))
            .expect("set private");
        // An empty class keeps the existing one.
        h.kv_set("s", "p", "\"again\"", Some(""))
            .expect("keep class");
        assert_eq!(h.kv_get("s", "a").expect("get"), Some("1".to_owned()));
        assert_eq!(h.kv_get("s", "missing").expect("get"), None);
        assert_eq!(h.kv_keys("s").expect("keys"), ["a", "p"]);
        h.kv_set_class("s", "a", "readonly").expect("class");
        h.kv_remove("s", "a").expect("remove");
        assert_eq!(h.kv_keys("s").expect("keys"), ["p"]);
        // Private writes are never announced; the rest are, like HTTP writes.
        assert_eq!(*events.0.lock().expect("lock"), ["s set a=1", "s delete a"]);
    }

    #[test]
    fn invalid_class_and_quota_errors() {
        let (_dir, h, _) = host(KvQuota {
            rows: 1,
            ..KvQuota::UNLIMITED
        });
        let e = h
            .kv_set("s", "a", "1", Some("secret"))
            .expect_err("bad class");
        assert_eq!(e.message, "invalid kv class: secret");
        assert_eq!(e.kind, singlepage_sandbox::HostErrorKind::Other);
        let e = h.kv_set_class("s", "a", "").expect_err("empty class");
        assert_eq!(e.message, "invalid kv class: ");
        h.kv_set("s", "a", "1", None).expect("first row");
        let e = h.kv_set("s", "b", "1", None).expect_err("over quota");
        assert_eq!(e.kind, singlepage_sandbox::HostErrorKind::Quota);
        assert!(e.message.contains("limit exceeded"), "{}", e.message);
    }

    #[test]
    fn logs_env_and_site_dir() {
        let (dir, h, events) = host(quota());
        h.append_log("s", "server/x.js", "warn", "careful");
        let lines = h.storage.logs("s", None, 10).expect("logs");
        let lines: Vec<_> = lines
            .iter()
            .map(|l| (l.source.as_str(), l.level.as_str(), l.message.as_str()))
            .collect();
        assert_eq!(lines, [("server/x.js", "warn", "careful")]);
        // Log lines are not storage events: pages never see them.
        assert!(events.0.lock().expect("lock").is_empty());
        // A missing site loses the line without panicking.
        h.append_log("gone", "cron", "error", "x");
        assert!(h.read_env("s").is_empty());
        std::fs::write(dir.path().join("s/.env"), "A=1\nB=\"two words\"\n").expect("env");
        assert_eq!(
            h.read_env("s"),
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "two words".to_owned())
            ]
        );
        assert_eq!(h.site_dir("s"), dir.path().join("s"));
        // Site code never creates a deleted site's database.
        assert!(h.kv_set("gone", "k", "1", None).is_err());
        assert!(!dir.path().join("gone").exists());
    }
}
