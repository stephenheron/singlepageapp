//! Per-process cron scheduler. Each site's `singlepage.json` carries a `cron`
//! object of `{ jobName: expression }`; `jobName` runs
//! `sites/<site>/cron/<jobName>.js` on that schedule with `(event, ctx)`, where
//! `event` is `{ job, scheduledAt }`. The config is the source of truth: a job
//! with no file logs an error each time it fires; a file with no entry never
//! runs; an entry whose expression is invalid (or not a string) is logged and
//! skipped.
//!
//! Schedules are evaluated in UTC. Expressions are parsed with the `croner`
//! crate: 5 fields (minute hour day-of-month month day-of-week), or 6 with
//! leading seconds, or 7 with a trailing year; `*`, ranges, lists, steps,
//! month and weekday names, `L` (last day / last weekday of the month), `#`
//! (nth weekday) and `W` (nearest weekday); when both day fields are
//! restricted, either matching is enough. Nicknames: `@yearly`, `@annually`,
//! `@monthly`, `@weekly`, `@daily`, `@midnight`, `@hourly`. A `?` is read as
//! `*` in any field. An ISO 8601 date-time (anything with a `:`) runs once at
//! that instant, in UTC unless it carries an offset. Not supported: `@reboot`
//! and a list containing `*` or `?` (`1,*`).
//!
//! A tick is skipped while the previous run of the same job is still going.
//! Stopping a site's schedule never cancels a run already in progress.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

/// Wall-clock budget per cron run (`CRON_DEADLINE_MS`).
pub const CRON_DEADLINE: Duration = Duration::from_secs(30);

/// Longest single sleep before the wall clock is re-read, so a clock change
/// or a suspended host doesn't leave a job sleeping past its time.
const MAX_SLEEP: Duration = Duration::from_secs(30);

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// What the scheduler drives: running a job and logging for a site.
pub trait JobRunner: Send + Sync + 'static {
    /// Run `cron/<job>.js` once (and log its failure).
    fn run(&self, site: &str, job: &str) -> BoxFuture;
    /// Append a line to the site's logs (the invalid-expression lines).
    fn log(&self, site: &str, source: &str, level: &str, message: &str);
}

/// When a job runs.
#[derive(Debug, Clone)]
pub enum Schedule {
    Cron(Box<croner::Cron>),
    /// An ISO 8601 date-time pattern: one run at that instant (none if past).
    Once(Timestamp),
}

impl Schedule {
    /// Parse an expression (see the module docs), or the error message.
    pub fn parse(expr: &str) -> Result<Schedule, String> {
        let trimmed = expr.trim();
        if trimmed.contains(':') {
            return parse_iso(trimmed).map(Schedule::Once);
        }
        let mapped = if trimmed.eq_ignore_ascii_case("@midnight") {
            "@daily".to_owned()
        } else {
            trimmed.replace('?', "*")
        };
        croner::Cron::from_str(&mapped)
            .map(|c| Schedule::Cron(Box::new(c)))
            .map_err(|e| e.to_string())
    }

    /// The first run strictly after `now`; `None` when there is none.
    pub fn next_after(&self, now: Timestamp) -> Option<Timestamp> {
        match self {
            Schedule::Cron(c) => c
                .find_next_occurrence(&now.to_zoned_datetime(TimeZone::UTC), false)
                .ok()
                .map(|z| z.timestamp()),
            Schedule::Once(at) => (*at > now).then_some(*at),
        }
    }
}

/// `YYYY-MM-DD[T ]HH:MM[:SS[.fff]]`, optionally with `Z` or an offset;
/// without one it is UTC.
fn parse_iso(s: &str) -> Result<Timestamp, String> {
    let invalid = || format!("invalid ISO 8601 date-time {s:?}");
    if let Ok(ts) = s.parse::<Timestamp>() {
        return Ok(ts);
    }
    let civil: jiff::civil::DateTime = s.parse().map_err(|_| invalid())?;
    civil
        .to_zoned_datetime(TimeZone::UTC)
        .map(|z| z.timestamp())
        .map_err(|_| invalid())
}

/// The `cron` object of a site's `singlepage.json`, by job name. A missing
/// or unreadable file, or one without a `cron` object, has no jobs.
pub fn read_cron_config(path: &Path) -> BTreeMap<String, serde_json::Value> {
    #[derive(serde::Deserialize)]
    struct Config {
        cron: Option<BTreeMap<String, serde_json::Value>>,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Config>(&text).ok())
        .and_then(|c| c.cron)
        .unwrap_or_default()
}

#[derive(Default)]
struct Inflight {
    count: AtomicUsize,
    idle: Notify,
}

/// Counts a run in progress; dropping it ends the run.
struct RunGuard(Arc<Inflight>);

impl RunGuard {
    fn new(inflight: &Arc<Inflight>) -> RunGuard {
        inflight.count.fetch_add(1, Ordering::SeqCst);
        RunGuard(Arc::clone(inflight))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

#[derive(Default)]
struct State {
    /// Each site's job loops.
    sites: HashMap<String, Vec<AbortHandle>>,
    /// Set by [`Scheduler::shutdown`]: nothing is scheduled any more.
    stopped: bool,
}

/// All sites' schedules.
#[derive(Default)]
pub struct Scheduler {
    state: Mutex<State>,
    inflight: Arc<Inflight>,
}

impl Scheduler {
    pub fn new() -> Scheduler {
        Scheduler::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop and forget every job of a site.
    pub fn stop_site(&self, site: &str) {
        if let Some(jobs) = self.lock().sites.remove(site) {
            for j in jobs {
                j.abort();
            }
        }
    }

    /// Rebuild a site's schedule from `config` (its
    /// `singlepage.json`). Invalid expressions are logged and skipped. Must be
    /// called within a Tokio runtime (job loops are spawned on it).
    pub fn reschedule(&self, site: &str, config: &Path, runner: &Arc<dyn JobRunner>) {
        let mut st = self.lock();
        if let Some(jobs) = st.sites.remove(site) {
            for j in jobs {
                j.abort();
            }
        }
        if st.stopped {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            eprintln!("cron: no runtime to schedule {site} on");
            return;
        };
        let mut jobs = Vec::new();
        for (name, expr) in read_cron_config(config) {
            let parsed = match expr.as_str() {
                Some(e) => Schedule::parse(e),
                None => Err(format!("{expr} is not a string")),
            };
            match parsed {
                Ok(schedule) => {
                    let task = rt.spawn(job_loop(
                        schedule,
                        site.to_owned(),
                        name,
                        Arc::clone(runner),
                        Arc::clone(&self.inflight),
                    ));
                    jobs.push(task.abort_handle());
                }
                // Never let one bad entry break the scheduler.
                Err(e) => runner.log(
                    site,
                    "cron",
                    "error",
                    &format!("invalid cron expression for \"{name}\": {e}"),
                ),
            }
        }
        if !jobs.is_empty() {
            st.sites.insert(site.to_owned(), jobs);
        }
    }

    /// Schedule every site directory under `sites_dir`.
    pub fn start_all(
        &self,
        sites_dir: &Path,
        config_path: impl Fn(&str) -> std::path::PathBuf,
        runner: &Arc<dyn JobRunner>,
    ) {
        let Ok(entries) = std::fs::read_dir(sites_dir) else {
            return; // no sites dir: nothing to schedule
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(site) = entry.file_name().to_str()
            {
                self.reschedule(site, &config_path(site), runner);
            }
        }
    }

    /// Server shutdown: stop every schedule and refuse new ones. Runs already
    /// going continue; [`Scheduler::drain`] waits for them.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        st.stopped = true;
        for (_, jobs) in st.sites.drain() {
            for j in jobs {
                j.abort();
            }
        }
    }

    /// Resolves once no run is in progress.
    pub async fn drain(&self) {
        loop {
            let idle = self.inflight.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.inflight.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Runs in progress (tests).
    pub fn running(&self) -> usize {
        self.inflight.count.load(Ordering::SeqCst)
    }

    /// Scheduled job count for a site (tests).
    pub fn job_count(&self, site: &str) -> usize {
        self.lock().sites.get(site).map_or(0, Vec::len)
    }
}

/// Sleep until the wall clock reaches `at`.
async fn sleep_until(at: Timestamp) {
    loop {
        let now = Timestamp::now();
        if now >= at {
            return;
        }
        let left = Duration::try_from(at.duration_since(now)).unwrap_or(Duration::ZERO);
        tokio::time::sleep(left.min(MAX_SLEEP)).await;
    }
}

/// One job: wait for each tick and start a run, unless the previous one is
/// still going. Ends when the schedule has no more runs (or is aborted).
async fn job_loop(
    schedule: Schedule,
    site: String,
    name: String,
    runner: Arc<dyn JobRunner>,
    inflight: Arc<Inflight>,
) {
    let busy = Arc::new(AtomicBool::new(false));
    loop {
        let Some(next) = schedule.next_after(Timestamp::now()) else {
            return;
        };
        sleep_until(next).await;
        if busy.swap(true, Ordering::SeqCst) {
            continue; // protect: the previous run is still in progress
        }
        let guard = RunGuard::new(&inflight);
        let run = runner.run(&site, &name);
        let busy = Arc::clone(&busy);
        // Its own task: stopping the schedule must not cancel a run.
        tokio::spawn(async move {
            run.await;
            busy.store(false, Ordering::SeqCst);
            drop(guard);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Fake {
        /// (site, job) per started run.
        runs: StdMutex<Vec<(String, String)>>,
        logs: StdMutex<Vec<(String, String, String)>>,
        /// How long each run takes.
        run_for: Duration,
    }

    impl JobRunner for Fake {
        fn run(&self, site: &str, job: &str) -> BoxFuture {
            self.runs
                .lock()
                .expect("lock")
                .push((site.to_owned(), job.to_owned()));
            let d = self.run_for;
            Box::pin(async move { tokio::time::sleep(d).await })
        }
        fn log(&self, site: &str, source: &str, _level: &str, message: &str) {
            self.logs.lock().expect("lock").push((
                site.to_owned(),
                source.to_owned(),
                message.to_owned(),
            ));
        }
    }

    fn runs(f: &Fake, job: &str) -> usize {
        f.runs
            .lock()
            .expect("lock")
            .iter()
            .filter(|(_, j)| j == job)
            .count()
    }

    fn config(dir: &Path, json: &str) -> std::path::PathBuf {
        let p = dir.join("singlepage.json");
        std::fs::write(&p, json).expect("write config");
        p
    }

    #[test]
    fn parses_the_documented_forms() {
        let at = |s: &str| s.parse::<Timestamp>().expect("ts");
        let now = at("2026-11-25T12:34:56.5Z");
        let next = |e: &str| {
            Schedule::parse(e)
                .expect(e)
                .next_after(now)
                .map(|t| t.to_string())
        };
        assert_eq!(next("* * * * * *").as_deref(), Some("2026-11-25T12:34:57Z"));
        assert_eq!(next("* * * * *").as_deref(), Some("2026-11-25T12:35:00Z"));
        assert_eq!(
            next("*/5 * * * * *").as_deref(),
            Some("2026-11-25T12:35:00Z")
        );
        assert_eq!(next("0 0 L * *").as_deref(), Some("2026-11-30T00:00:00Z"));
        assert_eq!(next("0 0 * * 5#L").as_deref(), Some("2026-11-27T00:00:00Z"));
        assert_eq!(next("@hourly").as_deref(), Some("2026-11-25T13:00:00Z"));
        assert_eq!(next("@annually").as_deref(), Some("2027-01-01T00:00:00Z"));
        // 2026-11-28 is a Saturday: the nearest weekday is Friday the 27th.
        assert_eq!(next("0 0 28W * *").as_deref(), Some("2026-11-27T00:00:00Z"));
        assert_eq!(next("0 0 * * MON-FRI").as_deref(), Some("2026-11-26T00:00:00Z"));
        // Both day fields restricted: either may match (the 1st, or a Friday).
        assert_eq!(next("0 0 1 * FRI").as_deref(), Some("2026-11-27T00:00:00Z"));
        // Mapped forms.
        assert_eq!(next("@midnight").as_deref(), Some("2026-11-26T00:00:00Z"));
        assert_eq!(next("@MIDNIGHT").as_deref(), Some("2026-11-26T00:00:00Z"));
        assert_eq!(next("? * * * *").as_deref(), Some("2026-11-25T12:35:00Z"));
        assert_eq!(next("0 0 ? * MON").as_deref(), Some("2026-11-30T00:00:00Z"));
        assert_eq!(
            next("2030-01-23T00:00:00Z").as_deref(),
            Some("2030-01-23T00:00:00Z")
        );
        assert_eq!(
            next("2030-01-23T00:00:00+02:00").as_deref(),
            Some("2030-01-22T22:00:00Z")
        );
        // A past date or a date that never comes: no runs, no error.
        assert_eq!(next("2020-01-23T00:00:00Z"), None);
        assert_eq!(next("0 0 30 2 *"), None);
        assert_eq!(next("0 0 0 1 1 * 2020"), None);
        for bad in [
            "not a cron expression",
            "* * * *",
            "60 * * * *",
            "*/0 * * * *",
            "*/? * * * *",
            "1,? * * * *",
            "",
            "   ",
            "@reboot",
            "2030-1-23T00:00:00",
            "2030-01-23T25:00:00",
            "2030-01-23",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn iso_dates_without_an_offset_are_utc() {
        let Ok(Schedule::Once(ts)) = Schedule::parse("2030-01-23T00:00:00") else {
            panic!("not a one-shot")
        };
        assert_eq!(ts.to_string(), "2030-01-23T00:00:00Z");
        assert_eq!(
            Schedule::parse("2030-01-23T25:00:00").err().as_deref(),
            Some(r#"invalid ISO 8601 date-time "2030-01-23T25:00:00""#)
        );
    }

    #[test]
    fn config_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = config(
            dir.path(),
            r#"{"name":"s","cron":{"b":"* * * * *","n":5,"a":"x"}}"#,
        );
        let got: Vec<(String, String)> = read_cron_config(&p)
            .into_iter()
            .map(|(k, v)| (k, v.to_string()))
            .collect();
        assert_eq!(
            got,
            [
                ("a".to_owned(), r#""x""#.to_owned()),
                ("b".to_owned(), r#""* * * * *""#.to_owned()),
                ("n".to_owned(), "5".to_owned()),
            ]
        );
        for no_jobs in [
            "{ not json",
            r#"{"cron":"* * * * *"}"#,
            r#"{"cron":["@daily"]}"#,
            r#"{"cron":null}"#,
            "{}",
            "[]",
            "5",
        ] {
            let p = config(dir.path(), no_jobs);
            assert!(read_cron_config(&p).is_empty(), "{no_jobs}");
        }
        assert!(read_cron_config(&dir.path().join("missing.json")).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn schedules_reschedules_and_stops() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = Arc::new(Fake::default());
        let runner: Arc<dyn JobRunner> = fake.clone();
        let sched = Scheduler::new();
        let p = config(
            dir.path(),
            r#"{"cron":{"tick":"* * * * * *","bad":"nope","later":"0 0 1 1 *","num":5}}"#,
        );
        sched.reschedule("s", &p, &runner);
        assert_eq!(sched.job_count("s"), 2);
        {
            let logs = fake.logs.lock().expect("lock");
            assert_eq!(logs.len(), 2);
            assert_eq!((logs[0].0.as_str(), logs[0].1.as_str()), ("s", "cron"));
            assert!(
                logs[0]
                    .2
                    .starts_with("invalid cron expression for \"bad\": "),
                "{}",
                logs[0].2
            );
            assert_eq!(
                logs[1].2,
                "invalid cron expression for \"num\": 5 is not a string"
            );
        }
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let ticks = runs(&fake, "tick");
        assert!((2..=3).contains(&ticks), "{ticks}");
        assert_eq!(runs(&fake, "later"), 0);

        // A new config replaces the old schedule.
        let p = config(dir.path(), r#"{"cron":{"other":"* * * * * *"}}"#);
        sched.reschedule("s", &p, &runner);
        assert_eq!(sched.job_count("s"), 1);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(runs(&fake, "tick"), ticks);
        assert!(runs(&fake, "other") >= 1);

        sched.stop_site("s");
        assert_eq!(sched.job_count("s"), 0);
        let other = runs(&fake, "other");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(runs(&fake, "other"), other);

        // An invalid config unschedules everything.
        let p = config(dir.path(), r#"{"cron":{"tick":"* * * * * *"}}"#);
        sched.reschedule("s", &p, &runner);
        assert_eq!(sched.job_count("s"), 1);
        let p = config(dir.path(), "{ not json");
        sched.reschedule("s", &p, &runner);
        assert_eq!(sched.job_count("s"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tick_is_skipped_while_the_previous_run_is_going() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Each run takes 4 s on an every-second schedule.
        let fake = Arc::new(Fake {
            run_for: Duration::from_secs(4),
            ..Fake::default()
        });
        let runner: Arc<dyn JobRunner> = fake.clone();
        let sched = Scheduler::new();
        let p = config(dir.path(), r#"{"cron":{"slow":"* * * * * *"}}"#);
        sched.reschedule("s", &p, &runner);
        // The first tick comes within 1 s and its run lasts until 4-5 s, so at
        // 3.5 s three ticks have passed but only one run has started.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(runs(&fake, "slow"), 1);
        assert_eq!(sched.running(), 1);

        // Shutdown stops scheduling; drain waits for the run in progress.
        sched.shutdown();
        assert_eq!(sched.job_count("s"), 0);
        tokio::time::timeout(Duration::from_secs(5), sched.drain())
            .await
            .expect("drained");
        assert_eq!(sched.running(), 0);
        // And nothing new is scheduled after shutdown.
        sched.reschedule("s", &p, &runner);
        assert_eq!(sched.job_count("s"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_all_schedules_every_site_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        for s in ["a", "b"] {
            std::fs::create_dir(dir.path().join(s)).expect("mkdir");
            config(&dir.path().join(s), r#"{"cron":{"j":"0 0 1 1 *"}}"#);
        }
        std::fs::write(dir.path().join("not-a-site"), "").expect("file");
        let fake = Arc::new(Fake::default());
        let runner: Arc<dyn JobRunner> = fake.clone();
        let sched = Scheduler::new();
        let root = dir.path().to_path_buf();
        sched.start_all(
            dir.path(),
            |s| root.join(s).join("singlepage.json"),
            &runner,
        );
        assert_eq!((sched.job_count("a"), sched.job_count("b")), (1, 1));
        sched.start_all(&dir.path().join("missing"), |s| root.join(s), &runner);
    }
}
