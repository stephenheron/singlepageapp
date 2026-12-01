//! The file store's sweep, for each slot with stored objects:
//!
//! - every [`GARBAGE_EVERY`] (and when a write finds the slot over its
//!   garbage allowance), unlink blobs that have been garbage for
//!   [`GARBAGE_GRACE`] (a reader that found a row before it was replaced or
//!   deleted has that long to open its blob, and a backup that copies
//!   `objects/` within that time of `.backup`-ing `files.sqlite` is
//!   consistent);
//!
//! and every [`EVERY`], and at startup, that and:
//!
//! - remove uploads left in `tmp/` for over [`STALE_AGE`] (a crash);
//! - remove blobs over [`STALE_AGE`] old that no row of `objects` or
//!   `garbage` names (a crash between a blob's rename and its row's commit).

use std::path::Path;
use std::time::Duration;

use super::{BlobId, FileError, FileStore};
use crate::sites;
use crate::storage::{DATA_DIR, now_ms};

/// How long a replaced or deleted object's blob is kept.
pub const GARBAGE_GRACE: Duration = Duration::from_secs(15 * 60);
/// How old a temp file or an unreferenced blob must be to be removed.
pub const STALE_AGE: Duration = Duration::from_secs(60 * 60);
/// How often the whole sweep runs.
pub const EVERY: Duration = Duration::from_secs(60 * 60);
/// How often expired garbage is unlinked: often, so replaced versions stop
/// using disk soon after their grace period ends.
pub const GARBAGE_EVERY: Duration = Duration::from_secs(60);

/// What one slot's sweep removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub garbage: usize,
    pub temp: usize,
    pub orphans: usize,
}

/// Sweep one slot, with the given ages (the constants above, or shorter in
/// tests).
pub async fn sweep_slot(
    store: &FileStore,
    slot: &str,
    grace: Duration,
    stale: Duration,
) -> Result<Swept, FileError> {
    let mut out = Swept {
        garbage: sweep_garbage(store, slot, grace).await?,
        ..Swept::default()
    };
    let blobs = store.blobs();
    let st = store.storage().clone();

    out.temp = blobs.remove_stale(slot, stale).await?;

    // Blobs no row names. Listed before the names are read: a blob
    // committed after the listing isn't in it, and one committed or linked
    // just before it is too young to be removed.
    let listed = blobs.list(slot).await?;
    let s = slot.to_owned();
    let names = tokio::task::spawn_blocking(move || st.files_blob_names(&s))
        .await
        .map_err(|e| FileError::Internal(e.to_string()))??;
    for (id, age) in listed {
        if age > stale && !names.contains(id.as_str()) {
            blobs.delete(slot, &id).await?;
            out.orphans += 1;
        }
    }
    Ok(out)
}

/// Unlink the slot's blobs that have been garbage for `grace`, and forget
/// them; how many went.
pub async fn sweep_garbage(
    store: &FileStore,
    slot: &str,
    grace: Duration,
) -> Result<usize, FileError> {
    let blobs = store.blobs();
    let st = store.storage().clone();
    let before = now_ms() - i64::try_from(grace.as_millis()).unwrap_or(i64::MAX);
    let s = slot.to_owned();
    let garbage = {
        let st = st.clone();
        tokio::task::spawn_blocking(move || st.files_garbage(&s, before))
            .await
            .map_err(|e| FileError::Internal(e.to_string()))??
    };
    let mut n = 0;
    for name in garbage {
        if let Some(id) = BlobId::parse(&name) {
            blobs.delete(slot, &id).await?;
        }
        let (st, s) = (st.clone(), slot.to_owned());
        tokio::task::spawn_blocking(move || st.files_forget_garbage(&s, &name))
            .await
            .map_err(|e| FileError::Internal(e.to_string()))??;
        n += 1;
    }
    Ok(n)
}

/// Every slot that may hold blobs: each site and its preview with a
/// `data/objects/` directory.
fn slots(sites_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for name in sites::list(sites_dir) {
        for key in [name.clone(), sites::preview_key(&name)] {
            let objects = sites::site_dir(sites_dir, &key)
                .join(DATA_DIR)
                .join(super::local::OBJECTS_DIR);
            if objects.is_dir() {
                out.push(key);
            }
        }
    }
    out
}

/// Sweep every slot once; failures are logged and the sweep goes on.
pub async fn sweep_all(store: &FileStore, sites_dir: &Path) {
    for slot in slots(sites_dir) {
        match sweep_slot(store, &slot, GARBAGE_GRACE, STALE_AGE).await {
            Ok(s) if s != Swept::default() => eprintln!(
                "[files] swept {slot}: {} garbage, {} temp, {} unreferenced",
                s.garbage, s.temp, s.orphans
            ),
            Ok(_) | Err(FileError::NoSite) => {}
            Err(e) => eprintln!("[files] sweeping {slot}: {e}"),
        }
    }
}

/// Unlink every slot's expired garbage; failures are logged.
pub async fn sweep_all_garbage(store: &FileStore, sites_dir: &Path) {
    for slot in slots(sites_dir) {
        match sweep_garbage(store, &slot, GARBAGE_GRACE).await {
            Ok(0) | Err(FileError::NoSite) => {}
            Ok(n) => eprintln!("[files] swept {slot}: {n} garbage"),
            Err(e) => eprintln!("[files] sweeping {slot}'s garbage: {e}"),
        }
    }
}

/// Run the whole sweep now and every [`EVERY`], and the garbage sweep every
/// [`GARBAGE_EVERY`] between (server boot).
pub fn start(store: FileStore, sites_dir: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(GARBAGE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_full: Option<tokio::time::Instant> = None;
        loop {
            tick.tick().await;
            if last_full.is_none_or(|t| t.elapsed() >= EVERY) {
                last_full = Some(tokio::time::Instant::now());
                sweep_all(&store, &sites_dir).await;
            } else {
                sweep_all_garbage(&store, &sites_dir).await;
            }
        }
    })
}
