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
