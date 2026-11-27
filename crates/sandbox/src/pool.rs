//! The context pool: up to `max_contexts_per_handler` contexts per (site, file),
//! `max_contexts_total` overall, each a worker thread (see worker.rs).
//!
//! Lifecycle rules:
//! - A context runs one call at a time: it is dispatched only from the idle
//!   list, and leaves it when dispatched.
//! - It rejoins the idle list only when its worker says so, which it does only
//!   when the call has finished AND no async host work is pending.
//! - A timed-out or interrupted context is retired by its worker, never reused.
//! - A source/dependency change (or `invalidate`) bumps the pool generation:
//!   idle contexts are shut down at once, busy ones retire when their work
//!   drains (their `idle` offer is refused).
//! - Only the worker thread frees its engine context, after its loop has ended.
//! - An idle context past `idle_ttl` is shut down by the reaper (one thread per
//!   sandbox, sleeping until the oldest idle context expires). It takes the
//!   context off the idle list under the pool lock before telling it to stop,
//!   exactly like LRU eviction, so it can never race a checkout: a context is
//!   either dispatched or reaped, never both.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::oneshot;

use crate::config::SandboxConfig;
use crate::fetch::Fetcher;
use crate::host::SandboxHost;
use crate::paths;
use crate::worker::{self, Deps, Inline, Job, Msg, PoolLink, WorkerSpec};
use crate::{RunOptions, RunResult};

type PoolKey = (String, String);

/// The key of one [`Sandbox::run_source`] call's pool. NUL can't be in a
/// file's relpath, so it never meets a real pool.
fn one_shot_key(site: &str, id: u64) -> PoolKey {
    (site.to_owned(), format!("\0run_source:{id}"))
}

/// Whether the pool is a [`Sandbox::run_source`] call's: forgotten as soon
/// as its context is gone.
fn is_one_shot(key: &PoolKey) -> bool {
    key.1.starts_with('\0')
}

struct IdleWorker {
    id: u64,
    tx: Sender<Msg>,
    since: Instant,
}

struct Pool {
    id: u64,
    /// Last-seen source mtime; `None` forces a reload check.
    mtime: Option<SystemTime>,
    deps: Deps,
    generation: u64,
    /// Oldest first (pushed as contexts go idle); dispatch takes the newest.
    idle: Vec<IdleWorker>,
    /// Contexts of this pool alive (idle + busy).
    live: usize,
    waiters: VecDeque<oneshot::Sender<()>>,
}

struct LiveWorker {
    key: PoolKey,
    pool_id: u64,
    generation: u64,
    inflight: Arc<AtomicUsize>,
}

#[derive(Default)]
struct State {
    pools: HashMap<PoolKey, Pool>,
    workers: HashMap<u64, LiveWorker>,
    /// Calls waiting for room under the global cap.
    global_waiters: VecDeque<oneshot::Sender<()>>,
}

pub(crate) struct Inner {
    cfg: Arc<SandboxConfig>,
    host: Arc<dyn SandboxHost>,
    fetcher: Arc<Fetcher>,
    state: Mutex<State>,
    ids: AtomicU64,
    me: Weak<Inner>,
    reaper: Arc<Reaper>,
}

/// Wakes the reaper thread. It sleeps until the oldest idle context's expiry,
/// or indefinitely when nothing is idle; only then does a newly idle context
/// need to wake it (any other newly idle context expires later than the one
/// it is already waiting for).
#[derive(Default)]
struct Reaper {
    state: Mutex<ReaperState>,
    cv: Condvar,
}

#[derive(Default)]
struct ReaperState {
    stop: bool,
    /// A context went idle since the reaper's last scan.
    kicked: bool,
    /// The reaper is waiting with no deadline.
    parked: bool,
}

impl Reaper {
    fn lock(&self) -> MutexGuard<'_, ReaperState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kick(&self) {
        let mut r = self.lock();
        r.kicked = true;
        if r.parked {
            self.cv.notify_one();
        }
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.cv.notify_one();
    }

    /// The reaper thread: scan, then sleep until the next expiry (no sooner
    /// than `granularity` from now, so expiries close together are reaped in
    /// one pass), until the sandbox is dropped.
    fn run(&self, inner: Weak<Inner>, ttl: Duration) {
        let granularity = (ttl / 8).min(Duration::from_secs(1));
        loop {
            self.lock().kicked = false;
            let Some(next) = inner.upgrade().map(|i| i.reap_idle(ttl)) else {
                return;
            };
            let mut r = self.lock();
            match next {
                _ if r.stop => return,
                None if r.kicked => continue,
                None => {
                    r.parked = true;
                    let mut r = self
                        .cv
                        .wait_while(r, |r| !r.stop && !r.kicked)
                        .unwrap_or_else(|e| e.into_inner());
                    r.parked = false;
                }
                Some(due) => {
                    let wait = due
                        .max(Instant::now() + granularity)
                        .saturating_duration_since(Instant::now());
                    drop(
                        self.cv
                            .wait_timeout_while(r, wait, |r| !r.stop)
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
            }
        }
    }
}

/// A handler's pool, for tests (`__poolSnapshot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSnapshot {
    pub idle: usize,
    pub live: usize,
    /// Idle contexts with async work still in flight. Must always be 0.
    pub idle_inflight: usize,
}

/// All pools together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxStats {
    pub pools: usize,
    pub live: usize,
    pub idle: usize,
}

/// The sandbox. Cheap to clone; all clones share one pool.
#[derive(Clone)]
pub struct Sandbox {
    inner: Arc<Inner>,
}

fn wake_one(q: &mut VecDeque<oneshot::Sender<()>>) {
    while let Some(w) = q.pop_front() {
        if w.send(()).is_ok() {
            return;
        }
    }
}

fn wake_all(q: &mut VecDeque<oneshot::Sender<()>>) {
    for w in q.drain(..) {
        let _ = w.send(());
    }
}

impl State {
    /// Forget a worker; frees its slots. Idempotent.
    fn release(&mut self, worker: u64) {
        let Some(w) = self.workers.remove(&worker) else {
            return;
        };
        if let Some(pool) = self.pools.get_mut(&w.key)
            && pool.id == w.pool_id
        {
            pool.live -= 1;
            pool.idle.retain(|i| i.id != worker);
            wake_one(&mut pool.waiters);
            if is_one_shot(&w.key) && pool.live == 0 {
                self.pools.remove(&w.key);
            }
        }
        wake_one(&mut self.global_waiters);
    }

    /// Shut down every idle context of a pool.
    fn flush_idle(&mut self, key: &PoolKey) {
        let Some(pool) = self.pools.get_mut(key) else {
            return;
        };
        let idle = std::mem::take(&mut pool.idle);
        for w in idle {
            let _ = w.tx.send(Msg::Shutdown);
            self.release(w.id);
        }
    }

    /// Shut down the least recently used idle context anywhere.
    fn evict_lru(&mut self) -> bool {
        let victim = self
            .pools
            .values()
            .flat_map(|p| p.idle.iter())
            .min_by_key(|w| w.since)
            .map(|w| w.id);
        let Some(id) = victim else { return false };
        let Some(key) = self.workers.get(&id).map(|w| w.key.clone()) else {
            return false;
        };
        if let Some(pool) = self.pools.get_mut(&key)
            && let Some(pos) = pool.idle.iter().position(|w| w.id == id)
        {
            let w = pool.idle.remove(pos); // keep `idle` oldest-first
            let _ = w.tx.send(Msg::Shutdown);
        }
        self.release(id);
        true
    }
}

impl PoolLink for Inner {
    fn loaded(&self, worker: u64, deps: Deps) {
        let mut st = self.lock();
        let Some(w) = st.workers.get(&worker) else {
            return;
        };
        let (key, pool_id, generation) = (w.key.clone(), w.pool_id, w.generation);
        if let Some(pool) = st.pools.get_mut(&key)
            && pool.id == pool_id
            && pool.generation == generation
        {
            pool.deps = deps;
        }
    }

    fn idle(&self, worker: u64, tx: Sender<Msg>) -> bool {
        let mut st = self.lock();
        let Some(w) = st.workers.get(&worker) else {
            return false;
        };
        let (key, pool_id, generation) = (w.key.clone(), w.pool_id, w.generation);
        let current = st
            .pools
            .get(&key)
            .is_some_and(|p| p.id == pool_id && p.generation == generation);
        if !current {
            st.release(worker);
            return false;
        }
        if let Some(pool) = st.pools.get_mut(&key) {
            pool.idle.push(IdleWorker {
                id: worker,
                tx,
                since: Instant::now(),
            });
            wake_one(&mut pool.waiters);
        }
        wake_one(&mut st.global_waiters); // an idle context is evictable
        drop(st);
        if self.cfg.idle_ttl.is_some() {
            self.reaper.kick();
        }
        true
    }

    fn retired(&self, worker: u64) {
        self.lock().release(worker);
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding this lock; recover rather than cascade.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shut down every context idle for `ttl` or longer, and forget the pools
    /// that leaves empty. Returns when the next idle context expires.
    fn reap_idle(&self, ttl: Duration) -> Option<Instant> {
        let now = Instant::now();
        let mut st = self.lock();
        let mut expired = Vec::new();
        let mut next: Option<Instant> = None;
        for (key, pool) in st.pools.iter_mut() {
            // `idle` is oldest first, so the expired ones are a prefix.
            let keep_from = pool
                .idle
                .iter()
                .position(|w| w.since + ttl > now)
                .unwrap_or(pool.idle.len());
            if keep_from > 0 {
                expired.push((
                    key.clone(),
                    pool.idle.drain(..keep_from).collect::<Vec<_>>(),
                ));
            }
            if let Some(w) = pool.idle.first() {
                let due = w.since + ttl;
                next = Some(next.map_or(due, |n| n.min(due)));
            }
        }
        for (key, workers) in expired {
            for w in workers {
                let _ = w.tx.send(Msg::Shutdown);
                st.release(w.id);
            }
            // Nothing of the handler is left; the next call starts afresh.
            if st
                .pools
                .get(&key)
                .is_some_and(|p| p.live == 0 && p.waiters.is_empty())
            {
                st.pools.remove(&key);
            }
        }
        next
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.reaper.stop();
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for pool in st.pools.values_mut() {
            for w in pool.idle.drain(..) {
                let _ = w.tx.send(Msg::Shutdown);
            }
        }
    }
}

enum Acquire {
    Dispatched,
    Spawn(WorkerSpec),
    Wait(oneshot::Receiver<()>),
}

impl Sandbox {
    pub fn new(cfg: SandboxConfig, host: Arc<dyn SandboxHost>) -> Self {
        let fetcher = Arc::new(Fetcher::new(&cfg));
        let reaper = Arc::new(Reaper::default());
        let ttl = cfg.idle_ttl;
        let inner = Arc::new_cyclic(|me| Inner {
            cfg: Arc::new(cfg),
            host,
            fetcher,
            state: Mutex::new(State::default()),
            ids: AtomicU64::new(1),
            me: me.clone(),
            reaper: reaper.clone(),
        });
        if let Some(ttl) = ttl {
            let weak = Arc::downgrade(&inner);
            // Without the thread idle contexts just never expire (as before).
            let _ = std::thread::Builder::new()
                .name("sp-sandbox-reaper".to_owned())
                .spawn(move || reaper.run(weak, ttl));
        }
        Self { inner }
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.inner.cfg
    }

    /// Execute the default export of `<site_dir>/<relpath>` with `input_json`
    /// (JSON text) as its `req`, under `opts.deadline` (counted from when a
    /// context starts the call, as before). Never blocks the calling runtime:
    /// the call runs on the context's worker thread.
    pub async fn run_module(
        &self,
        site: &str,
        relpath: &str,
        input_json: &str,
        opts: RunOptions,
    ) -> RunResult {
        let inner = &self.inner;
        let root = paths::site_root(&inner.host.site_dir(site));
        let Some(abs) = paths::resolve_script(&root, relpath) else {
            return RunResult::Error("path not allowed".to_owned());
        };
        let mtime = match std::fs::metadata(&abs) {
            Ok(m) if m.is_file() => m.modified().ok(),
            _ => return RunResult::NotFound,
        };
        let key: PoolKey = (site.to_owned(), relpath.to_owned());

        // Source or an imported module changed on disk -> new generation.
        let deps = {
            let mut st = inner.lock();
            let ids = &inner.ids;
            let pool = st
                .pools
                .entry(key.clone())
                .or_insert_with(|| new_pool(ids, mtime));
            (pool.id, pool.mtime, pool.deps.clone())
        };
        let (pool_id, seen_mtime, deps) = deps;
        let changed = seen_mtime != mtime || deps_changed(&deps);
        if changed {
            let mut st = inner.lock();
            if let Some(pool) = st.pools.get_mut(&key)
                && pool.id == pool_id
            {
                pool.mtime = mtime;
                pool.deps = Deps::default();
                pool.generation += 1;
                st.flush_idle(&key);
            }
        }

        let job = Some(Job {
            input: input_json.to_owned(),
            body: opts.body,
            user: opts.user.unwrap_or_default(),
            source: opts.source.unwrap_or_else(|| "server".to_owned()),
            deadline: opts.deadline,
            rt: tokio::runtime::Handle::try_current().ok(),
            reply: oneshot::channel().0,
        });

        self.dispatch(&key, mtime, &root, &abs, site, relpath, job, None)
            .await
    }

    /// Run `source`, a module whose default export is called like a server
    /// function's, in a context of its own: it is loaded from `source`
    /// (relative imports resolve from `name`, a site-relative path), never
    /// pooled or reused, and counts against `max_contexts_total` while it
    /// runs. Its `console` lines are returned, oldest first, as
    /// `(level, message)` instead of going to the host's logs; work it leaves
    /// running after the call is abandoned.
    pub async fn run_source(
        &self,
        site: &str,
        name: &str,
        source: &str,
        input_json: &str,
        opts: RunOptions,
    ) -> (RunResult, Vec<(String, String)>) {
        let inner = &self.inner;
        let root = paths::site_root(&inner.host.site_dir(site));
        if !root.is_dir() {
            return (RunResult::NotFound, Vec::new());
        }
        let id = inner.ids.fetch_add(1, Ordering::Relaxed);
        let key = one_shot_key(site, id);
        let logs = Arc::new(Mutex::new(Vec::new()));
        let inline = Inline {
            source: source.to_owned(),
            logs: logs.clone(),
        };
        let abs = root.join(name);
        let job = Job {
            input: input_json.to_owned(),
            body: opts.body,
            user: opts.user.unwrap_or_default(),
            source: opts.source.unwrap_or_else(|| name.to_owned()),
            deadline: opts.deadline,
            rt: tokio::runtime::Handle::try_current().ok(),
            reply: oneshot::channel().0,
        };
        let result = self
            .dispatch(&key, None, &root, &abs, site, name, Some(job), Some(inline))
            .await;
        {
            // Normally gone with its context; also when it never started.
            let mut st = inner.lock();
            if st.pools.get(&key).is_some_and(|p| p.live == 0) {
                st.pools.remove(&key);
            }
        }
        let logs = std::mem::take(&mut *logs.lock().unwrap_or_else(|e| e.into_inner()));
        (result, logs)
    }

    /// Hand `job` to a context of `key`'s pool, waiting for one if need be,
    /// and await its reply.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        key: &PoolKey,
        mtime: Option<SystemTime>,
        root: &std::path::Path,
        abs: &std::path::Path,
        site: &str,
        relpath: &str,
        mut job: Option<Job>,
        mut inline: Option<Inline>,
    ) -> RunResult {
        let inner = &self.inner;
        let (reply_tx, reply_rx) = oneshot::channel();
        if let Some(j) = job.as_mut() {
            j.reply = reply_tx;
        }
        loop {
            let step =
                self.try_acquire(key, mtime, root, abs, site, relpath, &mut job, &mut inline);
            match step {
                Acquire::Dispatched => break,
                Acquire::Spawn(spec) => {
                    let id = spec.id;
                    let Some(j) = job.take() else { break };
                    if let Err(failed) = worker::spawn(spec, j) {
                        let (j, msg) = *failed;
                        inner.retired(id);
                        let _ = j.reply.send(RunResult::Error(msg));
                    }
                    break;
                }
                Acquire::Wait(rx) => {
                    let _ = rx.await;
                }
            }
        }
        reply_rx
            .await
            .unwrap_or_else(|_| RunResult::Error("the sandbox worker failed".to_owned()))
    }

    /// One acquisition attempt, under the lock: dispatch to an idle context,
    /// reserve a slot for a new one, or queue to wait.
    #[allow(clippy::too_many_arguments)]
    fn try_acquire(
        &self,
        key: &PoolKey,
        mtime: Option<SystemTime>,
        root: &std::path::Path,
        abs: &std::path::Path,
        site: &str,
        relpath: &str,
        job: &mut Option<Job>,
        inline: &mut Option<Inline>,
    ) -> Acquire {
        let inner = &self.inner;
        let cfg = &inner.cfg;
        let mut st = inner.lock();
        let ids = &inner.ids;
        let pool = st
            .pools
            .entry(key.clone())
            .or_insert_with(|| new_pool(ids, mtime));

        // Reuse the most recently idle context (all idle ones are current: a
        // generation bump flushes the list).
        if let Some(w) = pool.idle.pop() {
            let Some(j) = job.take() else {
                return Acquire::Dispatched;
            };
            match w.tx.send(Msg::Run(j)) {
                Ok(()) => return Acquire::Dispatched,
                Err(std::sync::mpsc::SendError(Msg::Run(j))) => {
                    // Its thread is gone; forget it and retry.
                    *job = Some(j);
                    st.release(w.id);
                    return Acquire::Wait(ready());
                }
                Err(_) => return Acquire::Dispatched,
            }
        }

        if pool.live >= cfg.max_contexts_per_handler {
            let (tx, rx) = oneshot::channel();
            pool.waiters.push_back(tx);
            return Acquire::Wait(rx);
        }
        let (pool_id, generation) = (pool.id, pool.generation);
        if st.workers.len() >= cfg.max_contexts_total && !st.evict_lru() {
            let (tx, rx) = oneshot::channel();
            st.global_waiters.push_back(tx);
            return Acquire::Wait(rx);
        }

        let id = inner.ids.fetch_add(1, Ordering::Relaxed);
        let inflight = Arc::new(AtomicUsize::new(0));
        st.workers.insert(
            id,
            LiveWorker {
                key: key.clone(),
                pool_id,
                generation,
                inflight: inflight.clone(),
            },
        );
        if let Some(pool) = st.pools.get_mut(key) {
            pool.live += 1;
        }
        let link: Weak<dyn PoolLink> = inner.me.clone();
        Acquire::Spawn(WorkerSpec {
            id,
            site: site.to_owned(),
            relpath: relpath.to_owned(),
            abs: abs.to_path_buf(),
            root: root.to_path_buf(),
            cfg: cfg.clone(),
            host: inner.host.clone(),
            fetcher: inner.fetcher.clone(),
            inflight,
            pool: link,
            inline: inline.take(),
        })
    }

    /// Drop cached contexts for a changed/removed script: idle ones now, busy
    /// ones when their work drains. The next call reloads from disk.
    pub fn invalidate(&self, site: &str, relpath: &str) {
        let key: PoolKey = (site.to_owned(), relpath.to_owned());
        let mut st = self.inner.lock();
        let Some(pool) = st.pools.get_mut(&key) else {
            return;
        };
        pool.generation += 1;
        pool.mtime = None;
        st.flush_idle(&key);
    }

    /// Drop every pool of a site (site deletion). A later site with the same
    /// name starts from scratch.
    pub fn invalidate_site(&self, site: &str) {
        let mut st = self.inner.lock();
        let keys: Vec<PoolKey> = st
            .pools
            .keys()
            .filter(|(s, _)| s == site)
            .cloned()
            .collect();
        for key in keys {
            st.flush_idle(&key);
            if let Some(mut pool) = st.pools.remove(&key) {
                // Parked calls retry against a fresh pool.
                wake_all(&mut pool.waiters);
            }
        }
    }

    /// Test-only view of one handler's pool (`__poolSnapshot`).
    pub fn pool_snapshot(&self, site: &str, relpath: &str) -> Option<PoolSnapshot> {
        let st = self.inner.lock();
        let pool = st.pools.get(&(site.to_owned(), relpath.to_owned()))?;
        let idle_inflight = pool
            .idle
            .iter()
            .filter(|w| {
                st.workers
                    .get(&w.id)
                    .is_some_and(|lw| lw.inflight.load(Ordering::Relaxed) > 0)
            })
            .count();
        Some(PoolSnapshot {
            idle: pool.idle.len(),
            live: pool.live,
            idle_inflight,
        })
    }

    pub fn stats(&self) -> SandboxStats {
        let st = self.inner.lock();
        SandboxStats {
            pools: st.pools.len(),
            live: st.workers.len(),
            idle: st.pools.values().map(|p| p.idle.len()).sum(),
        }
    }
}

fn new_pool(ids: &AtomicU64, mtime: Option<SystemTime>) -> Pool {
    Pool {
        id: ids.fetch_add(1, Ordering::Relaxed),
        mtime,
        deps: Deps::default(),
        generation: 0,
        idle: Vec::new(),
        live: 0,
        waiters: VecDeque::new(),
    }
}

/// A receiver that is already signalled (retry at once).
fn ready() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(());
    rx
}

fn deps_changed(deps: &Deps) -> bool {
    let snapshot: Vec<(PathBuf, Option<SystemTime>)> = deps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(p, m)| (p.clone(), *m))
        .collect();
    snapshot.into_iter().any(|(path, seen)| {
        match std::fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(now) => seen != Some(now),
            Err(_) => true,
        }
    })
}
