//! `kv.sqlite`: the site's key/value store and its quota counters. Values
//! are JSON texts, checked on write and kept byte for byte.
//!
//! `usage` has one row per pool: `site` (the site's own keys) and `user`
//! (every visitor's `user:*` keys), each with its total UTF-8 bytes of keys
//! plus values and its key count. Separate pools mean visitors' saved
//! data can't crowd out the site's shared data (though browsers can still
//! create shared keys through `/__kv`). Triggers on `kv`
//! maintain the rows, so they change in the same transaction as every write
//! and can't drift from the data. A write is applied, the new totals are read
//! back, and the transaction is rolled back if they exceed the quota.
//!
//! Visibility classes gate client access at the `/__kv` boundary and the event
//! fan-out; backend callers see everything:
//! - `private`: backend only; never returned over `/__kv`, never broadcast.
//! - `readonly`: clients may read and subscribe; only the backend writes.
//! - `readwrite`: clients may read and write (the default).

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{Schema, Storage, StorageError, now_ms};
use crate::config::KvQuota;
use crate::events::KvChange;

/// The user's data: every commit is synced to disk (`FULL`).
pub(super) const SCHEMA: Schema = Schema {
    file: "kv.sqlite",
    // "SPkv"
    application_id: 0x5350_6b76,
    version: 2,
    // Version 1 (one quota row, before the pools) has no upgrade step and is
    // refused.
    upgrades: &[],
    also_reads: &[],
    synchronous: "FULL",
    site_owned: false,
    ddl: "CREATE TABLE kv (
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL,
              class TEXT NOT NULL DEFAULT 'readwrite'
                  CHECK (class IN ('private', 'readonly', 'readwrite')),
              updated_at INTEGER NOT NULL
          ) STRICT;
          -- One row per pool. Keys from 'user:' up to (not including) 'user;'
          -- are exactly those starting with 'user:'.
          CREATE TABLE usage (
              pool TEXT PRIMARY KEY CHECK (pool IN ('site', 'user')),
              bytes INTEGER NOT NULL,
              keys INTEGER NOT NULL
          ) STRICT;
          INSERT INTO usage (pool, bytes, keys) VALUES ('site', 0, 0), ('user', 0, 0);
          CREATE TRIGGER kv_insert AFTER INSERT ON kv BEGIN
              UPDATE usage SET
                  bytes = bytes + octet_length(NEW.key) + octet_length(NEW.value),
                  keys = keys + 1
              WHERE pool = iif(NEW.key >= 'user:' AND NEW.key < 'user;', 'user', 'site');
          END;
          CREATE TRIGGER kv_update AFTER UPDATE OF key, value ON kv BEGIN
              UPDATE usage SET
                  bytes = bytes - octet_length(OLD.key) - octet_length(OLD.value),
                  keys = keys - 1
              WHERE pool = iif(OLD.key >= 'user:' AND OLD.key < 'user;', 'user', 'site');
              UPDATE usage SET
                  bytes = bytes + octet_length(NEW.key) + octet_length(NEW.value),
                  keys = keys + 1
              WHERE pool = iif(NEW.key >= 'user:' AND NEW.key < 'user;', 'user', 'site');
          END;
          CREATE TRIGGER kv_delete AFTER DELETE ON kv BEGIN
              UPDATE usage SET
                  bytes = bytes - octet_length(OLD.key) - octet_length(OLD.value),
                  keys = keys - 1
              WHERE pool = iif(OLD.key >= 'user:' AND OLD.key < 'user;', 'user', 'site');
          END;",
};

/// A key's visibility class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvClass {
    Private,
    Readonly,
    Readwrite,
}

impl KvClass {
    pub fn as_str(self) -> &'static str {
        match self {
            KvClass::Private => "private",
            KvClass::Readonly => "readonly",
            KvClass::Readwrite => "readwrite",
        }
    }

    /// Validate a class name from user code (`ctx.kv.setClass`): anything but the
    /// three names, including `""`, is `invalid kv class: <name>`.
    pub fn parse(name: &str) -> Result<KvClass, StorageError> {
        match name {
            "private" => Ok(KvClass::Private),
            "readonly" => Ok(KvClass::Readonly),
            "readwrite" => Ok(KvClass::Readwrite),
            other => Err(StorageError::InvalidClass(other.to_owned())),
        }
    }

    /// An optional class argument: absent or `""` means "keep the existing
    /// class", anything else must be valid.
    pub fn parse_optional(name: Option<&str>) -> Result<Option<KvClass>, StorageError> {
        match name {
            None | Some("") => Ok(None),
            Some(n) => KvClass::parse(n).map(Some),
        }
    }
}

/// The outcome of a client write ([`Storage::kv_client_set`],
/// [`Storage::kv_client_remove`]) that didn't fail outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientWrite {
    /// Written (or, for a delete, removed or already absent).
    Done,
    /// Refused: the key is readonly.
    ReadOnly,
    /// Refused: the key is private, which clients must see as absent.
    Private,
}

impl ClientWrite {
    /// The refusal for a key with this existing class, if any.
    fn denied(existing: Option<KvClass>) -> Option<ClientWrite> {
        match existing? {
            KvClass::Readwrite => None,
            KvClass::Readonly => Some(ClientWrite::ReadOnly),
            KvClass::Private => Some(ClientWrite::Private),
        }
    }
}

impl ToSql for KvClass {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

impl FromSql for KvClass {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        // The column's CHECK constraint admits only the three names.
        KvClass::parse(value.as_str()?).map_err(|e| FromSqlError::Other(Box::new(e)))
    }
}

impl Storage {
    /// The key's class; `Readwrite` if the key doesn't exist.
    pub fn kv_class(&self, site: &str, key: &str) -> Result<KvClass, StorageError> {
        self.with_kv_db(site, |conn| {
            Ok(conn
                .prepare_cached("SELECT class FROM kv WHERE key = ?")?
                .query_row([key], |r| r.get(0))
                .optional()?
                .unwrap_or(KvClass::Readwrite))
        })
    }

    /// The stored text, or `None`.
    pub fn kv_get(&self, site: &str, key: &str) -> Result<Option<String>, StorageError> {
        self.with_kv_db(site, |conn| {
            Ok(conn
                .prepare_cached("SELECT value FROM kv WHERE key = ?")?
                .query_row([key], |r| r.get(0))
                .optional()?)
        })
    }

    /// Store `value` (a JSON text, kept byte for byte) under `key` and notify
    /// subscribers (unless the key is private). `cls: Some(_)` (re)classifies
    /// the key; `None` keeps an existing key's class (new keys are readwrite).
    /// Fails with [`StorageError::NotJson`] for a value that isn't JSON and
    /// with [`StorageError::Quota`] when the write would exceed a site quota,
    /// leaving the store unchanged.
    pub fn kv_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
        cls: Option<KvClass>,
    ) -> Result<(), StorageError> {
        self.write(site, key, value, cls, false).map(drop)
    }

    /// A client's write (`PUT /__kv/<key>`): [`Storage::kv_set`] keeping the
    /// key's class, but only if the key is absent or readwrite. The class is
    /// checked in the write's transaction, so a key the backend makes readonly
    /// or private while the request body is still arriving is not overwritten.
    pub fn kv_client_set(
        &self,
        site: &str,
        key: &str,
        value: &str,
    ) -> Result<ClientWrite, StorageError> {
        self.write(site, key, value, None, true)
    }

    /// The write behind [`Storage::kv_set`] and [`Storage::kv_client_set`].
    /// `client`: refuse (leaving the store unchanged) if the existing key
    /// isn't readwrite.
    fn write(
        &self,
        site: &str,
        key: &str,
        value: &str,
        cls: Option<KvClass>,
        client: bool,
    ) -> Result<ClientWrite, StorageError> {
        if serde_json::from_str::<serde::de::IgnoredAny>(value).is_err() {
            return Err(StorageError::NotJson);
        }
        let quota = &self.inner.quota;
        self.with_kv_db(site, |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<KvClass> = tx
                .prepare_cached("SELECT class FROM kv WHERE key = ?")?
                .query_row([key], |r| r.get(0))
                .optional()?;
            if client && let Some(denied) = ClientWrite::denied(existing) {
                return Ok(denied);
            }
            let is_new = existing.is_none();
            if is_new {
                check_user_keys(&tx, quota, key)?;
            }
            let class: KvClass = match cls {
                Some(c) => tx
                    .prepare_cached(
                        "INSERT INTO kv (key, value, class, updated_at) VALUES (?, ?, ?, ?) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                         class = excluded.class, updated_at = excluded.updated_at \
                         RETURNING class",
                    )?
                    .query_row(params![key, value, c, now_ms()], |r| r.get(0))?,
                // A new row defaults to readwrite; ON CONFLICT leaves an
                // existing row's class alone.
                None => tx
                    .prepare_cached(
                        "INSERT INTO kv (key, value, updated_at) VALUES (?, ?, ?) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                         updated_at = excluded.updated_at \
                         RETURNING class",
                    )?
                    .query_row(params![key, value, now_ms()], |r| r.get(0))?,
            };
            check_totals(&tx, quota, key, is_new)?;
            check_user_bytes(&tx, quota, key)?;
            tx.commit()?;

            if class != KvClass::Private {
                self.inner
                    .events
                    .kv_changed(site, KvChange::Set { key, value });
            }
            Ok(ClientWrite::Done)
        })
    }

    /// Reclassify an existing key (no-op if absent, no event).
    pub fn kv_set_class(&self, site: &str, key: &str, cls: KvClass) -> Result<(), StorageError> {
        self.with_kv_db(site, |conn| {
            conn.prepare_cached("UPDATE kv SET class = ? WHERE key = ?")?
                .execute(params![cls, key])?;
            Ok(())
        })
    }

    /// Delete `key` and notify subscribers, unless it was private or absent.
    pub fn kv_remove(&self, site: &str, key: &str) -> Result<(), StorageError> {
        self.remove(site, key, false).map(drop)
    }

    /// A client's delete (`DELETE /__kv/<key>`): [`Storage::kv_remove`], but
    /// only if the key is absent or readwrite, checked atomically with the
    /// delete.
    pub fn kv_client_remove(&self, site: &str, key: &str) -> Result<ClientWrite, StorageError> {
        self.remove(site, key, true)
    }

    fn remove(&self, site: &str, key: &str, client: bool) -> Result<ClientWrite, StorageError> {
        self.with_kv_db(site, |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if client {
                let existing: Option<KvClass> = tx
                    .prepare_cached("SELECT class FROM kv WHERE key = ?")?
                    .query_row([key], |r| r.get(0))
                    .optional()?;
                if let Some(denied) = ClientWrite::denied(existing) {
                    return Ok(denied);
                }
            }
            let removed: Option<KvClass> = tx
                .prepare_cached("DELETE FROM kv WHERE key = ? RETURNING class")?
                .query_row([key], |r| r.get(0))
                .optional()?;
            tx.commit()?;
            if removed.is_some_and(|c| c != KvClass::Private) {
                self.inner.events.kv_changed(site, KvChange::Delete { key });
            }
            Ok(ClientWrite::Done)
        })
    }

    /// Every key, sorted (binary collation). Includes private keys:
    /// backend use only.
    pub fn kv_keys(&self, site: &str) -> Result<Vec<String>, StorageError> {
        self.with_kv_db(site, |conn| keys(conn, "SELECT key FROM kv ORDER BY key"))
    }

    /// One user's keys (`user:<id>:*`) with the namespace stripped, sorted.
    /// A range scan on the primary key, so it doesn't read other users' rows.
    pub fn kv_user_keys(&self, site: &str, id: &str) -> Result<Vec<String>, StorageError> {
        let prefix = format!("{USER_PREFIX}{id}:");
        let (start, end) = user_range(&prefix);
        self.with_kv_db(site, |conn| {
            let mut stmt =
                conn.prepare_cached("SELECT key FROM kv WHERE key >= ? AND key < ? ORDER BY key")?;
            let rows = stmt.query_map([start, end.as_str()], |r| r.get::<_, String>(0))?;
            rows.map(|k| Ok(k?.split_off(prefix.len()))).collect()
        })
    }

    /// Client-visible keys (no private, no `user:*`), sorted.
    pub fn kv_visible_keys(&self, site: &str) -> Result<Vec<String>, StorageError> {
        self.with_kv_db(site, |conn| {
            keys(
                conn,
                // Keys starting with "user:" sort from "user:" up to "user;".
                "SELECT key FROM kv WHERE class != 'private' AND NOT (key >= 'user:' AND key < 'user;') ORDER BY key",
            )
        })
    }
}

fn keys(conn: &Connection, sql: &str) -> Result<Vec<String>, StorageError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// After a write (inside its transaction): fail if the pool `key` belongs to
/// (the site's own keys, or all visitors' `user:*` keys) now exceeds its
/// caps. The key cap only stops new keys, so a pool already over a lowered
/// cap can still overwrite.
fn check_totals(
    conn: &Connection,
    q: &KvQuota,
    key: &str,
    is_new: bool,
) -> Result<(), StorageError> {
    let user = key.starts_with(USER_PREFIX);
    let (pool, max_bytes, max_keys) = if user {
        ("user", q.user_pool_bytes, q.user_pool_rows)
    } else {
        ("site", q.bytes, q.rows)
    };
    let (bytes, keys): (i64, i64) = conn
        .prepare_cached("SELECT bytes, keys FROM usage WHERE pool = ?")?
        .query_row([pool], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if bytes.unsigned_abs() > max_bytes {
        return Err(StorageError::Quota(if user {
            format!("storage limit for all users exceeded ({max_bytes} bytes)")
        } else {
            format!("site storage limit exceeded ({max_bytes} bytes)")
        }));
    }
    if is_new && keys.unsigned_abs() > max_keys {
        return Err(StorageError::Quota(if user {
            format!("key limit for all users exceeded ({max_keys} keys)")
        } else {
            format!("site key limit exceeded ({max_keys} keys)")
        }));
    }
    Ok(())
}

/// The `[start, end)` key range of one user's namespace: the prefix ends in
/// `:`, so its keys sort before the same text ending in `;`.
fn user_range(prefix: &str) -> (&str, String) {
    (prefix, format!("{};", &prefix[..prefix.len() - 1]))
}

/// After a write to a per-user key (inside its transaction): fail if that
/// user's keys and values now exceed the per-user byte cap.
fn check_user_bytes(conn: &Connection, q: &KvQuota, key: &str) -> Result<(), StorageError> {
    let Some(prefix) = user_prefix(key) else {
        return Ok(());
    };
    let (start, end) = user_range(prefix);
    let bytes: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(octet_length(key) + octet_length(value)), 0) \
             FROM kv WHERE key >= ? AND key < ?",
        )?
        .query_row([start, end.as_str()], |r| r.get(0))?;
    if bytes.unsigned_abs() > q.user_bytes {
        return Err(StorageError::Quota(format!(
            "per-user storage limit exceeded ({} bytes)",
            q.user_bytes
        )));
    }
    Ok(())
}

/// Before writing a new key: fail if it is a per-user key (`user:<id>:*`)
/// and that user already has the maximum number of keys.
fn check_user_keys(conn: &Connection, q: &KvQuota, key: &str) -> Result<(), StorageError> {
    let Some(prefix) = user_prefix(key) else {
        return Ok(());
    };
    let (start, end) = user_range(prefix);
    let n: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM kv WHERE key >= ? AND key < ?")?
        .query_row([start, end.as_str()], |r| r.get(0))?;
    if n.unsigned_abs() >= q.user_keys {
        return Err(StorageError::Quota(format!(
            "per-user key limit exceeded ({} keys)",
            q.user_keys
        )));
    }
    Ok(())
}

/// The `user:<id>:` prefix of a per-user key (case-sensitive; `<id>` is
/// non-empty and has no `:`).
fn user_prefix(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(USER_PREFIX)?;
    let colon = rest.find(':')?;
    (colon > 0).then(|| &key[..USER_PREFIX.len() + colon + 1])
}

/// The visitors' namespace (see [`crate::identity::USER_KEY_PREFIX`]).
const USER_PREFIX: &str = crate::identity::USER_KEY_PREFIX;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_prefixes() {
        assert_eq!(user_prefix("user:abc:k"), Some("user:abc:"));
        assert_eq!(user_prefix("user:abc:k:more"), Some("user:abc:"));
        assert_eq!(user_prefix("user::k"), None);
        assert_eq!(user_prefix("user:abc"), None);
        assert_eq!(user_prefix("users:abc:k"), None);
        assert_eq!(user_prefix("USER:abc:k"), None);
    }

    #[test]
    fn classes() {
        assert_eq!(KvClass::parse("private").ok(), Some(KvClass::Private));
        assert_eq!(
            KvClass::parse("secret").map_err(|e| e.to_string()),
            Err("invalid kv class: secret".to_owned())
        );
        assert_eq!(
            KvClass::parse("").map_err(|e| e.to_string()),
            Err("invalid kv class: ".to_owned())
        );
        assert_eq!(KvClass::parse_optional(Some("")).ok(), Some(None));
        assert_eq!(KvClass::parse_optional(None).ok(), Some(None));
        assert!(KvClass::parse_optional(Some("nope")).is_err());
    }
}
