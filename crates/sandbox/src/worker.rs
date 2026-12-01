//! One context = one worker thread.
//!
//! The thread creates the engine context, owns it for its whole life, runs one
//! call at a time and destroys it on its way out. Everything that happens to
//! the context happens here, so "nothing is freed while a host callback can
//! still touch it" holds by construction: async host work (fetches) runs on the
//! caller's tokio runtime and only ever *sends a message* to this thread; timers
//! are a deadline-ordered list this loop waits on. When the thread exits, late
//! messages are simply undeliverable.
//!
//! The loop, per call: evaluate the driver, run jobs, and while the call is
//! pending wait for the next event (an async result, a due timer) with a
//! timeout at the call's deadline, so a handler stuck awaiting gets a timeout
//! result at the deadline (CPU-bound code is stopped by the interrupt handler).
//! After replying it keeps draining detached work (an un-awaited fetch, a
//! timer) for up to the deadline plus the late-job grace, and only then offers
//! the context back to the pool, which happens only with nothing in flight.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::RunResult;
use crate::config::SandboxConfig;
use crate::engine::{
    ActiveEngine, CallInput, CallStatus, Engine, FetchRequest, FetchResponse, HostCalls, Interrupt,
    Limits, OpId, Session, Settlement,
};
use crate::fetch::Fetcher;
use crate::host::{
    HostError, ListPage, ListQuery, ObjectInfo, PutOptions, SandboxHost, SqlOutcome, SqlStatement,
};
use crate::js;
use crate::paths;

/// Imported module path -> its mtime when loaded (`None`: stat failed).
pub(crate) type Deps = Arc<Mutex<HashMap<PathBuf, Option<SystemTime>>>>;

pub(crate) enum Msg {
    Run(Job),
    /// A fetch finished.
    FetchDone(OpId, Result<FetchResponse, String>),
    Shutdown,
}

pub(crate) struct Job {
    pub input: String,
    pub body: Option<Vec<u8>>,
    pub user: String,
    pub source: String,
    pub deadline: Duration,
    pub rt: Option<Handle>,
    pub reply: oneshot::Sender<RunResult>,
}

/// What a worker reports to its pool.
pub(crate) trait PoolLink: Send + Sync {
    /// The module loaded; `deps` is now the pool's dependency set.
    fn loaded(&self, worker: u64, deps: Deps);
    /// The context is healthy and fully idle. `false`: don't park, exit.
    fn idle(&self, worker: u64, tx: Sender<Msg>) -> bool;
    /// The context is gone (idempotent).
    fn retired(&self, worker: u64);
}

/// A one-shot context's captured `console` lines, `(level, message)`.
pub(crate) type LogSink = Arc<Mutex<Vec<(String, String)>>>;

/// Where a one-shot context's source comes from and its log lines go
/// ([`crate::Sandbox::run_source`]).
pub(crate) struct Inline {
    /// The module source, in place of reading `abs`.
    pub source: String,
    /// The call's `console` lines, `(level, message)`, in place of the
    /// host's log storage.
    pub logs: LogSink,
}

pub(crate) struct WorkerSpec {
    pub id: u64,
    pub site: String,
    pub relpath: String,
    pub abs: PathBuf,
    pub root: PathBuf,
    pub cfg: Arc<SandboxConfig>,
    pub host: Arc<dyn SandboxHost>,
    pub fetcher: Arc<Fetcher>,
    pub inflight: Arc<AtomicUsize>,
    pub pool: std::sync::Weak<dyn PoolLink>,
    /// A one-shot context: source from memory, logs captured, retired after
    /// its one call instead of offered back to the pool.
    pub inline: Option<Inline>,
}

/// Start a worker thread whose first job is `first`. On failure the job is
/// handed back so the caller can report the error.
pub(crate) fn spawn(spec: WorkerSpec, first: Job) -> Result<(), Box<(Job, String)>> {
    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let first = Arc::new(Mutex::new(Some(first)));
    let slot = first.clone();
    let stack = spec.cfg.worker_stack;
    let res = std::thread::Builder::new()
        .name("sp-sandbox".to_owned())
        .stack_size(stack)
        .spawn(move || {
            let job = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(job) = job {
                run(spec, job, tx, rx);
            }
        });
    match res {
        Ok(_) => Ok(()),
        Err(e) => match first.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(job) => Err(Box::new((
                job,
                format!("could not start a sandbox worker: {e}"),
            ))),
            None => Ok(()),
        },
    }
}

/// Reports `retired` however the thread ends (including a panic unwinding).
struct RetireOnDrop {
    pool: std::sync::Weak<dyn PoolLink>,
    id: u64,
}

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.pool.upgrade() {
            p.retired(self.id);
        }
    }
}

fn run(spec: WorkerSpec, first: Job, tx: Sender<Msg>, rx: Receiver<Msg>) {
    let _retire = RetireOnDrop {
        pool: spec.pool.clone(),
        id: spec.id,
    };
    let first = RefCell::new(Some(first));
    let interrupt = Arc::new(Interrupt::new());
    let host = Rc::new(WorkerHost::new(&spec, tx.clone()));
    let limits = Limits {
        memory: spec.cfg.memory_limit,
        stack: spec.cfg.max_stack,
        wasm_memory: spec.cfg.wasm_memory_limit.min(1 << 30),
    };
    let host_calls: Rc<dyn HostCalls> = host.clone();
    // A panic must not escape the thread with the pool slot still held (the
    // guard above releases it) or tear through the engine; contain it here.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ActiveEngine::with_session(limits, interrupt.clone(), host_calls, |session| {
            let Some(job) = first.borrow_mut().take() else {
                return;
            };
            let mut w = Worker {
                spec: &spec,
                session,
                host: &host,
                interrupt: &interrupt,
                rx: &rx,
                tx: &tx,
                shutdown: false,
            };
            w.serve(job);
        })
    }));
    host.abandon_all();
    let message = match outcome {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("could not create a sandbox context: {e}"),
        Err(_) => "the sandbox worker failed".to_owned(),
    };
    if let Some(job) = first.borrow_mut().take() {
        let _ = job.reply.send(RunResult::Error(message));
    }
}

struct Worker<'a> {
    spec: &'a WorkerSpec,
    session: &'a mut dyn Session,
    host: &'a WorkerHost,
    interrupt: &'a Interrupt,
    rx: &'a Receiver<Msg>,
    tx: &'a Sender<Msg>,
    shutdown: bool,
}

enum Wait {
    Progress,
    LimitReached,
}

impl Worker<'_> {
    fn serve(&mut self, mut job: Job) {
        // Build the context, bounded by the first call's budget (a module whose
        // top level never finishes can't hang the worker).
        self.interrupt.set_limit(Instant::now() + job.deadline);
        self.host
            .begin_call(Instant::now() + job.deadline, &job.source, job.rt.clone());
        let read = match &self.spec.inline {
            Some(inline) => Ok(inline.source.clone()),
            None => std::fs::read(&self.spec.abs).map(|b| String::from_utf8_lossy(&b).into_owned()),
        };
        let source = match read {
            Ok(s) => s,
            Err(e) => {
                let _ = job.reply.send(RunResult::Error(format!(
                    "could not read {}: {e}",
                    self.spec.relpath
                )));
                return;
            }
        };
        if let Err(msg) = self
            .session
            .load(js::RUNTIME, js::PRELUDE, &self.spec.relpath, &source)
        {
            let _ = job.reply.send(self.error_result(msg));
            return;
        }
        if let Some(p) = self.spec.pool.upgrade() {
            p.loaded(self.spec.id, self.host.deps.clone());
        }

        loop {
            let retire = self.run_call(job);
            // A one-shot context ends with its call: detached work is
            // abandoned, as for a retired context.
            if retire || self.spec.inline.is_some() || self.shutdown || !self.drain() {
                return;
            }
            let Some(pool) = self.spec.pool.upgrade() else {
                return;
            };
            if !pool.idle(self.spec.id, self.tx.clone()) {
                return;
            }
            drop(pool);
            job = loop {
                match self.rx.recv() {
                    Ok(Msg::Run(j)) => break j,
                    Ok(Msg::FetchDone(..)) => continue, // abandoned work; nothing is pending when idle
                    Ok(Msg::Shutdown) | Err(_) => return,
                }
            };
        }
    }

    fn error_result(&self, msg: String) -> RunResult {
        if self.interrupt.fired() {
            RunResult::Timeout(msg)
        } else {
            RunResult::Error(msg)
        }
    }

    /// Run one call to completion or its deadline. Returns whether the context
    /// must be retired.
    fn run_call(&mut self, job: Job) -> bool {
        let deadline = Instant::now() + job.deadline;
        self.host.begin_call(deadline, &job.source, job.rt);
        self.interrupt.reset_fired();
        self.interrupt.set_limit(deadline);
        let env = env_json(&self.spec.host.read_env(&self.spec.site));
        let call = CallInput {
            input: &job.input,
            body: job.body.as_deref(),
            user: &job.user,
            env_json: &env,
        };
        let outcome = match self.session.start_call(js::DRIVER, &call) {
            Err(msg) => self.error_result(msg),
            Ok(()) => loop {
                self.session.run_jobs();
                if let CallStatus::Done(r) = self.session.call_status() {
                    break match r {
                        Ok(reply) => RunResult::Ok(reply),
                        Err(msg) => self.error_result(msg),
                    };
                }
                if let Wait::LimitReached = self.wait(deadline) {
                    break RunResult::Timeout("deadline exceeded".to_owned());
                }
            },
        };
        let retire = self.interrupt.fired()
            || matches!(&outcome, RunResult::Timeout(_))
            || matches!(&outcome, RunResult::Error(m) if m == "out of memory");
        let _ = job.reply.send(outcome);
        retire
    }

    /// After the reply: let detached work finish, up to the deadline plus the
    /// late-job grace. `true` if the context ended healthy with nothing pending.
    fn drain(&mut self) -> bool {
        let limit = self.host.run_deadline.get() + self.spec.cfg.late_job_grace;
        self.interrupt.set_limit(limit);
        self.host.code_limit.set(limit);
        loop {
            self.session.run_jobs();
            if self.interrupt.fired() {
                return false;
            }
            if !self.host.has_pending() {
                return true;
            }
            if let Wait::LimitReached = self.wait(limit) {
                return false; // abandoned work: never reuse this context
            }
        }
    }

    /// Deliver the next event to the session, waiting for one until `limit`.
    fn wait(&mut self, limit: Instant) -> Wait {
        if let Some((op, outcome)) = self.host.pop_ready() {
            self.session.settle(op, Settlement::Sleep(outcome));
            return Wait::Progress;
        }
        let now = Instant::now();
        if let Some((op, outcome)) = self.host.pop_due_timer(now) {
            self.session.settle(op, Settlement::Sleep(outcome));
            return Wait::Progress;
        }
        if now >= limit {
            return Wait::LimitReached;
        }
        let wake = self.host.next_timer_due().map_or(limit, |t| t.min(limit));
        match self.rx.recv_timeout(wake.saturating_duration_since(now)) {
            Ok(Msg::FetchDone(op, outcome)) => {
                if self.host.finish_fetch(op) {
                    self.session.settle(op, Settlement::Fetch(outcome));
                }
            }
            Ok(Msg::Run(j)) => {
                // The pool never dispatches to a busy context.
                let _ = j
                    .reply
                    .send(RunResult::Error("sandbox context busy".to_owned()));
            }
            Ok(Msg::Shutdown) => self.shutdown = true,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        }
        Wait::Progress
    }
}

/// The site's variables as the JSON object `ctx.env` is built from (a key
/// given twice keeps its last value).
fn env_json(pairs: &[(String, String)]) -> String {
    let map: serde_json::Map<String, serde_json::Value> = pairs
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::from(v.as_str())))
        .collect();
    serde_json::Value::Object(map).to_string()
}

struct Timer {
    due: Instant,
    outcome: &'static str,
    js_id: u64,
}

#[derive(Default)]
struct Pending {
    /// JS sleep id (f64 bits) -> op
    sleeps: HashMap<u64, OpId>,
    timers: HashMap<OpId, Timer>,
    fetches: HashMap<OpId, Option<tokio::task::AbortHandle>>,
    /// sleeps cancelled by `__host_clear_sleep`, to settle from the loop
    ready: VecDeque<(OpId, &'static str)>,
}

/// Log lines one call may write. Each line is a SQLite commit, so a logging
/// loop is cut off here:
/// the call goes on, one warning says the limit was hit, and its further lines
/// are dropped. (Message length is capped by the host's log storage.)
const MAX_LOG_LINES_PER_CALL: usize = 500;

/// The worker's side of the host functions.
struct WorkerHost {
    site: String,
    root: PathBuf,
    host: Arc<dyn SandboxHost>,
    fetcher: Arc<Fetcher>,
    tx: Sender<Msg>,
    rt: RefCell<Option<Handle>>,
    source: RefCell<String>,
    /// Log lines this call has written ([`MAX_LOG_LINES_PER_CALL`]).
    logged: Cell<usize>,
    run_deadline: Cell<Instant>,
    /// When site code is stopped: the call's deadline, then (for detached
    /// work after the reply) the drain's limit. SQL statements stop there too.
    code_limit: Cell<Instant>,
    next_op: Cell<OpId>,
    pending: RefCell<Pending>,
    deps: Deps,
    inflight: Arc<AtomicUsize>,
    /// Where a one-shot context's log lines go instead of the host.
    log_sink: Option<LogSink>,
}

impl WorkerHost {
    fn new(spec: &WorkerSpec, tx: Sender<Msg>) -> Self {
        Self {
            site: spec.site.clone(),
            root: spec.root.clone(),
            host: spec.host.clone(),
            fetcher: spec.fetcher.clone(),
            tx,
            rt: RefCell::new(None),
            source: RefCell::new(String::new()),
            logged: Cell::new(0),
            run_deadline: Cell::new(Instant::now()),
            code_limit: Cell::new(Instant::now()),
            next_op: Cell::new(1),
            pending: RefCell::new(Pending::default()),
            deps: Deps::default(),
            inflight: spec.inflight.clone(),
            log_sink: spec.inline.as_ref().map(|i| i.logs.clone()),
        }
    }

    fn begin_call(&self, deadline: Instant, source: &str, rt: Option<Handle>) {
        self.run_deadline.set(deadline);
        self.code_limit.set(deadline);
        *self.source.borrow_mut() = source.to_owned();
        self.logged.set(0);
        if rt.is_some() {
            *self.rt.borrow_mut() = rt;
        }
    }

    fn op(&self) -> OpId {
        let id = self.next_op.get();
        self.next_op.set(id + 1);
        id
    }

    fn sync_inflight(&self, p: &Pending) {
        self.inflight.store(
            p.timers.len() + p.fetches.len() + p.ready.len(),
            Ordering::Relaxed,
        );
    }

    fn has_pending(&self) -> bool {
        let p = self.pending.borrow();
        !(p.timers.is_empty() && p.fetches.is_empty() && p.ready.is_empty())
    }

    fn pop_ready(&self) -> Option<(OpId, &'static str)> {
        let mut p = self.pending.borrow_mut();
        let r = p.ready.pop_front();
        self.sync_inflight(&p);
        r
    }

    fn next_timer_due(&self) -> Option<Instant> {
        self.pending.borrow().timers.values().map(|t| t.due).min()
    }

    fn pop_due_timer(&self, now: Instant) -> Option<(OpId, &'static str)> {
        let mut p = self.pending.borrow_mut();
        let (&op, _) = p
            .timers
            .iter()
            .filter(|(_, t)| t.due <= now)
            .min_by_key(|(op, t)| (t.due, **op))?;
        let t = p.timers.remove(&op)?;
        if p.sleeps.get(&t.js_id) == Some(&op) {
            p.sleeps.remove(&t.js_id);
        }
        self.sync_inflight(&p);
        Some((op, t.outcome))
    }

    fn finish_fetch(&self, op: OpId) -> bool {
        let mut p = self.pending.borrow_mut();
        let found = p.fetches.remove(&op).is_some();
        self.sync_inflight(&p);
        found
    }

    /// A `ctx.files` call may start only before the call's deadline (as SQL
    /// stops there); one that has started runs to the end, bounded by the
    /// per-call size cap.
    fn before_files_call(&self) -> Result<(), HostError> {
        if Instant::now() >= self.code_limit.get() {
            return Err(HostError::other("ctx.files call after the call's deadline"));
        }
        Ok(())
    }

    /// Drop all pending work (the context is going away).
    fn abandon_all(&self) {
        let mut p = self.pending.borrow_mut();
        for h in p.fetches.drain().filter_map(|(_, h)| h) {
            h.abort();
        }
        p.timers.clear();
        p.sleeps.clear();
        p.ready.clear();
        self.sync_inflight(&p);
    }
}

impl Drop for WorkerHost {
    fn drop(&mut self) {
        self.abandon_all();
    }
}

impl HostCalls for WorkerHost {
    fn kv_get(&self, key: &str) -> Result<Option<String>, String> {
        self.host.kv_get(&self.site, key).map_err(|e| e.message)
    }

    fn kv_set(&self, key: &str, value: &str, class: &str) -> Result<(), String> {
        let class = (!class.is_empty()).then_some(class);
        self.host
            .kv_set(&self.site, key, value, class)
            .map_err(|e| e.message)
    }

    fn kv_set_class(&self, key: &str, class: &str) -> Result<(), String> {
        self.host
            .kv_set_class(&self.site, key, class)
            .map_err(|e| e.message)
    }

    fn kv_remove(&self, key: &str) -> Result<(), String> {
        self.host.kv_remove(&self.site, key).map_err(|e| e.message)
    }

    fn kv_keys(&self) -> Result<Vec<String>, String> {
        self.host.kv_keys(&self.site).map_err(|e| e.message)
    }

    fn sql_run(&self, statements: &[SqlStatement]) -> Result<Vec<SqlOutcome>, String> {
        self.host
            .sql_run(&self.site, statements, self.code_limit.get())
            .map_err(|e| e.message)
    }

    fn sql_exec(&self, script: &str) -> Result<(), String> {
        self.host
            .sql_exec(&self.site, script, self.code_limit.get())
            .map_err(|e| e.message)
    }

    fn files_put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError> {
        self.before_files_call()?;
        self.host.files_put(&self.site, key, bytes, opts)
    }

    fn files_get(
        &self,
        key: &str,
        offset: u64,
        len: Option<u64>,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, HostError> {
        self.before_files_call()?;
        self.host.files_get(&self.site, key, offset, len)
    }

    fn files_head(&self, key: &str) -> Result<Option<ObjectInfo>, HostError> {
        self.before_files_call()?;
        self.host.files_head(&self.site, key)
    }

    fn files_delete(&self, key: &str) -> Result<bool, HostError> {
        self.before_files_call()?;
        self.host.files_delete(&self.site, key)
    }

    fn files_list(&self, q: &ListQuery) -> Result<ListPage, HostError> {
        self.before_files_call()?;
        self.host.files_list(&self.site, q)
    }

    fn files_copy(&self, from: &str, to: &str, opts: &PutOptions) -> Result<ObjectInfo, HostError> {
        self.before_files_call()?;
        self.host.files_copy(&self.site, from, to, opts)
    }

    fn files_set_public(&self, key: &str, public: bool) -> Result<(), HostError> {
        self.before_files_call()?;
        self.host.files_set_public(&self.site, key, public)
    }

    fn log(&self, level: &str, message: &str) {
        let n = self.logged.get();
        if n > MAX_LOG_LINES_PER_CALL {
            return;
        }
        self.logged.set(n + 1);
        let limit_note;
        let (level, message) = if n == MAX_LOG_LINES_PER_CALL {
            limit_note = format!(
                "log limit reached ({MAX_LOG_LINES_PER_CALL} lines per call); further lines from this call are dropped"
            );
            ("warn", limit_note.as_str())
        } else {
            (level, message)
        };
        if let Some(sink) = &self.log_sink {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((level.to_owned(), message.to_owned()));
            return;
        }
        let source = self.source.borrow();
        self.host.append_log(&self.site, &source, level, message);
    }

    fn start_fetch(&self, req: FetchRequest) -> OpId {
        let op = self.op();
        let tx = self.tx.clone();
        let fetcher = self.fetcher.clone();
        let task = async move {
            let out = fetcher.fetch(req).await;
            let _ = tx.send(Msg::FetchDone(op, out));
        };
        match self.rt.borrow().as_ref() {
            Some(rt) => {
                let h = rt.spawn(task).abort_handle();
                let mut p = self.pending.borrow_mut();
                p.fetches.insert(op, Some(h));
                self.sync_inflight(&p);
            }
            None => {
                // run_module was polled outside a tokio runtime.
                let _ = self.tx.send(Msg::FetchDone(
                    op,
                    Err("no async runtime for fetch".to_owned()),
                ));
                let mut p = self.pending.borrow_mut();
                p.fetches.insert(op, None);
                self.sync_inflight(&p);
            }
        }
        op
    }

    fn start_sleep(&self, id: f64, ms: f64) -> OpId {
        let js_id = id.to_bits();
        let ms = ms.max(0.0);
        let now = Instant::now();
        let until = self.run_deadline.get().saturating_duration_since(now);
        let until_ms = until.as_secs_f64() * 1000.0;
        // Every sleep is capped at the call's deadline and reports "cancelled"
        // when cut short, so a forgotten setInterval can't hold a context.
        let wait = if ms.is_nan() {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(ms.min(until_ms) / 1000.0)
        };
        let outcome = if ms <= until_ms { "fired" } else { "cancelled" };
        let op = self.op();
        let mut p = self.pending.borrow_mut();
        p.timers.insert(
            op,
            Timer {
                due: now + wait,
                outcome,
                js_id,
            },
        );
        p.sleeps.insert(js_id, op);
        self.sync_inflight(&p);
        op
    }

    fn clear_sleep(&self, id: f64) {
        let mut p = self.pending.borrow_mut();
        if let Some(op) = p.sleeps.remove(&id.to_bits())
            && p.timers.remove(&op).is_some()
        {
            p.ready.push_back((op, "cancelled"));
        }
        self.sync_inflight(&p);
    }

    fn resolve_module(&self, base: &str, requested: &str) -> Result<String, String> {
        paths::resolve_import(&self.root, base, requested)
    }

    fn load_module(&self, name: &str) -> Result<String, String> {
        let path = paths::resolve_script(&self.root, name)
            .ok_or_else(|| format!("module path not allowed: {name}"))?;
        let bytes = std::fs::read(&path).map_err(|e| {
            let why = match e.kind() {
                std::io::ErrorKind::NotFound => "no such file",
                _ => "it could not be read",
            };
            format!("could not load module {name}: {why}")
        })?;
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        self.deps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, mtime);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}
