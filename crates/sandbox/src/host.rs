//! The server-side capabilities the sandbox calls into: KV, logs, `.env` and
//! where a site's files live. The server implements [`SandboxHost`]; tests use
//! [`MemoryHost`].
//!
//! Every method is synchronous and is called on a sandbox worker thread (never
//! on the caller's async runtime), so a blocking SQLite call is fine here.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// A host call that failed. Surfaces in site code as a thrown `Error` with
/// exactly `message` (e.g. `ctx.kv.set` over quota throws).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub kind: HostErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostErrorKind {
    /// A write would exceed a per-site storage quota.
    Quota,
    /// An argument out of range (site code sees a `RangeError`).
    Range,
    /// Anything else (an invalid kv class, a storage failure).
    Other,
}

impl HostError {
    pub fn quota(message: impl Into<String>) -> Self {
        Self {
            kind: HostErrorKind::Quota,
            message: message.into(),
        }
    }
    pub fn range(message: impl Into<String>) -> Self {
        Self {
            kind: HostErrorKind::Range,
            message: message.into(),
        }
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            kind: HostErrorKind::Other,
            message: message.into(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HostError {}

/// One SQLite value, as it crosses the `ctx.sql` boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// A statement's parameters: `?` values in order, or `:name` / `@name` /
/// `$name` values by name (given without the prefix).
#[derive(Debug, Clone, PartialEq)]
pub enum SqlParams {
    Positional(Vec<SqlValue>),
    Named(Vec<(String, SqlValue)>),
}

/// One statement of a `ctx.sql` call.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlStatement {
    pub sql: String,
    pub params: SqlParams,
    /// Only the first row is wanted (`ctx.sql.get`): the host stops there.
    pub first_row_only: bool,
}

/// What one statement produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SqlOutcome {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
    /// Rows the statement inserted, updated or deleted (0 for anything else).
    pub changes: u64,
    pub last_insert_rowid: i64,
}

/// One stored object's metadata (`ctx.files`, `docs/file-storage.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    /// Hex SHA-256 of the content; the ETag is this in quotes.
    pub sha256: String,
    pub content_type: String,
    pub public: bool,
    /// Milliseconds since the Unix epoch.
    pub modified: i64,
}

/// One page of a listing: objects and rolled-up prefixes, in key order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListPage {
    pub objects: Vec<ObjectInfo>,
    pub prefixes: Vec<String>,
    /// The last key or prefix returned when more follow (pass it as `after`).
    pub next: Option<String>,
}

/// What to list: keys under `prefix`, after `after`, with keys continuing
/// past `delimiter` (when not empty) rolled up into prefixes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListQuery {
    pub prefix: String,
    pub delimiter: String,
    pub after: Option<String>,
    /// Entries of both lists together; 0 means the default (1000).
    pub limit: usize,
}

/// Options of a write (`ctx.files.put` and `copy`). `None` is "not given".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PutOptions {
    /// The type to store; `None` keeps an existing object's type.
    pub content_type: Option<String>,
    /// The type for a new key written without one (`ctx.files.put` of a
    /// string: `text/plain; charset=utf-8`); `None` guesses from the key.
    pub default_type: Option<String>,
    pub public: Option<bool>,
    /// An ETag (quoted or bare hex) or `*`: write only if the object matches.
    pub if_match: Option<String>,
    /// `*` (write only if the key is new) or an ETag.
    pub if_none_match: Option<String>,
}

/// The most bytes one `ctx.files.put` or `ctx.files.get` moves.
pub const MAX_FILES_CALL_BYTES: u64 = 16 * 1024 * 1024;

/// What the sandbox needs from the server: storage, logs and `.env`.
pub trait SandboxHost: Send + Sync + 'static {
    /// `sites/<site>`: the root every script and module import must stay inside.
    fn site_dir(&self, site: &str) -> PathBuf;
    /// The stored JSON text, or `None`.
    fn kv_get(&self, site: &str, key: &str) -> Result<Option<String>, HostError>;
    /// `class` is `None` for "keep the existing class" (no class given in
    /// site code). Validates the class and enforces quotas.
    fn kv_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
        class: Option<&str>,
    ) -> Result<(), HostError>;
    /// `kvSetClass`.
    fn kv_set_class(&self, site: &str, key: &str, class: &str) -> Result<(), HostError>;
    /// `kvRemove`.
    fn kv_remove(&self, site: &str, key: &str) -> Result<(), HostError>;
    /// Every key, sorted.
    fn kv_keys(&self, site: &str) -> Result<Vec<String>, HostError>;
    /// `ctx.sql`: run `statements` against the site's own database, in
    /// one transaction when there are several, stopping at `deadline`.
    fn sql_run(
        &self,
        site: &str,
        statements: &[SqlStatement],
        deadline: Instant,
    ) -> Result<Vec<SqlOutcome>, HostError>;
    /// `ctx.sql.exec`: run a script of statements without parameters, in one
    /// transaction, stopping at `deadline`.
    fn sql_exec(&self, site: &str, script: &str, deadline: Instant) -> Result<(), HostError>;
    /// `appendLog`. Infallible from the sandbox's point of view.
    fn append_log(&self, site: &str, source: &str, level: &str, message: &str);
    /// The parsed `.env` (empty if absent).
    fn read_env(&self, site: &str) -> Vec<(String, String)>;
    /// `ctx.files.put`: store `bytes` (at most [`MAX_FILES_CALL_BYTES`]) as
    /// `key`. A failed precondition is an error `precondition failed`; quota
    /// errors have the `Quota` kind.
    fn files_put(
        &self,
        site: &str,
        key: &str,
        bytes: Vec<u8>,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError>;
    /// `ctx.files.get`: the object and `len` of its bytes from `offset` (to
    /// its end for `None`), or `None` if there is no such object. More than
    /// [`MAX_FILES_CALL_BYTES`], or an offset past the end, is a `Range`
    /// error.
    fn files_get(
        &self,
        site: &str,
        key: &str,
        offset: u64,
        len: Option<u64>,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, HostError>;
    /// `ctx.files.head`.
    fn files_head(&self, site: &str, key: &str) -> Result<Option<ObjectInfo>, HostError>;
    /// `ctx.files.delete`: whether it existed.
    fn files_delete(&self, site: &str, key: &str) -> Result<bool, HostError>;
    /// `ctx.files.list`.
    fn files_list(&self, site: &str, q: &ListQuery) -> Result<ListPage, HostError>;
    /// `ctx.files.copy`: `to` gets `from`'s bytes; the type is `from`'s
    /// unless given.
    fn files_copy(
        &self,
        site: &str,
        from: &str,
        to: &str,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError>;
    /// `ctx.files.setPublic`; an error if there is no such object.
    fn files_set_public(&self, site: &str, key: &str, public: bool) -> Result<(), HostError>;
}

/// One row of [`MemoryHost`]'s log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub site: String,
    pub source: String,
    pub level: String,
    pub message: String,
}

#[derive(Default)]
struct MemoryState {
    /// site -> key -> (value, class)
    kv: HashMap<String, BTreeMap<String, (String, String)>>,
    logs: Vec<LogLine>,
    max_keys: Option<usize>,
    /// Every `sql_run` batch and `sql_exec` script, in order.
    sql: Vec<SqlCall>,
    /// site -> key -> (info, bytes)
    files: HashMap<String, BTreeMap<String, (ObjectInfo, Vec<u8>)>>,
}

/// A `ctx.sql` call [`MemoryHost`] received.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlCall {
    Run(Vec<SqlStatement>),
    Exec(String),
}

/// An in-memory [`SandboxHost`] for tests: sites live under `root`, KV and logs
/// in memory, `.env` is read (with a small dotenv parser) from the site dir.
///
/// It has no SQL engine: `sql_run` echoes each statement back as one row
/// whose columns are `sql` and then the parameters (`0`, `1`, ... or their
/// names), with `changes` 1 and `last_insert_rowid` the statement's index.
/// A statement whose text starts with `fail:` fails with the rest as the
/// message. [`MemoryHost::sql_calls`] has what arrived.
pub struct MemoryHost {
    root: PathBuf,
    state: Mutex<MemoryState>,
}

const KV_CLASSES: [&str; 3] = ["private", "readonly", "readwrite"];

impl MemoryHost {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            state: Mutex::new(MemoryState::default()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Make `kv_set` fail with a quota error once a site holds `n` keys.
    pub fn set_max_keys(&self, n: Option<usize>) {
        self.lock().max_keys = n;
    }

    /// The stored value and class of a key.
    pub fn kv_entry(&self, site: &str, key: &str) -> Option<(String, String)> {
        self.lock().kv.get(site).and_then(|m| m.get(key).cloned())
    }

    pub fn logs(&self) -> Vec<LogLine> {
        self.lock().logs.clone()
    }

    pub fn sql_calls(&self) -> Vec<SqlCall> {
        self.lock().sql.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        // A panicking test thread must not poison every later assertion.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn check_class(class: &str) -> Result<(), HostError> {
    if KV_CLASSES.contains(&class) {
        Ok(())
    } else {
        Err(HostError::other(format!("invalid kv class: {class}")))
    }
}

impl SandboxHost for MemoryHost {
    fn site_dir(&self, site: &str) -> PathBuf {
        self.root.join(site)
    }

    fn kv_get(&self, site: &str, key: &str) -> Result<Option<String>, HostError> {
        Ok(self
            .lock()
            .kv
            .get(site)
            .and_then(|m| m.get(key))
            .map(|(v, _)| v.clone()))
    }

    fn kv_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
        class: Option<&str>,
    ) -> Result<(), HostError> {
        if let Some(c) = class {
            check_class(c)?;
        }
        let mut st = self.lock();
        let max = st.max_keys;
        let map = st.kv.entry(site.to_owned()).or_default();
        if let Some(max) = max
            && !map.contains_key(key)
            && map.len() >= max
        {
            return Err(HostError::quota(format!(
                "site key limit exceeded ({max} keys)"
            )));
        }
        let class = match (class, map.get(key)) {
            (Some(c), _) => c.to_owned(),
            (None, Some((_, c))) => c.clone(),
            (None, None) => "readwrite".to_owned(),
        };
        map.insert(key.to_owned(), (value.to_owned(), class));
        Ok(())
    }

    fn kv_set_class(&self, site: &str, key: &str, class: &str) -> Result<(), HostError> {
        check_class(class)?;
        if let Some((_, c)) = self.lock().kv.get_mut(site).and_then(|m| m.get_mut(key)) {
            *c = class.to_owned();
        }
        Ok(())
    }

    fn kv_remove(&self, site: &str, key: &str) -> Result<(), HostError> {
        if let Some(m) = self.lock().kv.get_mut(site) {
            m.remove(key);
        }
        Ok(())
    }

    fn kv_keys(&self, site: &str) -> Result<Vec<String>, HostError> {
        Ok(self
            .lock()
            .kv
            .get(site)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default())
    }

    fn sql_run(
        &self,
        _site: &str,
        statements: &[SqlStatement],
        _deadline: Instant,
    ) -> Result<Vec<SqlOutcome>, HostError> {
        self.lock().sql.push(SqlCall::Run(statements.to_vec()));
        statements
            .iter()
            .enumerate()
            .map(|(i, st)| {
                if let Some(msg) = st.sql.strip_prefix("fail:") {
                    return Err(HostError::other(msg.trim()));
                }
                let mut columns = vec!["sql".to_owned()];
                let mut row = vec![SqlValue::Text(st.sql.clone())];
                match &st.params {
                    SqlParams::Positional(values) => {
                        for (j, v) in values.iter().enumerate() {
                            columns.push(j.to_string());
                            row.push(v.clone());
                        }
                    }
                    SqlParams::Named(pairs) => {
                        for (name, v) in pairs {
                            columns.push(name.clone());
                            row.push(v.clone());
                        }
                    }
                }
                Ok(SqlOutcome {
                    columns,
                    rows: vec![row],
                    changes: 1,
                    last_insert_rowid: i64::try_from(i).unwrap_or(i64::MAX),
                })
            })
            .collect()
    }

    fn sql_exec(&self, _site: &str, script: &str, _deadline: Instant) -> Result<(), HostError> {
        self.lock().sql.push(SqlCall::Exec(script.to_owned()));
        match script.strip_prefix("fail:") {
            Some(msg) => Err(HostError::other(msg.trim())),
            None => Ok(()),
        }
    }

    fn append_log(&self, site: &str, source: &str, level: &str, message: &str) {
        self.lock().logs.push(LogLine {
            site: site.to_owned(),
            source: source.to_owned(),
            level: level.to_owned(),
            message: message.to_owned(),
        });
    }

    fn read_env(&self, site: &str) -> Vec<(String, String)> {
        std::fs::read_to_string(self.site_dir(site).join(".env"))
            .map(|s| parse_dotenv(&s))
            .unwrap_or_default()
    }

    fn files_put(
        &self,
        site: &str,
        key: &str,
        bytes: Vec<u8>,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError> {
        let mut st = self.lock();
        let map = st.files.entry(site.to_owned()).or_default();
        let current = map.get(key).map(|(i, _)| i);
        if !memory_preconditions(opts, current) {
            return Err(HostError::other("precondition failed"));
        }
        let info = ObjectInfo {
            key: key.to_owned(),
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            content_type: opts
                .content_type
                .clone()
                .or_else(|| current.map(|i| i.content_type.clone()))
                .or_else(|| opts.default_type.clone())
                .unwrap_or_else(|| "application/octet-stream".to_owned()),
            public: opts
                .public
                .unwrap_or_else(|| current.is_some_and(|i| i.public)),
            modified: now_ms(),
        };
        map.insert(key.to_owned(), (info.clone(), bytes));
        Ok(info)
    }

    fn files_get(
        &self,
        site: &str,
        key: &str,
        offset: u64,
        len: Option<u64>,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, HostError> {
        let st = self.lock();
        let Some((info, bytes)) = st.files.get(site).and_then(|m| m.get(key)) else {
            return Ok(None);
        };
        if offset > info.size {
            return Err(HostError::range("offset past the end of the object"));
        }
        let len = len.unwrap_or(info.size - offset).min(info.size - offset);
        if len > MAX_FILES_CALL_BYTES {
            return Err(HostError::range("too many bytes for one call"));
        }
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let end = start.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
        Ok(Some((info.clone(), bytes[start..end].to_vec())))
    }

    fn files_head(&self, site: &str, key: &str) -> Result<Option<ObjectInfo>, HostError> {
        Ok(self
            .lock()
            .files
            .get(site)
            .and_then(|m| m.get(key))
            .map(|(i, _)| i.clone()))
    }

    fn files_delete(&self, site: &str, key: &str) -> Result<bool, HostError> {
        Ok(self
            .lock()
            .files
            .get_mut(site)
            .is_some_and(|m| m.remove(key).is_some()))
    }

    fn files_list(&self, site: &str, q: &ListQuery) -> Result<ListPage, HostError> {
        let st = self.lock();
        let limit = if q.limit == 0 { 1000 } else { q.limit };
        let mut page = ListPage::default();
        let Some(map) = st.files.get(site) else {
            return Ok(page);
        };
        for (key, (info, _)) in map {
            let Some(rest) = key.strip_prefix(q.prefix.as_str()) else {
                continue;
            };
            let entry = match rest
                .find(q.delimiter.as_str())
                .filter(|_| !q.delimiter.is_empty())
            {
                Some(at) => key[..q.prefix.len() + at + q.delimiter.len()].to_owned(),
                None => key.clone(),
            };
            if q.after.as_ref().is_some_and(|a| entry <= *a) || page.prefixes.last() == Some(&entry)
            {
                continue;
            }
            if page.objects.len() + page.prefixes.len() == limit {
                let last = page.objects.last().map(|o| o.key.clone());
                page.next = [last, page.prefixes.last().cloned()]
                    .into_iter()
                    .flatten()
                    .max();
                break;
            }
            if entry == *key {
                page.objects.push(info.clone());
            } else {
                page.prefixes.push(entry);
            }
        }
        Ok(page)
    }

    fn files_copy(
        &self,
        site: &str,
        from: &str,
        to: &str,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError> {
        let (info, bytes) = {
            let st = self.lock();
            match st.files.get(site).and_then(|m| m.get(from)) {
                Some(found) => found.clone(),
                None => return Err(HostError::other(format!("no such object: {from}"))),
            }
        };
        let opts = PutOptions {
            content_type: opts.content_type.clone().or(Some(info.content_type)),
            ..opts.clone()
        };
        self.files_put(site, to, bytes, &opts)
    }

    fn files_set_public(&self, site: &str, key: &str, public: bool) -> Result<(), HostError> {
        match self.lock().files.get_mut(site).and_then(|m| m.get_mut(key)) {
            Some((info, _)) => {
                info.public = public;
                Ok(())
            }
            None => Err(HostError::other(format!("no such object: {key}"))),
        }
    }
}

/// [`MemoryHost`]'s `If-Match` / `If-None-Match`: `*` or one hex digest.
fn memory_preconditions(opts: &PutOptions, current: Option<&ObjectInfo>) -> bool {
    let matches =
        |tag: &str| current.is_some_and(|i| tag == "*" || tag.trim_matches('"') == i.sha256);
    opts.if_match.as_deref().is_none_or(matches)
        && !opts.if_none_match.as_deref().is_some_and(matches)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A small dotenv parser (KEY=VALUE, `#` comments, `export `, single/double
/// quotes; later keys win). Enough for tests; the server uses its own.
fn parse_dotenv(src: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim().to_owned();
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            v[1..v.len() - 1].to_owned()
        } else {
            v.split(" #").next().unwrap_or("").trim().to_owned()
        };
        out.retain(|(ek, _)| *ek != k);
        out.push((k, v));
    }
    out
}
