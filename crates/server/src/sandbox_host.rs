//! The server side of the sandbox: [`ServerHost`] implements
//! [`SandboxHost`] over the same storage, log and `.env` code the HTTP routes
//! use, so a `ctx.kv.set` from site code is checked against the same quotas
//! and classes, and announced on `/__events` exactly like a `PUT /__kv/<key>`.
//!
//! Every method runs on a sandbox worker thread (never on the async runtime),
//! so the blocking SQLite calls need no `spawn_blocking`. `ctx.files` goes
//! through the same async [`FileStore`] as the HTTP routes, entered with
//! `Handle::block_on`: worker threads are plain threads, never the
//! runtime's, so blocking one blocks only its own context.

use std::path::PathBuf;
use std::time::Instant;

use axum::body::Body;
use singlepage_sandbox::{
    HostError, ListPage, ListQuery, MAX_FILES_CALL_BYTES, ObjectInfo, PutOptions, SandboxHost,
    SqlOutcome, SqlStatement,
};
use tokio::runtime::Handle;

use crate::env::EnvCache;
use crate::files::{FileError, FileStore, WriteOptions};
use crate::sites;
use crate::storage::files_db::Preconditions;
use crate::storage::{KvClass, Storage, StorageError};

pub struct ServerHost {
    sites_dir: PathBuf,
    storage: Storage,
    env: EnvCache,
    files: FileStore,
    /// The runtime `ctx.files` runs the file store on; `None` when the
    /// server was built outside one (some tests), where `ctx.files` fails.
    rt: Option<Handle>,
}

impl ServerHost {
    pub fn new(
        sites_dir: PathBuf,
        storage: Storage,
        env: EnvCache,
        files: FileStore,
        rt: Option<Handle>,
    ) -> ServerHost {
        ServerHost {
            sites_dir,
            storage,
            env,
            files,
            rt,
        }
    }

    /// Run a file store call (`ctx.files.<call>`) to completion on the
    /// server's runtime.
    fn block_on<T>(
        &self,
        call: &'static str,
        f: impl std::future::Future<Output = Result<T, FileError>>,
    ) -> Result<T, HostError> {
        let Some(rt) = &self.rt else {
            return Err(HostError::other("ctx.files: no async runtime"));
        };
        rt.block_on(f).map_err(|e| file_error(call, e))
    }
}

/// A file store failure in `ctx.files.<call>` as site code sees it. Quota
/// errors keep their kind; arguments out of range are `RangeError`s.
fn file_error(call: &str, e: FileError) -> HostError {
    match e {
        FileError::Quota(_) | FileError::DiskFull => HostError::quota(e.to_string()),
        FileError::BadKey(m) | FileError::BadRequest(m) => HostError::range(m),
        // A read of more than one call may move.
        FileError::TooLarge(max) if call == "get" => HostError::range(format!(
            "ctx.files.get: at most {max} bytes per call: read a range ({{ offset, length }}), \
             or return ctx.files.response(key)"
        )),
        // A write over the per-object cap.
        FileError::TooLarge(max) => HostError::range(format!(
            "ctx.files.{call}: the object is larger than the per-object limit ({max} bytes)"
        )),
        FileError::NoSite => HostError::other("site directory does not exist"),
        other => HostError::other(other.to_string()),
    }
}

/// `ctx.files` options as the store's preconditions: an ETag given as bare
/// hex is matched as one.
fn preconditions(opts: &PutOptions) -> Preconditions {
    Preconditions {
        if_match: opts.if_match.clone(),
        if_none_match: opts.if_none_match.clone(),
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

    fn files_put(
        &self,
        site: &str,
        key: &str,
        bytes: Vec<u8>,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError> {
        let len = bytes.len() as u64;
        if len > MAX_FILES_CALL_BYTES {
            return Err(HostError::range(format!(
                "ctx.files.put: at most {MAX_FILES_CALL_BYTES} bytes per call"
            )));
        }
        let wo = WriteOptions {
            content_type: opts.content_type.clone(),
            default_type: opts.default_type.clone(),
            public: opts.public,
            preconditions: preconditions(opts),
            digest: None,
        };
        self.block_on("put", self.files.put(site, key, len, Body::from(bytes), wo))
    }

    fn files_get(
        &self,
        site: &str,
        key: &str,
        offset: u64,
        len: Option<u64>,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, HostError> {
        self.block_on(
            "get",
            self.files
                .read(site, key, offset, len, MAX_FILES_CALL_BYTES),
        )
    }

    fn files_head(&self, site: &str, key: &str) -> Result<Option<ObjectInfo>, HostError> {
        self.block_on("head", self.files.head(site, key))
    }

    fn files_delete(&self, site: &str, key: &str) -> Result<bool, HostError> {
        self.block_on("delete", self.files.delete(site, key))
    }

    fn files_list(&self, site: &str, q: &ListQuery) -> Result<ListPage, HostError> {
        self.block_on("list", self.files.list(site, q.clone()))
    }

    fn files_copy(
        &self,
        site: &str,
        from: &str,
        to: &str,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError> {
        let copied = self.files.copy(
            site,
            from,
            to,
            opts.content_type.clone(),
            opts.public,
            preconditions(opts),
        );
        match self.block_on("copy", copied) {
            Err(e) if e.message == FileError::NotFound.to_string() => {
                Err(HostError::other(format!("no such object: {from}")))
            }
            other => other,
        }
    }

    fn files_set_public(&self, site: &str, key: &str, public: bool) -> Result<(), HostError> {
        match self.block_on(
            "setPublic",
            self.files.update(site, key, Some(public), None),
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.message == FileError::NotFound.to_string() => {
                Err(HostError::other(format!("no such object: {key}")))
            }
            Err(e) => Err(e),
        }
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
        let files = crate::files::FileStore::local(
            storage.clone(),
            dir.path().to_path_buf(),
            crate::config::FileLimits::UNLIMITED,
        );
        let h = ServerHost::new(dir.path().to_path_buf(), storage, env, files, None);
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

    /// A host with a file store whose caps are `limits`, on this runtime.
    fn files_host(limits: crate::config::FileLimits) -> (tempfile::TempDir, Arc<ServerHost>) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("site dir");
        let storage = Storage::new(
            dir.path().to_path_buf(),
            KvQuota::UNLIMITED,
            u64::MAX,
            Arc::new(Recorder::default()),
        );
        let env = EnvCache::new(dir.path().to_path_buf());
        let files = FileStore::local(storage.clone(), dir.path().to_path_buf(), limits);
        let h = ServerHost::new(
            dir.path().to_path_buf(),
            storage,
            env,
            files,
            Some(Handle::current()),
        );
        (dir, Arc::new(h))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ctx_files_goes_through_the_file_store() {
        let (_dir, h) = files_host(crate::config::FileLimits {
            bytes: 20 * 1024 * 1024,
            ..crate::config::FileLimits::UNLIMITED
        });
        // Sandbox workers are plain threads: so is spawn_blocking's.
        tokio::task::spawn_blocking(move || {
            let opts = PutOptions::default();
            let info = h
                .files_put("s", "a/b.txt", b"hello".to_vec(), &opts)
                .expect("put");
            assert_eq!(info.content_type, "text/plain; charset=utf-8");
            let (got, bytes) = h
                .files_get("s", "a/b.txt", 1, Some(3))
                .expect("get")
                .expect("found");
            assert_eq!((got.size, bytes.as_slice()), (5, &b"ell"[..]));
            assert!(h.files_get("s", "nope", 0, None).expect("get").is_none());
            assert!(h.files_head("s", "nope").expect("head").is_none());
            assert!(!h.files_delete("s", "nope").expect("delete"));

            let past = h.files_get("s", "a/b.txt", 6, None).expect_err("offset");
            assert_eq!(past.kind, singlepage_sandbox::HostErrorKind::Range);
            let big = h
                .files_put("s", "big", vec![0; 16 * 1024 * 1024 + 1], &opts)
                .expect_err("over 16 MiB");
            assert_eq!(big.kind, singlepage_sandbox::HostErrorKind::Range);
            h.files_put("s", "max", vec![0; 16 * 1024 * 1024], &opts)
                .expect("16 MiB is allowed");
            let quota = h
                .files_put("s", "more", vec![0; 4 * 1024 * 1024], &opts)
                .expect_err("quota");
            assert_eq!(quota.kind, singlepage_sandbox::HostErrorKind::Quota);
            assert_eq!(
                quota.message,
                "site file storage limit exceeded (20971520 bytes)"
            );

            let pre = PutOptions {
                if_none_match: Some("*".into()),
                ..PutOptions::default()
            };
            let failed = h
                .files_put("s", "a/b.txt", b"x".to_vec(), &pre)
                .expect_err("412");
            assert_eq!(failed.message, "precondition failed");
            let copy = h.files_copy("s", "a/b.txt", "c.txt", &opts).expect("copy");
            assert_eq!(copy.sha256, info.sha256);
            assert_eq!(
                h.files_copy("s", "nope", "x", &opts)
                    .expect_err("missing")
                    .message,
                "no such object: nope"
            );
            h.files_set_public("s", "c.txt", true).expect("public");
            assert!(
                h.files_head("s", "c.txt")
                    .expect("head")
                    .expect("found")
                    .public
            );
            let page = h
                .files_list(
                    "s",
                    &ListQuery {
                        delimiter: "/".into(),
                        limit: 1000,
                        ..ListQuery::default()
                    },
                )
                .expect("list");
            assert_eq!(page.prefixes, ["a/"]);
            assert_eq!(page.objects.len(), 2);
        })
        .await
        .expect("join");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ctx_files_errors_name_their_call_and_types_are_kept() {
        let (_dir, h) = files_host(crate::config::FileLimits {
            object_bytes: 10,
            ..crate::config::FileLimits::UNLIMITED
        });
        tokio::task::spawn_blocking(move || {
            let big = h
                .files_put("s", "k", vec![0; 11], &PutOptions::default())
                .expect_err("over the per-object cap");
            assert_eq!(
                big.message,
                "ctx.files.put: the object is larger than the per-object limit (10 bytes)"
            );
            // A string's default type applies to a new key only; an
            // overwrite without a type keeps the stored one.
            let text = PutOptions {
                default_type: Some("text/plain; charset=utf-8".into()),
                ..PutOptions::default()
            };
            let typed = PutOptions {
                content_type: Some("text/csv".into()),
                ..PutOptions::default()
            };
            assert_eq!(
                h.files_put("s", "n.bin", b"x".to_vec(), &text)
                    .expect("put")
                    .content_type,
                "text/plain; charset=utf-8"
            );
            h.files_put("s", "t.txt", b"x".to_vec(), &typed)
                .expect("put");
            assert_eq!(
                h.files_put("s", "t.txt", b"y".to_vec(), &text)
                    .expect("put")
                    .content_type,
                "text/csv"
            );
        })
        .await
        .expect("join");
    }
}
