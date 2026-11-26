//! Hourly per-site counters: how often each HTML page was served and each
//! server function was called, how many of those calls failed, and how long
//! they took. `docs/analytics.md` has the design.
//!
//! Requests only touch memory ([`Stats::record`]: one lock, one map entry).
//! A task flushes the counts to each site's `site.sqlite` every
//! [`FLUSH_INTERVAL`] ([`start_flusher`]), `serve` flushes once more after
//! requests have drained, and the stats API flushes its site before reading,
//! so a crash loses at most the last interval's counts. Previews are never
//! counted: their traffic is the owner testing.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use crate::sites;
use crate::state::AppState;
use crate::storage::{self, Storage};

/// An hour in milliseconds; a row's `hour` is `epoch_ms / HOUR_MS`.
pub const HOUR_MS: i64 = 3_600_000;
/// How often pending counts are written.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// What was counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// An HTML page served by GET with 200 or 304, named by its file under
    /// `public/`.
    Page,
    /// A call to an existing server function, named by its path under the
    /// site (`server/api/x.js`).
    Fn,
}

impl Kind {
    /// The `stats.kind` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Page => "page",
            Kind::Fn => "fn",
        }
    }
}

/// Counts for one name in one hour. Pages only have `calls`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub calls: i64,
    /// Calls answered with a 5xx.
    pub errors: i64,
    /// Wall time of all the calls together.
    pub total_ms: i64,
}

/// Pending counts for one hour and name, as a flush hands them to
/// [`Storage::add_stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    pub hour: i64,
    pub kind: Kind,
    pub name: String,
    pub counts: Counts,
}

/// How [`Storage::stats`] groups rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// Summed per UTC day.
    Day,
    /// As stored, one row per hour.
    Hour,
}

/// A row as read back: `period` is the UTC day (`2026-11-26`) or hour
/// (`2026-11-26T14:00Z`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsRow {
    pub period: String,
    pub kind: String,
    pub name: String,
    pub calls: i64,
    pub errors: i64,
    pub total_ms: i64,
}

/// One site's pending counts, by (hour, kind, name).
type Pending = HashMap<(i64, Kind, String), Counts>;

/// The counters not yet written, by site.
#[derive(Default)]
pub struct Stats {
    pending: Mutex<HashMap<String, Pending>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Counters are plain integers: a panic can't leave them inconsistent.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stats {
    pub fn new() -> Stats {
        Stats::default()
    }

    /// Count one page load or function call now. Preview keys are ignored.
    pub fn record(&self, site: &str, kind: Kind, name: &str, elapsed: Duration, error: bool) {
        self.record_at(storage::now_ms(), site, kind, name, elapsed, error);
    }

    /// [`Stats::record`] at `at_ms` (epoch milliseconds). The hour is fixed
    /// here, so a flush just after the hour still credits the earlier one.
    pub fn record_at(
        &self,
        at_ms: i64,
        site: &str,
        kind: Kind,
        name: &str,
        elapsed: Duration,
        error: bool,
    ) {
        if sites::is_preview(site) {
            return;
        }
        let ms = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
        let mut pending = lock(&self.pending);
        let site_counts = match pending.get_mut(site) {
            Some(c) => c,
            None => pending.entry(site.to_owned()).or_default(),
        };
        let c = site_counts
            .entry((at_ms / HOUR_MS, kind, name.to_owned()))
            .or_default();
        c.calls += 1;
        c.errors += i64::from(error);
        c.total_ms = c.total_ms.saturating_add(ms);
    }

    /// Write every site's pending counts and empty the map. A site whose
    /// database can't be written (deleted meanwhile, schema refused) loses
    /// its counts, with one line on stderr.
    pub fn flush(&self, storage: &Storage) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (site, counts) in pending {
            write(storage, &site, counts);
        }
    }

    /// Write one site's pending counts (before reading its stats).
    pub fn flush_site(&self, storage: &Storage, site: &str) {
        let counts = lock(&self.pending).remove(site);
        if let Some(counts) = counts {
            write(storage, site, counts);
        }
    }

    /// Drop a site's pending counts unwritten (site deletion), so a site
    /// created again under the name doesn't inherit them.
    pub fn forget_site(&self, site: &str) {
        lock(&self.pending).remove(site);
    }
}

fn write(storage: &Storage, site: &str, counts: Pending) {
    let mut tallies: Vec<Tally> = counts
        .into_iter()
        .map(|((hour, kind, name), counts)| Tally {
            hour,
            kind,
            name,
            counts,
        })
        .collect();
    // Busiest first: when an hour runs out of names, the quieter ones are
    // the ones folded into `(other)`.
    tallies
        .sort_by(|a, b| (a.hour, b.counts.calls, &a.name).cmp(&(b.hour, a.counts.calls, &b.name)));
    if let Err(e) = storage.add_stats(site, &tallies) {
        eprintln!(
            "stats: dropped {} pending count(s) for {site}: {e}",
            tallies.len()
        );
    }
}

/// Flush every [`FLUSH_INTERVAL`] (first one interval after start) on the
/// blocking pool. Runs until the returned task is aborted.
pub fn start_flusher(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick =
            tokio::time::interval_at(tokio::time::Instant::now() + FLUSH_INTERVAL, FLUSH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            flush(&state).await;
        }
    })
}

/// Write all pending counts, on the blocking pool.
pub async fn flush(state: &AppState) {
    let st = state.clone();
    let _ = tokio::task::spawn_blocking(move || st.stats().flush(st.storage())).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(stats: &Stats) -> HashMap<String, Pending> {
        lock(&stats.pending).clone()
    }

    #[test]
    fn records_by_site_hour_kind_and_name() {
        let s = Stats::new();
        let hour = 490_000 * HOUR_MS;
        let ms = Duration::from_millis;
        s.record_at(hour, "a", Kind::Fn, "server/x.js", ms(40), false);
        s.record_at(
            hour + HOUR_MS - 1,
            "a",
            Kind::Fn,
            "server/x.js",
            ms(60),
            true,
        );
        s.record_at(hour + HOUR_MS, "a", Kind::Fn, "server/x.js", ms(5), false);
        s.record_at(hour, "a", Kind::Page, "server/x.js", Duration::ZERO, false);
        s.record_at(hour, "b", Kind::Page, "index.html", Duration::ZERO, false);
        // Previews are never counted.
        s.record_at(
            hour,
            "preview--a",
            Kind::Page,
            "index.html",
            Duration::ZERO,
            false,
        );

        let p = pending(&s);
        assert_eq!(p.len(), 2);
        let a = &p["a"];
        assert_eq!(
            a[&(490_000, Kind::Fn, "server/x.js".to_owned())],
            Counts {
                calls: 2,
                errors: 1,
                total_ms: 100
            }
        );
        assert_eq!(
            a[&(490_001, Kind::Fn, "server/x.js".to_owned())],
            Counts {
                calls: 1,
                errors: 0,
                total_ms: 5
            }
        );
        assert_eq!(a[&(490_000, Kind::Page, "server/x.js".to_owned())].calls, 1);
        assert_eq!(p["b"].len(), 1);

        s.forget_site("a");
        assert_eq!(pending(&s).keys().collect::<Vec<_>>(), ["b"]);
    }
}
