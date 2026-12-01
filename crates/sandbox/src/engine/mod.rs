//! The engine seam. Everything engine-specific (QuickJS via rquickjs today;
//! QuickJS-in-wasmtime could replace it) sits behind [`Engine`] and [`Session`].
//! The worker's event loop, timers, async host work, deadlines and the context
//! pool are engine-agnostic and only talk to these traits.
//!
//! An engine exposes the `__host_*` functions the runtime, the prelude and the
//! bundler's `node:crypto` shim call (see [`HostCalls`] and
//! `docs/host-calls.md`), evaluates the runtime, prelude and the user's
//! module, starts calls through the driver, runs pending jobs and settles the
//! promises of async host calls by [`OpId`].
//!
//! Every host call is expressible as bytes in, bytes out: arguments and
//! results are strings, numbers, byte arrays and small records of those
//! ([`FetchRequest`], [`FetchResponse`]), never engine values, so an engine
//! behind a stronger boundary (QuickJS under wasmtime) can marshal them as
//! bytes.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub(crate) mod quickjs;

pub(crate) use crate::fetch::{FetchRequest, FetchResponse};
pub(crate) use crate::host::{
    HostError, ListPage, ListQuery, ObjectInfo, PutOptions, SqlOutcome, SqlStatement,
};

/// Identifies one pending async host call (a fetch or a sleep) whose promise
/// the worker settles later.
pub(crate) type OpId = u64;

/// The host functions that need the worker's state, which every engine
/// installs on the global object. Called synchronously from JS on the worker
/// thread; must not panic. (The stateless ones, crypto, keys and text, call
/// `crate::crypto`, `crate::keys` and `crate::text` directly.)
pub(crate) trait HostCalls {
    /// `__host_kv_get(key)` -> string | null
    fn kv_get(&self, key: &str) -> Result<Option<String>, String>;
    /// `__host_kv_set(key, value, cls)`; `cls` is "" for none.
    fn kv_set(&self, key: &str, value: &str, class: &str) -> Result<(), String>;
    /// `__host_kv_set_class(key, cls)`
    fn kv_set_class(&self, key: &str, class: &str) -> Result<(), String>;
    /// `__host_kv_remove(key)`
    fn kv_remove(&self, key: &str) -> Result<(), String>;
    /// `__host_kv_keys()` -> string[]
    fn kv_keys(&self) -> Result<Vec<String>, String>;
    /// `__host_sql(statements)` -> one result record per statement.
    fn sql_run(&self, statements: &[SqlStatement]) -> Result<Vec<SqlOutcome>, String>;
    /// `__host_sql_exec(script)`
    fn sql_exec(&self, script: &str) -> Result<(), String>;
    /// `__host_log(level, message)`
    fn log(&self, level: &str, message: &str);
    /// `__host_files_put(key, bytes, options)` -> info record
    fn files_put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        opts: &PutOptions,
    ) -> Result<ObjectInfo, HostError>;
    /// `__host_files_get(key, offset, length)` -> `{ info, bytes }` | null
    fn files_get(
        &self,
        key: &str,
        offset: u64,
        len: Option<u64>,
    ) -> Result<Option<(ObjectInfo, Vec<u8>)>, HostError>;
    /// `__host_files_head(key)` -> info record | null
    fn files_head(&self, key: &str) -> Result<Option<ObjectInfo>, HostError>;
    /// `__host_files_delete(key)` -> boolean
    fn files_delete(&self, key: &str) -> Result<bool, HostError>;
    /// `__host_files_list(prefix, delimiter, after, limit)` -> `{ objects, prefixes, next }`
    fn files_list(&self, q: &ListQuery) -> Result<ListPage, HostError>;
    /// `__host_files_copy(from, to, options)` -> info record
    fn files_copy(&self, from: &str, to: &str, opts: &PutOptions) -> Result<ObjectInfo, HostError>;
    /// `__host_files_set_public(key, public)`
    fn files_set_public(&self, key: &str, public: bool) -> Result<(), HostError>;
    /// `__host_fetch(request)` -> Promise<response>: start the request; the
    /// worker settles the op with [`Settlement::Fetch`].
    fn start_fetch(&self, req: FetchRequest) -> OpId;
    /// `__host_sleep(id, ms)` -> Promise<"fired" | "cancelled">; the worker
    /// settles the op with [`Settlement::Sleep`].
    fn start_sleep(&self, id: f64, ms: f64) -> OpId;
    /// `__host_clear_sleep(id)`
    fn clear_sleep(&self, id: f64);
    /// Module normaliser: site-relative name or the exact error message.
    fn resolve_module(&self, base: &str, requested: &str) -> Result<String, String>;
    /// Module loader: source text or the exact error message.
    fn load_module(&self, name: &str) -> Result<String, String>;
}

/// Per-context resource limits.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub memory: usize,
    pub stack: usize,
    /// WebAssembly memory, tables and code ([`crate::wasm::Limits::memory`]).
    pub wasm_memory: usize,
}

/// The wall-clock limit the engine's interrupt handler enforces, shared with
/// the worker loop (which moves it per call and for late jobs).
pub(crate) struct Interrupt {
    base: Instant,
    limit_ns: AtomicU64,
    fired: AtomicBool,
}

impl Interrupt {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            limit_ns: AtomicU64::new(u64::MAX),
            fired: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_limit(&self, at: Instant) {
        let ns = at.saturating_duration_since(self.base).as_nanos();
        self.limit_ns
            .store(u64::try_from(ns).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Called by the engine while it executes code.
    pub(crate) fn should_interrupt(&self) -> bool {
        let now = u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if now >= self.limit_ns.load(Ordering::Relaxed) {
            self.fired.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Whether the handler has stopped code since the last reset.
    pub(crate) fn fired(&self) -> bool {
        self.fired.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_fired(&self) {
        self.fired.store(false, Ordering::Relaxed);
    }
}

/// How an async host call ended.
pub(crate) enum Settlement {
    /// A sleep: "fired", or "cancelled" (cleared, or cut off at the deadline).
    Sleep(&'static str),
    /// A fetch: the response, or why it failed (the promise rejects).
    Fetch(Result<FetchResponse, String>),
}

/// Where the driver promise of the current call stands.
pub(crate) enum CallStatus {
    Pending,
    /// What the driver resolved to, or the error message.
    Done(Result<crate::Reply, String>),
}

/// A live engine context, entered for the worker's whole lifetime.
pub(crate) trait Session {
    /// Evaluate the runtime and prelude, then load the user's module (named
    /// `entry_name`, the site-relative path) and pin its default export as
    /// `__handler`. The error is the message the call reports.
    fn load(
        &mut self,
        runtime: &str,
        prelude: &str,
        entry_name: &str,
        entry_source: &str,
    ) -> Result<(), String>;
    /// Set the call's globals (`__input`, `__body`, `__user`, `__env`) and
    /// evaluate the driver.
    fn start_call(&mut self, driver: &str, call: &CallInput<'_>) -> Result<(), String>;
    /// Run pending jobs (promise reactions) until the queue is empty.
    fn run_jobs(&mut self);
    fn call_status(&mut self) -> CallStatus;
    /// Settle the promise of async host call `op`.
    fn settle(&mut self, op: OpId, outcome: Settlement);
}

/// What one call hands the driver.
pub(crate) struct CallInput<'a> {
    /// JSON text of the handler's first argument.
    pub input: &'a str,
    /// The request body (`/__fn`), which the driver exposes on the input.
    pub body: Option<&'a [u8]>,
    /// The verified caller id, or "" for none.
    pub user: &'a str,
    /// JSON text of `ctx.env`.
    pub env_json: &'a str,
}

pub(crate) trait Engine {
    /// Create a context on the current thread, run `f` with it, then tear it
    /// down (every engine value the session holds is released before the
    /// context and runtime are freed). `Err` if the context could not be created.
    fn with_session<R>(
        limits: Limits,
        interrupt: Arc<Interrupt>,
        host: Rc<dyn HostCalls>,
        f: impl FnOnce(&mut dyn Session) -> R,
    ) -> Result<R, String>;
}

/// The engine in use.
pub(crate) type ActiveEngine = quickjs::QuickJs;
