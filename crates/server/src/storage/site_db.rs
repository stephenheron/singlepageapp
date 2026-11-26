//! `site.sqlite`: platform-owned state. `meta` holds backend-only settings
//! (deploy-key hash, custom domains, `deployed_at`); `logs` holds the last
//! [`LOG_RETENTION`] lines from server and cron code. Site code never
//! reaches this file.

use rusqlite::{Connection, OptionalExtension, params};

use super::{Schema, Storage, StorageError, now_ms};
use crate::events::LogEntry;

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
    version: 1,
    upgrades: &[],
    // Version 2 only adds `stats`, which this server never touches: using
    // such a file as it is keeps a rollback from the server that upgrades
    // to it safe.
    also_reads: &[2],
    synchronous: "NORMAL",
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
          ) STRICT;",
};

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
            format!("{}… [truncated 7 bytes]", "x".repeat(MAX_LOG_MESSAGE_BYTES - 1))
        );
    }
}
