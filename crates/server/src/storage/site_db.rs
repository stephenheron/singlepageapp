//! `site.sqlite`: platform-owned state. `meta` holds backend-only settings
//! (deploy-key hash, custom domains, `deployed_at`); `logs` holds the last
//! [`LOG_RETENTION`] lines from server and cron code; `stats` holds hourly
//! page-load and function-call counters ([`crate::stats`]). Site code never
//! reaches this file.

use rusqlite::{Connection, OptionalExtension, params};

use super::{Schema, Storage, StorageError, Upgrade, now_ms};
use crate::events::LogEntry;
use crate::stats::{self, By, StatsRow, Tally};

/// Meta key holding the last file-write time (epoch ms as a decimal string).
pub const DEPLOYED_AT_META: &str = "deployed_at";
/// Meta key holding the preview's last file-write time (epoch ms).
pub const PREVIEW_DEPLOYED_AT_META: &str = "preview_deployed_at";
/// Meta key holding the hex SHA-256 of the site's deploy key.
pub const DEPLOY_KEY_META: &str = "deploy_key_hash";

/// Keep the most recent N log rows per site.
const LOG_RETENTION: i64 = 1000;
/// Longest stored log message, in bytes. Longer messages are cut (at a char
/// boundary) and marked, so the log window is bounded in bytes as well as
/// rows: at most [`LOG_RETENTION`] x this per site.
pub const MAX_LOG_MESSAGE_BYTES: usize = 8 * 1024;

/// Log appends are frequent and expendable, so the connection runs at
/// `NORMAL` (a power loss can drop the last few lines, never corrupt the
/// file); meta writes switch to `FULL` for their own commit
/// ([`durable_meta_set`]).
pub(super) const SCHEMA: Schema = Schema {
    file: "site.sqlite",
    // "SPst"
    application_id: 0x5350_7374,
    version: 2,
    upgrades: &[Upgrade {
        from: 1,
        ddl: STATS_DDL,
    }],
    also_reads: &[],
    synchronous: "NORMAL",
    site_owned: false,
    ddl: "CREATE TABLE meta (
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
          CREATE TABLE stats (
              hour INTEGER NOT NULL,
              kind TEXT NOT NULL CHECK (kind IN ('page', 'fn', 'cron')),
              name TEXT NOT NULL,
              calls INTEGER NOT NULL,
              errors INTEGER NOT NULL,
              total_ms INTEGER NOT NULL,
              PRIMARY KEY (hour, kind, name)
          ) STRICT, WITHOUT ROWID;",
};

/// Version 2 added `stats` (the same table as in [`SCHEMA`]'s `ddl`; the
/// storage tests check that an upgraded file matches a new one).
///
/// `hour` counts hours since the Unix epoch, so the server needs no calendar
/// arithmetic and a reader can group hours into days in any whole-hour time
/// zone. `'cron'` is allowed but not written yet, so counting cron runs needs
/// no table rebuild.
const STATS_DDL: &str = "CREATE TABLE stats (
              hour INTEGER NOT NULL,
              kind TEXT NOT NULL CHECK (kind IN ('page', 'fn', 'cron')),
              name TEXT NOT NULL,
              calls INTEGER NOT NULL,
              errors INTEGER NOT NULL,
              total_ms INTEGER NOT NULL,
              PRIMARY KEY (hour, kind, name)
          ) STRICT, WITHOUT ROWID;";

/// At most this many names per kind per hour; counts for further names go to
/// [`OTHER_NAME`]. Names are only ever resolved files and existing modules, so
/// this bounds sites with many pages, not scanners.
pub const MAX_STATS_NAMES_PER_HOUR: i64 = 500;
/// The row that collects counts past [`MAX_STATS_NAMES_PER_HOUR`].
pub const OTHER_NAME: &str = "(other)";
/// Hourly rows are kept this long, then deleted by the next flush.
pub const STATS_RETENTION_HOURS: i64 = 90 * 24;

impl Storage {
    /// Backend-only value for `key`.
    pub fn meta_get(&self, site: &str, key: &str) -> Result<Option<String>, StorageError> {
        self.with_site_db(site, |conn| meta_get(conn, key))
    }

    /// [`Storage::meta_get`], but without creating databases for a site that
    /// has none: `None` when `data/site.sqlite` doesn't exist. Used by
    /// read-only views (the apex page, the domain index at startup), so
    /// listing sites never creates files.
    pub fn meta_get_if_exists(
        &self,
        site: &str,
        key: &str,
    ) -> Result<Option<String>, StorageError> {
        if !self.site_db_exists(site) {
            return Ok(None);
        }
        self.meta_get(site, key)
    }

    /// Store a backend-only value (never broadcast), synced to disk before
    /// returning.
    pub fn meta_set(&self, site: &str, key: &str, value: &str) -> Result<(), StorageError> {
        self.with_site_db(site, |conn| durable_meta_set(conn, key, value))
    }

    /// Persist a line from server/cron code, trim the table to the
    /// retention window, and notify subscribers.
    pub fn append_log(
        &self,
        site: &str,
        source: &str,
        level: &str,
        message: &str,
    ) -> Result<(), StorageError> {
        let message = truncate_log_message(message);
        let message = message.as_ref();
        self.with_site_db(site, |conn| {
            let ts = now_ms();
            let tx = conn.transaction()?;
            tx.prepare_cached("INSERT INTO logs (ts, source, level, message) VALUES (?, ?, ?, ?)")?
                .execute(params![ts, source, level, message])?;
            // Ids only grow (rows are only ever deleted below the newest), so
            // the window is the last LOG_RETENTION ids.
            let newest = tx.last_insert_rowid();
            tx.prepare_cached("DELETE FROM logs WHERE id <= ?")?
                .execute([newest - LOG_RETENTION])?;
            tx.commit()?;
            self.inner.events.log_appended(
                site,
                &LogEntry {
                    ts,
                    source: source.to_owned(),
                    level: level.to_owned(),
                    message: message.to_owned(),
                },
            );
            Ok(())
        })
    }

    /// Add flushed counters to the site's `stats` rows and delete rows past
    /// [`STATS_RETENTION_HOURS`], in one transaction. A name with no row yet
    /// in its hour goes to [`OTHER_NAME`] once that hour already has
    /// [`MAX_STATS_NAMES_PER_HOUR`] rows of its kind.
    pub fn add_stats(&self, site: &str, tallies: &[Tally]) -> Result<(), StorageError> {
        let now_hour = now_ms() / stats::HOUR_MS;
        self.with_site_db(site, |conn| {
            let tx = conn.transaction()?;
            {
                let mut add = tx.prepare_cached(
                    "UPDATE stats SET calls = calls + ?4, errors = errors + ?5, total_ms = total_ms + ?6 \
                     WHERE hour = ?1 AND kind = ?2 AND name = ?3",
                )?;
                let mut names =
                    tx.prepare_cached("SELECT COUNT(*) FROM stats WHERE hour = ? AND kind = ?")?;
                // An upsert: OTHER_NAME may already have its row.
                let mut insert = tx.prepare_cached(
                    "INSERT INTO stats (hour, kind, name, calls, errors, total_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                     ON CONFLICT DO UPDATE SET calls = calls + excluded.calls, \
                     errors = errors + excluded.errors, total_ms = total_ms + excluded.total_ms",
                )?;
                for t in tallies {
                    let (kind, c) = (t.kind.as_str(), &t.counts);
                    let values = |name: &str| {
                        (t.hour, kind, name.to_owned(), c.calls, c.errors, c.total_ms)
                    };
                    if add.execute(values(&t.name))? > 0 {
                        continue;
                    }
                    let taken: i64 = names.query_row(params![t.hour, kind], |r| r.get(0))?;
                    let name = if taken >= MAX_STATS_NAMES_PER_HOUR {
                        OTHER_NAME
                    } else {
                        &t.name
                    };
                    insert.execute(values(name))?;
                }
                tx.prepare_cached("DELETE FROM stats WHERE hour < ?")?
                    .execute([now_hour - STATS_RETENTION_HOURS])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// The site's `stats` rows from `from_hour` on, oldest first: as stored
    /// (`period` is `YYYY-MM-DDTHH:00Z`) or summed per UTC day (`YYYY-MM-DD`).
    pub fn stats(&self, site: &str, from_hour: i64, by: By) -> Result<Vec<StatsRow>, StorageError> {
        let sql = match by {
            By::Hour => {
                "SELECT strftime('%Y-%m-%dT%H:00Z', hour * 3600, 'unixepoch'), \
                        kind, name, calls, errors, total_ms \
                 FROM stats WHERE hour >= ? ORDER BY hour, kind, name"
            }
            By::Day => {
                "SELECT strftime('%Y-%m-%d', hour / 24 * 86400, 'unixepoch'), \
                        kind, name, SUM(calls), SUM(errors), SUM(total_ms) \
                 FROM stats WHERE hour >= ? GROUP BY hour / 24, kind, name \
                 ORDER BY hour / 24, kind, name"
            }
        };
        self.with_site_db(site, |conn| {
            let mut stmt = conn.prepare_cached(sql)?;
            let rows = stmt.query_map([from_hour], |r| {
                Ok(StatsRow {
                    period: r.get(0)?,
                    kind: r.get(1)?,
                    name: r.get(2)?,
                    calls: r.get(3)?,
                    errors: r.get(4)?,
                    total_ms: r.get(5)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }
}

/// `message`, or its first [`MAX_LOG_MESSAGE_BYTES`] (rounded down to a char
/// boundary) followed by a note of how much was cut.
fn truncate_log_message(message: &str) -> std::borrow::Cow<'_, str> {
    if message.len() <= MAX_LOG_MESSAGE_BYTES {
        return message.into();
    }
    // (`str::floor_char_boundary` is newer than the crate's MSRV.)
    let cut = (0..=MAX_LOG_MESSAGE_BYTES)
        .rev()
        .find(|&i| message.is_char_boundary(i))
        .unwrap_or(0);
    format!(
        "{}… [truncated {} bytes]",
        &message[..cut],
        message.len() - cut
    )
    .into()
}

fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>, StorageError> {
    Ok(conn
        .prepare_cached("SELECT value FROM meta WHERE key = ?")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

/// Upsert a meta row with `synchronous = FULL` for this commit: a rotated
/// key or a removed domain must not come back after a power loss. The
/// connection returns to `NORMAL` whether or not the write succeeded.
fn durable_meta_set(conn: &Connection, key: &str, value: &str) -> Result<(), StorageError> {
    conn.pragma_update(None, "synchronous", "FULL")?;
    let written = conn
        .prepare_cached(
            "INSERT INTO meta (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .and_then(|mut stmt| stmt.execute([key, value]));
    conn.pragma_update(None, "synchronous", SCHEMA.synchronous)?;
    written?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_log_messages_are_cut_at_a_char_boundary() {
        assert_eq!(truncate_log_message("short"), "short");
        let exact = "x".repeat(MAX_LOG_MESSAGE_BYTES);
        assert_eq!(truncate_log_message(&exact), exact);

        // A 3-byte char straddling the limit is dropped whole.
        let long = format!("{}€tail", "x".repeat(MAX_LOG_MESSAGE_BYTES - 1));
        let cut = truncate_log_message(&long);
        assert_eq!(
            cut,
            format!(
                "{}… [truncated 7 bytes]",
                "x".repeat(MAX_LOG_MESSAGE_BYTES - 1)
            )
        );
    }
}
