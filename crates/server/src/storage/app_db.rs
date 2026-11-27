//! `app.sqlite`: the site's own database, reached by server and cron code
//! through `ctx.sql`. The site owns its tables and its `user_version`; the
//! platform owns the file's role stamp, its size cap and what SQL may do.
//!
//! The connection is opened the first time a site uses `ctx.sql`, so sites
//! that never do have no file. Site SQL runs behind:
//!
//! - an authorizer that refuses `ATTACH`, `DETACH` and `VACUUM` (which
//!   attaches a database of its own), transaction statements
//!   (`ctx.sql` makes the transactions, so one call can't leave the shared
//!   connection inside one), pragmas outside a short read-only list (and
//!   `user_version`, the site's own), temporary objects (they live outside the
//!   size cap), virtual tables other than FTS and R*Tree, and
//!   `load_extension`;
//! - SQLite's defensive mode (no writable schema, no shadow-table writes),
//!   untrusted schema, no double-quoted string literals, and no attaching
//!   (`SQLITE_LIMIT_ATTACHED` 0, attach can't create or write files);
//! - `max_page_count` as the size cap (`SINGLEPAGE_MAX_SITE_SQL_BYTES`);
//! - a progress handler that stops a statement at the call's deadline;
//! - a cap on the result a call returns ([`MAX_RESULT_BYTES`]).
//!
//! `docs/sql.md` describes the API and these choices.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rusqlite::config::DbConfig;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Batch, Connection, ErrorCode, OpenFlags, Statement};
use singlepage_sandbox::{SqlOutcome, SqlParams, SqlStatement, SqlValue};

use super::{Schema, Storage, StorageError, lock, open_file};

/// The site's data: every commit is synced to disk (`FULL`).
pub(super) const SCHEMA: Schema = Schema {
    file: "app.sqlite",
    // "SPap"
    application_id: 0x5350_6170,
    version: 0,
    ddl: "",
    upgrades: &[],
    also_reads: &[],
    synchronous: "FULL",
    site_owned: true,
};

/// The most one call returns: values (8 bytes for a number or NULL, the
/// length of a text or blob) plus 16 bytes a row. The rows become JS values
/// on a 64 MB heap, so a larger result would only fail there.
pub(super) const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;
/// The longest SQL text one statement or script may be.
const MAX_SQL_LENGTH: i32 = 1024 * 1024;
/// The largest text or blob value.
const MAX_VALUE_LENGTH: i32 = 16 * 1024 * 1024;
/// Virtual-table modules a site may create.
const VTAB_MODULES: [&str; 5] = ["fts3", "fts4", "fts5", "rtree", "rtree_i32"];
/// Pragmas site SQL may read (and, for `user_version`, write).
const READABLE_PRAGMAS: [&str; 16] = [
    "application_id",
    "collation_list",
    "foreign_key_check",
    "foreign_key_list",
    "foreign_keys",
    "freelist_count",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "max_page_count",
    "page_count",
    "page_size",
    "quick_check",
    "table_info",
    "table_xinfo",
];

/// The site's connection and the state its authorizer shares.
pub(super) struct AppDb {
    conn: Connection,
    /// While set, statements are the platform's own (BEGIN, COMMIT, the
    /// migration record) and the authorizer lets them through.
    pub(super) internal: Arc<AtomicBool>,
    /// Why the authorizer last refused something, for the error message
    /// (SQLite itself only says "not authorized").
    pub(super) denied: Arc<Mutex<Option<String>>>,
    /// The size cap, for the quota message.
    pub(super) max_bytes: u64,
}

impl AppDb {
    pub(super) fn open(dir: &Path, max_bytes: u64) -> Result<AppDb, StorageError> {
        let mut conn = open_file(dir, &SCHEMA)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE, false)?;
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_LENGTH)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_VALUE_LENGTH)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let page_size: i64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        let page_size = u64::try_from(page_size).unwrap_or(4096).max(1);
        let pages = i64::try_from((max_bytes / page_size).clamp(1, u64::from(u32::MAX)))
            .unwrap_or(i64::from(u32::MAX));
        conn.pragma_update(None, "max_page_count", pages)?;

        let internal = Arc::new(AtomicBool::new(false));
        let denied = Arc::new(Mutex::new(None));
        let (i, d) = (Arc::clone(&internal), Arc::clone(&denied));
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if i.load(Ordering::Relaxed) {
                return Authorization::Allow;
            }
            match authorize(&ctx.action) {
                Ok(()) => Authorization::Allow,
                Err(reason) => {
                    *lock(&d) = Some(reason);
                    Authorization::Deny
                }
            }
        }))?;
        Ok(AppDb {
            conn,
            internal,
            denied,
            max_bytes,
        })
    }

    /// The connection, for the platform's own reads.
    pub(super) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Run one of the platform's own statements (past the authorizer).
    fn internal(&self, sql: &str) -> rusqlite::Result<()> {
        self.internal.store(true, Ordering::Relaxed);
        let r = self.conn.execute_batch(sql);
        self.internal.store(false, Ordering::Relaxed);
        r
    }

    /// Run `f` with statements stopped at `deadline`, in a transaction when
    /// `transaction` is set. However `f` ends, the connection is left outside
    /// any transaction and without the progress handler.
    pub(super) fn guarded<T>(
        &mut self,
        deadline: Instant,
        transaction: bool,
        f: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        *lock(&self.denied) = None;
        self.conn
            .progress_handler(1000, Some(move || Instant::now() >= deadline))?;
        let out = (|| {
            if transaction {
                self.internal("BEGIN IMMEDIATE")
                    .map_err(|e| self.error(e))?;
            }
            let out = f(&self.conn)?;
            if transaction {
                self.internal("COMMIT").map_err(|e| self.error(e))?;
            }
            Ok(out)
        })();
        if !self.conn.is_autocommit() {
            let _ = self.internal("ROLLBACK");
        }
        self.conn.progress_handler(0, None::<fn() -> bool>)?;
        out
    }

    /// A SQLite error as site code sees it.
    fn error(&self, e: rusqlite::Error) -> StorageError {
        sql_error(e, &self.denied, self.max_bytes)
    }
}

/// What site SQL may do (see the module docs). `Err` is the reason.
fn authorize(action: &AuthAction<'_>) -> Result<(), String> {
    if let Some(table) = changed_table(action)
        && table.eq_ignore_ascii_case(super::migrations::TABLE)
    {
        return Err(format!(
            "{} is kept by the platform: site SQL can read it but not change it",
            super::migrations::TABLE
        ));
    }
    match action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Insert { .. }
        | AuthAction::Update { .. }
        | AuthAction::Delete { .. }
        | AuthAction::Recursive
        | AuthAction::CreateTable { .. }
        | AuthAction::CreateIndex { .. }
        | AuthAction::CreateTrigger { .. }
        | AuthAction::CreateView { .. }
        | AuthAction::DropTable { .. }
        | AuthAction::DropIndex { .. }
        | AuthAction::DropTrigger { .. }
        | AuthAction::DropView { .. }
        | AuthAction::DropVtable { .. }
        | AuthAction::AlterTable { .. }
        | AuthAction::Reindex { .. }
        | AuthAction::Analyze { .. } => Ok(()),
        AuthAction::Function { function_name } => {
            if function_name.eq_ignore_ascii_case("load_extension") {
                Err("load_extension is not allowed".to_owned())
            } else {
                Ok(())
            }
        }
        AuthAction::CreateVtable { module_name, .. } => {
            if VTAB_MODULES
                .iter()
                .any(|m| m.eq_ignore_ascii_case(module_name))
            {
                Ok(())
            } else {
                Err(format!(
                    "virtual tables using {module_name} are not allowed (fts3, fts4, fts5 and rtree are)"
                ))
            }
        }
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } => {
            let name = pragma_name.to_ascii_lowercase();
            // A pragma with an argument is a write, except the ones whose
            // argument names a table or an index.
            let reads_with_argument = [
                "foreign_key_check",
                "foreign_key_list",
                "index_info",
                "index_list",
                "index_xinfo",
                "integrity_check",
                "quick_check",
                "table_info",
                "table_xinfo",
            ];
            if name == "user_version"
                || (READABLE_PRAGMAS.contains(&name.as_str())
                    && (pragma_value.is_none() || reads_with_argument.contains(&name.as_str())))
            {
                Ok(())
            } else if pragma_value.is_some() {
                Err(format!("PRAGMA {name} = ... is not allowed"))
            } else {
                Err(format!("PRAGMA {name} is not allowed"))
            }
        }
        AuthAction::Transaction { .. } | AuthAction::Savepoint { .. } => Err(
            "transaction statements are not allowed: use ctx.sql.batch or ctx.sql.exec, which run \
             in one transaction"
                .to_owned(),
        ),
        // VACUUM attaches a database of its own, so it lands here too. Free
        // pages are reused, so the file never needs one to stay in its cap.
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => {
            Err("ATTACH, DETACH and VACUUM are not allowed".to_owned())
        }
        AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. } => Err("temporary objects are not allowed".to_owned()),
        _ => Err("this statement is not allowed".to_owned()),
    }
}

/// The table a schema or data change acts on, if it is one.
fn changed_table<'a>(action: &AuthAction<'a>) -> Option<&'a str> {
    match *action {
        AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. }
        | AuthAction::Delete { table_name }
        | AuthAction::CreateTable { table_name }
        | AuthAction::CreateIndex { table_name, .. }
        | AuthAction::CreateTrigger { table_name, .. }
        | AuthAction::DropTable { table_name }
        | AuthAction::DropIndex { table_name, .. }
        | AuthAction::DropTrigger { table_name, .. }
        | AuthAction::AlterTable { table_name, .. } => Some(table_name),
        _ => None,
    }
}

/// A SQLite error as site code sees it: SQLite's own message, the
/// authorizer's reason, or the quota.
pub(super) fn sql_error(
    e: rusqlite::Error,
    denied: &Mutex<Option<String>>,
    max_bytes: u64,
) -> StorageError {
    match e {
        rusqlite::Error::SqliteFailure(f, msg) => match f.code {
            ErrorCode::DiskFull => StorageError::Quota(format!(
                "site sql storage limit exceeded ({max_bytes} bytes)"
            )),
            ErrorCode::OperationInterrupted => {
                StorageError::Sql("sql statement stopped at the call's deadline".to_owned())
            }
            ErrorCode::AuthorizationForStatementDenied => StorageError::Sql(
                lock(denied)
                    .take()
                    .unwrap_or_else(|| "not authorized".to_owned()),
            ),
            _ => StorageError::Sql(msg.unwrap_or_else(|| f.to_string())),
        },
        rusqlite::Error::MultipleStatement => StorageError::Sql(
            "ctx.sql runs one statement at a time: use ctx.sql.exec for a script or \
             ctx.sql.batch for several statements"
                .to_owned(),
        ),
        rusqlite::Error::SqlInputError { msg, .. } => StorageError::Sql(msg),
        other => StorageError::Sql(other.to_string()),
    }
}

/// Bind `params` to `stmt`. Every parameter the statement has must get a
/// value, and every value a parameter.
fn bind(stmt: &mut Statement<'_>, params: &SqlParams) -> Result<(), StorageError> {
    let count = stmt.parameter_count();
    match params {
        SqlParams::Positional(values) => {
            if values.len() != count {
                return Err(StorageError::Sql(format!(
                    "the statement takes {count} parameter{}, {} given",
                    if count == 1 { "" } else { "s" },
                    values.len()
                )));
            }
            for (i, v) in values.iter().enumerate() {
                stmt.raw_bind_parameter(i + 1, value_ref(v))?;
            }
        }
        SqlParams::Named(pairs) => {
            let mut bound = vec![false; count];
            for (name, v) in pairs {
                let index = ["", ":", "@", "$"]
                    .iter()
                    .filter(|p| !p.is_empty() || name.starts_with([':', '@', '$']))
                    .find_map(|p| stmt.parameter_index(&format!("{p}{name}")).ok().flatten())
                    .ok_or_else(|| {
                        StorageError::Sql(format!("the statement has no parameter named {name}"))
                    })?;
                stmt.raw_bind_parameter(index, value_ref(v))?;
                bound[index - 1] = true;
            }
            if let Some(i) = bound.iter().position(|b| !b) {
                let name = stmt
                    .parameter_name(i + 1)
                    .map_or_else(|| format!("?{}", i + 1), str::to_owned);
                return Err(StorageError::Sql(format!("no value given for {name}")));
            }
        }
    }
    Ok(())
}

fn value_ref(v: &SqlValue) -> ToSqlOutput<'_> {
    ToSqlOutput::Borrowed(match v {
        SqlValue::Null => ValueRef::Null,
        SqlValue::Integer(n) => ValueRef::Integer(*n),
        SqlValue::Real(n) => ValueRef::Real(*n),
        SqlValue::Text(s) => ValueRef::Text(s.as_bytes()),
        SqlValue::Blob(b) => ValueRef::Blob(b),
    })
}

/// Step `stmt` to the end (or its first row), collecting rows into `out` and
/// counting their size against `budget`.
fn collect(
    conn: &Connection,
    mut stmt: Statement<'_>,
    first_row_only: bool,
    budget: &mut usize,
) -> Result<SqlOutcome, StorageError> {
    let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let before = conn.total_changes();
    let mut rows = Vec::new();
    {
        let mut it = stmt.raw_query();
        while let Some(row) = it.next()? {
            let mut values = Vec::with_capacity(columns.len());
            let mut size = 16;
            for i in 0..columns.len() {
                let v = match row.get_ref(i)? {
                    ValueRef::Null => SqlValue::Null,
                    ValueRef::Integer(n) => SqlValue::Integer(n),
                    ValueRef::Real(n) => SqlValue::Real(n),
                    ValueRef::Text(t) => {
                        size += t.len();
                        SqlValue::Text(String::from_utf8_lossy(t).into_owned())
                    }
                    ValueRef::Blob(b) => {
                        size += b.len();
                        SqlValue::Blob(b.to_vec())
                    }
                };
                size += 8;
                values.push(v);
            }
            *budget = budget.checked_sub(size).ok_or_else(|| {
                StorageError::Sql(format!(
                    "the result is larger than {} MiB: select fewer rows or columns (LIMIT)",
                    MAX_RESULT_BYTES / (1024 * 1024)
                ))
            })?;
            rows.push(values);
            if first_row_only {
                break;
            }
        }
    }
    let changes = if conn.total_changes() == before {
        0
    } else {
        conn.changes()
    };
    Ok(SqlOutcome {
        columns,
        rows,
        changes,
        last_insert_rowid: conn.last_insert_rowid(),
    })
}

/// Run every statement of `script` under the authorizer, discarding rows.
/// A statement with parameters is refused with `no_params`.
pub(super) fn run_script(
    conn: &Connection,
    script: &str,
    err: &impl Fn(rusqlite::Error) -> StorageError,
    no_params: &str,
) -> Result<(), StorageError> {
    let mut batch = Batch::new(conn, script);
    while let Some(mut stmt) = batch.next().map_err(err)? {
        if stmt.parameter_count() > 0 {
            return Err(StorageError::Sql(no_params.to_owned()));
        }
        let mut rows = stmt.raw_query();
        while rows.next().map_err(err)?.is_some() {}
    }
    Ok(())
}

impl Storage {
    /// Run `f` on the site's `app.sqlite`, opening it on first use.
    pub(super) fn with_app_db<T>(
        &self,
        site: &str,
        f: impl FnOnce(&mut AppDb) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let dbs = self.dbs(site)?;
        let mut slot = lock(&dbs.app);
        let db = match slot.as_mut() {
            Some(db) => db,
            None => slot.insert(AppDb::open(&self.data_dir(site), self.inner.sql_bytes)?),
        };
        f(db)
    }

    /// True if the site has an `app.sqlite` (open or on disk), without
    /// creating one.
    pub(super) fn app_db_exists(&self, site: &str) -> bool {
        self.data_dir(site).join(SCHEMA.file).is_file()
    }

    /// `ctx.sql`: run `statements`, each exactly one statement, stopping at
    /// `deadline`. Several run in one transaction: all of them or none.
    pub fn sql_run(
        &self,
        site: &str,
        statements: &[SqlStatement],
        deadline: Instant,
    ) -> Result<Vec<SqlOutcome>, StorageError> {
        self.with_app_db(site, |db| {
            let denied = Arc::clone(&db.denied);
            let max = db.max_bytes;
            // SQLite errors from the site's statements, as the site sees them.
            let site_error = move |e| match e {
                StorageError::Db(e) => sql_error(e, &denied, max),
                other => other,
            };
            db.guarded(deadline, statements.len() > 1, |conn| {
                let mut budget = MAX_RESULT_BYTES;
                let mut out = Vec::with_capacity(statements.len());
                for st in statements {
                    let mut stmt = conn.prepare(&st.sql).map_err(|e| site_error(e.into()))?;
                    bind(&mut stmt, &st.params).map_err(&site_error)?;
                    out.push(
                        collect(conn, stmt, st.first_row_only, &mut budget).map_err(&site_error)?,
                    );
                }
                Ok(out)
            })
        })
    }

    /// `ctx.sql.exec`: run every statement in `script` (no parameters, rows
    /// discarded) in one transaction, stopping at `deadline`.
    pub fn sql_exec(
        &self,
        site: &str,
        script: &str,
        deadline: Instant,
    ) -> Result<(), StorageError> {
        self.with_app_db(site, |db| {
            let denied = Arc::clone(&db.denied);
            let max = db.max_bytes;
            let err = move |e| sql_error(e, &denied, max);
            db.guarded(deadline, true, |conn| {
                run_script(
                    conn,
                    script,
                    &err,
                    "ctx.sql.exec takes no parameters: use ctx.sql.run or ctx.sql.batch",
                )
            })
        })
    }

    /// Write a consistent copy of the site's `app.sqlite` to `dest`, which
    /// must not exist yet. `false` (and nothing written) if the site has
    /// never used `ctx.sql`. Seeds a preview from live.
    pub fn copy_app_to(&self, site: &str, dest: &Path) -> Result<bool, StorageError> {
        let src = self.data_dir(site).join(SCHEMA.file);
        if !self.app_db_exists(site) {
            return Ok(false);
        }
        // A connection of its own, outside the site's authorizer; reading in
        // WAL mode never blocks the site's connection. Read-write (but never
        // creating), because a read-only open of a WAL file fails when its
        // `-shm` file is gone (no connection has it open).
        let conn = Connection::open_with_flags(
            &src,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(super::BUSY_TIMEOUT)?;
        conn.execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::KvQuota;
    use crate::events::NoEvents;

    fn storage(sql_bytes: u64) -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("site dir");
        let st = Storage::new(
            dir.path().to_path_buf(),
            KvQuota::UNLIMITED,
            sql_bytes,
            Arc::new(NoEvents),
        );
        (dir, st)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn st(sql: &str, params: Vec<SqlValue>) -> SqlStatement {
        SqlStatement {
            sql: sql.to_owned(),
            params: SqlParams::Positional(params),
            first_row_only: false,
        }
    }

    fn run(s: &Storage, sql: &str, params: Vec<SqlValue>) -> Result<SqlOutcome, String> {
        s.sql_run("s", &[st(sql, params)], soon())
            .map(|mut v| v.remove(0))
            .map_err(|e| e.to_string())
    }

    fn exec(s: &Storage, script: &str) -> Result<(), String> {
        s.sql_exec("s", script, soon()).map_err(|e| e.to_string())
    }

    #[test]
    fn statements_round_trip_values_and_report_changes() {
        let (dir, s) = storage(u64::MAX);
        assert!(!dir.path().join("s/data/app.sqlite").exists());
        exec(
            &s,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, score REAL, pic BLOB, n INTEGER);
             PRAGMA user_version = 3;",
        )
        .expect("schema");
        let ins = run(
            &s,
            "INSERT INTO t (name, score, pic, n) VALUES (?, ?, ?, ?)",
            vec![
                SqlValue::Text("ana".into()),
                SqlValue::Real(1.5),
                SqlValue::Blob(vec![0, 255]),
                SqlValue::Integer(i64::MAX),
            ],
        )
        .expect("insert");
        assert_eq!((ins.changes, ins.last_insert_rowid), (1, 1));
        assert!(ins.columns.is_empty() && ins.rows.is_empty());
        let got = run(&s, "SELECT * FROM t", vec![]).expect("select");
        assert_eq!(got.columns, ["id", "name", "score", "pic", "n"]);
        assert_eq!(
            got.rows,
            [vec![
                SqlValue::Integer(1),
                SqlValue::Text("ana".into()),
                SqlValue::Real(1.5),
                SqlValue::Blob(vec![0, 255]),
                SqlValue::Integer(i64::MAX),
            ]]
        );
        // A read reports no changes even after a write on the connection.
        assert_eq!(got.changes, 0);
        // Named parameters, with or without the prefix, and RETURNING.
        let upd = s
            .sql_run(
                "s",
                &[SqlStatement {
                    sql: "UPDATE t SET name = :name WHERE id = @id RETURNING name".into(),
                    params: SqlParams::Named(vec![
                        ("name".into(), SqlValue::Text("bo".into())),
                        ("@id".into(), SqlValue::Integer(1)),
                    ]),
                    first_row_only: false,
                }],
                soon(),
            )
            .expect("update");
        assert_eq!(upd[0].rows, [vec![SqlValue::Text("bo".into())]]);
        assert_eq!(upd[0].changes, 1);
        let v = run(&s, "PRAGMA user_version", vec![]).expect("version");
        assert_eq!(v.rows, [vec![SqlValue::Integer(3)]]);
        // The file is stamped with its role; the version stays the site's.
        let c = Connection::open(dir.path().join("s/data/app.sqlite")).expect("open");
        let id: i32 = c
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .expect("id");
        assert_eq!(id, SCHEMA.application_id);
    }

    #[test]
    fn parameter_counts_and_names_must_match() {
        let (_dir, s) = storage(u64::MAX);
        let err = |sql: &str, params: SqlParams| {
            s.sql_run(
                "s",
                &[SqlStatement {
                    sql: sql.into(),
                    params,
                    first_row_only: false,
                }],
                soon(),
            )
            .expect_err(sql)
            .to_string()
        };
        assert_eq!(
            err("SELECT ?, ?", SqlParams::Positional(vec![SqlValue::Null])),
            "the statement takes 2 parameters, 1 given"
        );
        assert_eq!(
            err(
                "SELECT :a",
                SqlParams::Named(vec![("b".into(), SqlValue::Null)])
            ),
            "the statement has no parameter named b"
        );
        assert_eq!(
            err(
                "SELECT :a, :b",
                SqlParams::Named(vec![("a".into(), SqlValue::Null)])
            ),
            "no value given for :b"
        );
        assert_eq!(
            err("SELECT 1; SELECT 2", SqlParams::Positional(vec![])),
            "ctx.sql runs one statement at a time: use ctx.sql.exec for a script or \
             ctx.sql.batch for several statements"
        );
        assert_eq!(
            err("SELECT * FROM nope", SqlParams::Positional(vec![])),
            "no such table: nope"
        );
        assert_eq!(
            exec(&s, "SELECT ?").expect_err("param"),
            "ctx.sql.exec takes no parameters: use ctx.sql.run or ctx.sql.batch"
        );
    }

    #[test]
    fn batches_and_scripts_are_all_or_nothing() {
        let (_dir, s) = storage(u64::MAX);
        exec(&s, "CREATE TABLE t (x INTEGER PRIMARY KEY)").expect("schema");
        let e = s
            .sql_run(
                "s",
                &[
                    st("INSERT INTO t VALUES (1)", vec![]),
                    st("INSERT INTO t VALUES (1)", vec![]),
                ],
                soon(),
            )
            .expect_err("duplicate");
        assert_eq!(e.to_string(), "UNIQUE constraint failed: t.x");
        exec(&s, "INSERT INTO t VALUES (2); INSERT INTO nope VALUES (1);").expect_err("script");
        let n = run(&s, "SELECT count(*) FROM t", vec![]).expect("count");
        assert_eq!(n.rows, [vec![SqlValue::Integer(0)]]);
        // The connection is usable (and outside a transaction) afterwards.
        let ok = s
            .sql_run(
                "s",
                &[
                    st("INSERT INTO t VALUES (?)", vec![SqlValue::Integer(5)]),
                    st("SELECT x FROM t", vec![]),
                ],
                soon(),
            )
            .expect("batch");
        assert_eq!(ok[1].rows, [vec![SqlValue::Integer(5)]]);
        // Foreign keys are enforced.
        exec(
            &s,
            "CREATE TABLE c (t INTEGER REFERENCES t(x)); INSERT INTO c VALUES (5);",
        )
        .expect("fk ok");
        assert_eq!(
            exec(&s, "INSERT INTO c VALUES (6)").expect_err("fk"),
            "FOREIGN KEY constraint failed"
        );
    }

    #[test]
    fn site_sql_cannot_reach_other_files_or_the_connection() {
        let (dir, s) = storage(u64::MAX);
        let outside = dir.path().join("s/data/kv.sqlite");
        let elsewhere = dir.path().join("copy.sqlite");
        let cases = [
            (
                format!("ATTACH '{}' AS kv", outside.display()),
                "ATTACH, DETACH and VACUUM are not allowed",
            ),
            (
                "VACUUM".to_owned(),
                "ATTACH, DETACH and VACUUM are not allowed",
            ),
            (
                "BEGIN".to_owned(),
                "transaction statements are not allowed: use ctx.sql.batch or ctx.sql.exec, \
                 which run in one transaction",
            ),
            ("COMMIT".to_owned(), "transaction statements"),
            ("SAVEPOINT a".to_owned(), "transaction statements"),
            (
                "PRAGMA application_id = 1".to_owned(),
                "PRAGMA application_id = ... is not allowed",
            ),
            (
                "PRAGMA foreign_keys = OFF".to_owned(),
                "PRAGMA foreign_keys = ... is not allowed",
            ),
            (
                "PRAGMA max_page_count = 999999999".to_owned(),
                "is not allowed",
            ),
            ("PRAGMA writable_schema = ON".to_owned(), "is not allowed"),
            ("PRAGMA journal_mode = DELETE".to_owned(), "is not allowed"),
            (
                "PRAGMA journal_mode".to_owned(),
                "PRAGMA journal_mode is not allowed",
            ),
            (
                "SELECT * FROM pragma_journal_mode".to_owned(),
                "is not allowed",
            ),
            (
                "CREATE TEMP TABLE x (a)".to_owned(),
                "temporary objects are not allowed",
            ),
            ("SELECT load_extension('x')".to_owned(), "load_extension"),
            (
                format!("VACUUM INTO '{}'", elsewhere.display()),
                "VACUUM are not allowed",
            ),
        ];
        for (sql, want) in cases {
            let e = run(&s, &sql, vec![]).expect_err(&sql);
            assert!(e.contains(want), "{sql}: {e}");
        }
        assert!(!elsewhere.exists(), "VACUUM INTO wrote a file");
        // Reads the docs list are fine, including through pragma functions.
        for sql in [
            "PRAGMA table_info(sqlite_schema)",
            "SELECT * FROM pragma_table_info('sqlite_schema')",
            "PRAGMA page_count",
            "PRAGMA integrity_check",
        ] {
            run(&s, sql, vec![]).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        exec(&s, "CREATE VIRTUAL TABLE f USING fts5(body)").expect("fts5");
        assert!(
            exec(&s, "CREATE VIRTUAL TABLE d USING dbstat")
                .expect_err("dbstat")
                .contains("not allowed")
        );
    }

    #[test]
    fn a_platform_file_in_its_place_is_refused() {
        let (dir, s) = storage(u64::MAX);
        s.open_site("s").expect("open");
        // Closing checkpoints the WAL, so the copy has the stamped header.
        s.close_site("s");
        std::fs::copy(
            dir.path().join("s/data/kv.sqlite"),
            dir.path().join("s/data/app.sqlite"),
        )
        .expect("copy");
        let e = run(&s, "SELECT 1", vec![]).expect_err("refused");
        assert!(e.contains("not a singlepage app.sqlite file"), "{e}");
    }

    #[test]
    fn the_size_cap_is_a_quota_error() {
        let (_dir, s) = storage(64 * 1024);
        exec(&s, "CREATE TABLE t (x BLOB)").expect("schema");
        let e = s
            .sql_run(
                "s",
                &[st(
                    "INSERT INTO t VALUES (?)",
                    vec![SqlValue::Blob(vec![7; 128 * 1024])],
                )],
                soon(),
            )
            .expect_err("too big");
        assert!(matches!(e, StorageError::Quota(_)), "{e}");
        assert_eq!(
            e.to_string(),
            "site sql storage limit exceeded (65536 bytes)"
        );
        run(&s, "INSERT INTO t VALUES (x'00')", vec![]).expect("small rows still fit");
    }

    #[test]
    fn a_statement_stops_at_the_deadline_and_results_are_capped() {
        let (_dir, s) = storage(u64::MAX);
        let started = Instant::now();
        let e = s
            .sql_run(
                "s",
                &[st(
                    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) \
                     SELECT count(*) FROM c",
                    vec![],
                )],
                Instant::now() + Duration::from_millis(100),
            )
            .expect_err("stopped");
        assert_eq!(
            e.to_string(),
            "sql statement stopped at the call's deadline"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        // The next call gets a fresh deadline.
        run(&s, "SELECT 1", vec![]).expect("after");

        let e = run(
            &s,
            "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c LIMIT 100) \
             SELECT n, zeroblob(100000) FROM c",
            vec![],
        )
        .expect_err("too large");
        assert!(e.starts_with("the result is larger than 8 MiB"), "{e}");
        // `get` stops at the first row, so the same query fits.
        let first = s
            .sql_run(
                "s",
                &[SqlStatement {
                    first_row_only: true,
                    ..st(
                        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) \
                         SELECT n FROM c",
                        vec![],
                    )
                }],
                soon(),
            )
            .expect("first");
        assert_eq!(first[0].rows, [vec![SqlValue::Integer(1)]]);
    }

    #[test]
    fn copies_and_deletion() {
        let (dir, s) = storage(u64::MAX);
        let dest = dir.path().join("copy.sqlite");
        assert!(!s.copy_app_to("s", &dest).expect("nothing to copy"));
        exec(
            &s,
            "CREATE TABLE t (x); INSERT INTO t VALUES (1); PRAGMA user_version = 9;",
        )
        .expect("seed");
        // With the site's connection closed too (no -shm file).
        s.close_site("s");
        assert!(s.copy_app_to("s", &dest).expect("copy"));
        let c = Connection::open(&dest).expect("open copy");
        let (id, version): (i32, i32) = (
            c.pragma_query_value(None, "application_id", |r| r.get(0))
                .expect("id"),
            c.pragma_query_value(None, "user_version", |r| r.get(0))
                .expect("version"),
        );
        assert_eq!((id, version), (SCHEMA.application_id, 9));
        // A deleted site's database is never recreated.
        s.close_site("s");
        std::fs::remove_dir_all(dir.path().join("s")).expect("rm");
        assert!(matches!(
            s.sql_run("s", &[st("SELECT 1", vec![])], soon()),
            Err(StorageError::NoSite)
        ));
        assert!(!dir.path().join("s").exists());
    }
}
