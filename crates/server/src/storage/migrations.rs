//! Migrations: the site's schema changes, as SQL files in its code
//! (`migrations/<number>_<name>.sql`), applied to its `app.sqlite` by the
//! platform. `docs/sql.md` ("Migrations") describes the rules.
//!
//! What has run is recorded in `app.sqlite` itself, in [`TABLE`], in the same
//! transaction as each migration. So the record always matches the schema,
//! and a copy of the file (`preview reset --from-live`) carries its record.
//! Site SQL can read the table but not change it (the authorizer).
//!
//! - A file is applied once. Its SHA-256 is recorded, and a file that no
//!   longer matches what was applied is refused.
//! - Files run in the order of their number. A new file must come after
//!   every applied one, so two slots that applied the same files have the
//!   same schema.
//! - Each file runs in its own transaction: all of it or none. A failure
//!   stops the run; the files after it stay pending.
//! - A file deleted after it ran stays in the record (`missing`).

use std::cmp::Ordering;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::Instant;

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::app_db::{AppDb, run_script, sql_error};
use super::{Storage, StorageError, now_ms};

/// The directory of a slot holding its migrations.
pub const MIGRATIONS_DIR: &str = "migrations";
/// The table in `app.sqlite` recording what has run.
pub const TABLE: &str = "_singlepage_migrations";

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS _singlepage_migrations (
    name TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    applied_at INTEGER NOT NULL
) STRICT";

/// A migration file of a slot.
#[derive(Debug, Clone)]
pub struct Migration {
    /// The file name inside `migrations/`, e.g. `0002_add_tags.sql`.
    pub name: String,
    pub sql: String,
    pub sha256: String,
}

impl Migration {
    pub fn new(name: &str, sql: &str) -> Migration {
        Migration {
            name: name.to_owned(),
            sql: sql.to_owned(),
            sha256: sha256_hex(sql.as_bytes()),
        }
    }
}

/// The hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The digits a migration's name starts with, without leading zeros, if the
/// name is `<digits>.sql` or `<digits>_<name>.sql` / `<digits>-<name>.sql`
/// with ASCII letters, digits, `_`, `-` and `.` in the name.
fn number(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".sql")?;
    let digits_end = stem
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(stem.len());
    let (digits, rest) = stem.split_at(digits_end);
    let rest_ok = rest.is_empty()
        || (rest.starts_with(['_', '-'])
            && rest.len() > 1
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
    if digits.is_empty() || !rest_ok {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    Some(if trimmed.is_empty() { "0" } else { trimmed })
}

/// True if `name` is a valid migration file name.
pub fn valid_name(name: &str) -> bool {
    number(name).is_some()
}

/// What a valid migration name says about where it runs.
pub const NAME_RULE: &str = "migration files are migrations/<number>_<name>.sql, e.g. \
     migrations/0001_create_notes.sql (letters, digits, _ - and . in the name)";

/// Order by number (as a number), then by name.
fn order(a: &str, b: &str) -> Ordering {
    let key = |n: &str| {
        let digits = number(n).unwrap_or("");
        (digits.len(), digits.to_owned())
    };
    key(a).cmp(&key(b)).then_with(|| a.cmp(b))
}

/// The migration files of the slot at `slot_dir`, in order. Files with
/// other names are ignored (uploads refuse them).
pub fn read_slot(slot_dir: &Path) -> std::io::Result<Vec<Migration>> {
    let dir = slot_dir.join(MIGRATIONS_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !valid_name(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path())?;
        out.push(Migration::new(&name, &String::from_utf8_lossy(&bytes)));
    }
    out.sort_by(|a, b| order(&a.name, &b.name));
    Ok(out)
}

/// A recorded migration.
#[derive(Debug, Clone)]
struct Applied {
    name: String,
    sha256: String,
    applied_at: i64,
}

/// Where a migration stands in a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Ran, and the file still matches.
    Applied,
    /// Not run yet.
    Pending,
    /// Ran, but the file has changed since.
    Changed,
    /// Ran, and the file is gone.
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub name: String,
    pub state: State,
    #[serde(rename = "appliedAt", skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<i64>,
}

/// Why migrations can't run.
#[derive(Debug)]
pub enum MigrateError {
    /// Two files share a number.
    SameNumber(String, String),
    /// A file that ran has changed.
    Changed(String),
    /// A new file comes before one that already ran.
    OutOfOrder {
        name: String,
        after: String,
    },
    /// A file failed; `applied` ran before it in this run.
    Failed {
        name: String,
        message: String,
        applied: Vec<String>,
    },
    Storage(StorageError),
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrateError::SameNumber(a, b) => write!(
                f,
                "migrations/{a} and migrations/{b} have the same number: renumber one"
            ),
            MigrateError::Changed(name) => write!(
                f,
                "migrations/{name} has already run and can't change: add a new migration \
                 instead (in the preview, `singlepage preview reset --from-live` starts its \
                 database again from live's)"
            ),
            MigrateError::OutOfOrder { name, after } => write!(
                f,
                "migrations/{name} comes before migrations/{after}, which has already run: \
                 give it a number after {after}"
            ),
            MigrateError::Failed { name, message, .. } => {
                write!(f, "migrations/{name} failed: {message}")
            }
            MigrateError::Storage(e) => write!(f, "{e}"),
        }
    }
}

impl From<StorageError> for MigrateError {
    fn from(e: StorageError) -> Self {
        MigrateError::Storage(e)
    }
}

/// The files of `files` that haven't run, in order, after checking the rest
/// against the record.
fn plan<'a>(
    files: &'a [Migration],
    applied: &[Applied],
) -> Result<Vec<&'a Migration>, MigrateError> {
    let mut sorted: Vec<&Migration> = files.iter().collect();
    sorted.sort_by(|a, b| order(&a.name, &b.name));
    for pair in sorted.windows(2) {
        if number(&pair[0].name) == number(&pair[1].name) {
            return Err(MigrateError::SameNumber(
                pair[0].name.clone(),
                pair[1].name.clone(),
            ));
        }
    }
    let last = applied
        .iter()
        .map(|a| a.name.as_str())
        .max_by(|a, b| order(a, b));
    let mut pending = Vec::new();
    for m in sorted {
        match applied.iter().find(|a| a.name == m.name) {
            Some(a) if a.sha256 != m.sha256 => return Err(MigrateError::Changed(m.name.clone())),
            Some(_) => {}
            None => {
                if let Some(last) = last
                    && order(&m.name, last) == Ordering::Less
                {
                    return Err(MigrateError::OutOfOrder {
                        name: m.name.clone(),
                        after: last.to_owned(),
                    });
                }
                pending.push(m);
            }
        }
    }
    Ok(pending)
}

/// The record, in order.
fn read_record(conn: &rusqlite::Connection) -> Result<Vec<Applied>, StorageError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            [TABLE],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!("SELECT name, sha256, applied_at FROM {TABLE}"))?;
    let mut out: Vec<Applied> = stmt
        .query_map([], |r| {
            Ok(Applied {
                name: r.get(0)?,
                sha256: r.get(1)?,
                applied_at: r.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    out.sort_by(|a, b| order(&a.name, &b.name));
    Ok(out)
}

impl Storage {
    /// The site's record, without creating `app.sqlite` if it has none.
    fn migration_record(&self, site: &str) -> Result<Vec<Applied>, StorageError> {
        if !self.app_db_exists(site) {
            return Ok(Vec::new());
        }
        self.with_app_db(site, |db| read_record(db.conn()))
    }

    /// Where each of `files`, and each recorded migration without a file,
    /// stands in the site's database, in order.
    pub fn migration_status(
        &self,
        site: &str,
        files: &[Migration],
    ) -> Result<Vec<Status>, StorageError> {
        let applied = self.migration_record(site)?;
        let mut out: Vec<Status> = files
            .iter()
            .map(|m| match applied.iter().find(|a| a.name == m.name) {
                Some(a) => Status {
                    name: m.name.clone(),
                    state: if a.sha256 == m.sha256 {
                        State::Applied
                    } else {
                        State::Changed
                    },
                    applied_at: Some(a.applied_at),
                },
                None => Status {
                    name: m.name.clone(),
                    state: State::Pending,
                    applied_at: None,
                },
            })
            .collect();
        out.extend(
            applied
                .iter()
                .filter(|a| !files.iter().any(|m| m.name == a.name))
                .map(|a| Status {
                    name: a.name.clone(),
                    state: State::Missing,
                    applied_at: Some(a.applied_at),
                }),
        );
        out.sort_by(|a, b| order(&a.name, &b.name));
        Ok(out)
    }

    /// The names of `files` that [`Storage::migrate`] would run, in order.
    pub fn pending_migrations(
        &self,
        site: &str,
        files: &[Migration],
    ) -> Result<Vec<String>, MigrateError> {
        let applied = self.migration_record(site)?;
        Ok(plan(files, &applied)?
            .into_iter()
            .map(|m| m.name.clone())
            .collect())
    }

    /// Refuse an upload that would change a migration that has run.
    pub fn check_migration_upload(&self, site: &str, m: &Migration) -> Result<(), MigrateError> {
        let applied = self.migration_record(site)?;
        match applied.iter().find(|a| a.name == m.name) {
            Some(a) if a.sha256 != m.sha256 => Err(MigrateError::Changed(m.name.clone())),
            _ => Ok(()),
        }
    }

    /// Run the files of `files` that haven't run, in order, each in its own
    /// transaction with its record, stopping at `deadline`. Returns the
    /// names that ran.
    pub fn migrate(
        &self,
        site: &str,
        files: &[Migration],
        deadline: Instant,
    ) -> Result<Vec<String>, MigrateError> {
        // Nothing to do (and no file to create) for a site without
        // migrations.
        if files.is_empty() {
            return Ok(Vec::new());
        }
        self.with_app_db(site, |db| Ok(run_pending(db, files, deadline)))?
    }
}

/// [`Storage::migrate`] on the open database.
fn run_pending(
    db: &mut AppDb,
    files: &[Migration],
    deadline: Instant,
) -> Result<Vec<String>, MigrateError> {
    let applied = read_record(db.conn()).map_err(MigrateError::Storage)?;
    let pending = plan(files, &applied)?;
    let mut ran = Vec::new();
    for m in pending {
        let denied = Arc::clone(&db.denied);
        let internal = Arc::clone(&db.internal);
        let max = db.max_bytes;
        let err = move |e| sql_error(e, &denied, max);
        let platform = |conn: &rusqlite::Connection, sql: &str, p: &[&dyn rusqlite::ToSql]| {
            internal.store(true, AtomicOrdering::Relaxed);
            let r = conn.execute(sql, p);
            internal.store(false, AtomicOrdering::Relaxed);
            r.map(|_| ()).map_err(StorageError::from)
        };
        let done = db.guarded(deadline, true, |conn| {
            platform(conn, CREATE_TABLE, &[])?;
            run_script(
                conn,
                &m.sql,
                &err,
                "a migration takes no parameters (?, :name)",
            )?;
            platform(
                conn,
                &format!("INSERT INTO {TABLE} (name, sha256, applied_at) VALUES (?1, ?2, ?3)"),
                params![m.name, m.sha256, now_ms()],
            )
        });
        if let Err(e) = done {
            return Err(MigrateError::Failed {
                name: m.name.clone(),
                message: e.to_string(),
                applied: ran,
            });
        }
        ran.push(m.name.clone());
    }
    Ok(ran)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::KvQuota;
    use crate::events::NoEvents;
    use singlepage_sandbox::{SqlParams, SqlStatement, SqlValue};

    fn storage() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("site dir");
        let st = Storage::new(
            dir.path().to_path_buf(),
            KvQuota::UNLIMITED,
            u64::MAX,
            Arc::new(NoEvents),
        );
        (dir, st)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn query(s: &Storage, sql: &str) -> Result<Vec<Vec<SqlValue>>, String> {
        s.sql_run(
            "s",
            &[SqlStatement {
                sql: sql.into(),
                params: SqlParams::Positional(vec![]),
                first_row_only: false,
            }],
            soon(),
        )
        .map(|mut v| v.remove(0).rows)
        .map_err(|e| e.to_string())
    }

    #[test]
    fn names_and_order() {
        for ok in ["1.sql", "0001_init.sql", "2-add.tags.sql", "10_x-y_z.sql"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "init.sql",
            "0001_.sql",
            "0001.txt",
            "0001 x.sql",
            "01_é.sql",
            "_1.sql",
            "1x.sql",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        let mut names = vec!["10_c.sql", "9_b.sql", "0002_a.sql", "1.sql"];
        names.sort_by(|a, b| order(a, b));
        assert_eq!(names, ["1.sql", "0002_a.sql", "9_b.sql", "10_c.sql"]);
    }

    #[test]
    fn migrations_run_once_in_order_with_their_record() {
        let (dir, s) = storage();
        assert!(s.migrate("s", &[], soon()).expect("none").is_empty());
        assert!(!dir.path().join("s/data/app.sqlite").exists());
        let files = vec![
            Migration::new("0002_seed.sql", "INSERT INTO notes (body) VALUES ('hi');"),
            Migration::new(
                "0001_create.sql",
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);",
            ),
        ];
        assert_eq!(
            s.pending_migrations("s", &files).expect("plan"),
            ["0001_create.sql", "0002_seed.sql"]
        );
        assert_eq!(
            s.migrate("s", &files, soon()).expect("migrate"),
            ["0001_create.sql", "0002_seed.sql"]
        );
        assert!(s.migrate("s", &files, soon()).expect("again").is_empty());
        assert_eq!(
            query(&s, "SELECT body FROM notes").expect("rows"),
            [vec![SqlValue::Text("hi".into())]]
        );
        let status = s.migration_status("s", &files[1..]).expect("status");
        assert_eq!(
            status
                .iter()
                .map(|st| (st.name.as_str(), st.state))
                .collect::<Vec<_>>(),
            [
                ("0001_create.sql", State::Applied),
                ("0002_seed.sql", State::Missing)
            ]
        );
        // The record is readable but not writable from site SQL.
        assert_eq!(
            query(&s, "SELECT name FROM _singlepage_migrations ORDER BY name")
                .expect("read")
                .len(),
            2
        );
        for sql in [
            "DELETE FROM _singlepage_migrations",
            "UPDATE _singlepage_migrations SET sha256 = 'x'",
            "DROP TABLE _singlepage_migrations",
            "ALTER TABLE _singlepage_migrations ADD COLUMN x",
            "CREATE TRIGGER t AFTER INSERT ON _singlepage_migrations BEGIN SELECT 1; END",
        ] {
            let e = query(&s, sql).expect_err(sql);
            assert!(e.contains("is kept by the platform"), "{sql}: {e}");
        }
    }

    #[test]
    fn changed_out_of_order_and_duplicate_files_are_refused() {
        let (_dir, s) = storage();
        let one = Migration::new("0001_a.sql", "CREATE TABLE a (x);");
        let three = Migration::new("0003_c.sql", "CREATE TABLE c (x);");
        s.migrate("s", &[one.clone(), three.clone()], soon())
            .expect("migrate");
        let edited = Migration::new("0001_a.sql", "CREATE TABLE a (x, y);");
        let e = s
            .migrate("s", std::slice::from_ref(&edited), soon())
            .expect_err("changed");
        assert!(
            matches!(e, MigrateError::Changed(ref n) if n == "0001_a.sql"),
            "{e}"
        );
        assert!(matches!(
            s.check_migration_upload("s", &edited),
            Err(MigrateError::Changed(_))
        ));
        s.check_migration_upload("s", &one)
            .expect("same bytes are fine");
        let two = Migration::new("0002_b.sql", "CREATE TABLE b (x);");
        assert_eq!(
            s.migrate("s", &[one.clone(), two, three.clone()], soon())
                .expect_err("order")
                .to_string(),
            "migrations/0002_b.sql comes before migrations/0003_c.sql, which has already run: \
             give it a number after 0003_c.sql"
        );
        let twin = Migration::new("0003_d.sql", "SELECT 1;");
        assert!(matches!(
            s.migrate("s", &[one, three, twin], soon()),
            Err(MigrateError::SameNumber(..))
        ));
    }

    #[test]
    fn a_failing_migration_rolls_back_and_stops_the_run() {
        let (_dir, s) = storage();
        let files = vec![
            Migration::new("1_ok.sql", "CREATE TABLE ok (x);"),
            Migration::new(
                "2_bad.sql",
                "CREATE TABLE half (x); INSERT INTO nope VALUES (1);",
            ),
            Migration::new("3_later.sql", "CREATE TABLE later (x);"),
        ];
        match s.migrate("s", &files, soon()) {
            Err(MigrateError::Failed {
                name,
                message,
                applied,
            }) => {
                assert_eq!(
                    (name.as_str(), message.as_str()),
                    ("2_bad.sql", "no such table: nope")
                );
                assert_eq!(applied, ["1_ok.sql"]);
            }
            other => panic!("{other:?}"),
        }
        let tables = query(
            &s,
            "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name",
        )
        .expect("tables");
        assert_eq!(
            tables,
            [
                vec![SqlValue::Text("_singlepage_migrations".into())],
                vec![SqlValue::Text("ok".into())]
            ]
        );
        // Fixed, the rest runs.
        let mut fixed = files.clone();
        fixed[1] = Migration::new("2_bad.sql", "CREATE TABLE half (x);");
        assert_eq!(
            s.migrate("s", &fixed, soon()).expect("fixed"),
            ["2_bad.sql", "3_later.sql"]
        );
        // The same guards as ctx.sql apply.
        let e = s
            .migrate(
                "s",
                &[Migration::new(
                    "4_tx.sql",
                    "BEGIN; CREATE TABLE t (x); COMMIT;",
                )],
                soon(),
            )
            .expect_err("tx");
        assert!(
            e.to_string()
                .contains("transaction statements are not allowed"),
            "{e}"
        );
    }

    #[test]
    fn slot_files_are_read_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(read_slot(dir.path()).expect("none").is_empty());
        let m = dir.path().join(MIGRATIONS_DIR);
        std::fs::create_dir(&m).expect("mkdir");
        std::fs::write(m.join("10_b.sql"), "B").expect("write");
        std::fs::write(m.join("2_a.sql"), "A").expect("write");
        std::fs::write(m.join("notes.txt"), "ignored").expect("write");
        let files = read_slot(dir.path()).expect("read");
        assert_eq!(
            files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["2_a.sql", "10_b.sql"]
        );
        assert_eq!(files[0].sha256, sha256_hex(b"A"));
    }
}
