//! The engine seam. Everything engine-specific (QuickJS via rquickjs today;
//! QuickJS-in-wasmtime could replace it) sits behind [`Engine`] and [`Session`].
//! The worker's event loop, timers, async host work, deadlines and the context
//! pool are engine-agnostic and only talk to these traits.
//!
//! An engine exposes the `__host_*` functions (names and argument conventions
//! are part of the sandbox contract; see [`HostCalls`]), evaluates the runtime,
//! prelude and the user's module, starts calls through the driver, runs pending
//! jobs and settles the promises of async host calls by [`OpId`].

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub(crate) mod quickjs;

/// Identifies one pending async host call (a fetch or a sleep) whose promise
/// the worker settles later.
pub(crate) type OpId = u64;

/// The host functions every engine installs on the global object. Called
/// synchronously from JS on the worker thread; must not panic.
pub(crate) trait HostCalls {
    /// `__host_kv_get(key)` -> string | null
    fn kv_get(&self, key: &str) -> Result<Option<String>, String>;
    /// `__host_kv_set(key, value, cls)`; `cls` is "" for none.
    fn kv_set(&self, key: &str, value: &str, class: &str) -> Result<(), String>;
    /// `__host_kv_set_class(key, cls)`
    fn kv_set_class(&self, key: &str, class: &str) -> Result<(), String>;
    /// `__host_kv_remove(key)`
    fn kv_remove(&self, key: &str) -> Result<(), String>;
    /// `__host_kv_keys()` -> JSON array text
    fn kv_keys(&self) -> Result<String, String>;
    /// `__host_log(level, message)`
    fn log(&self, level: &str, message: &str);
    /// `__host_crypto(json)` -> json
    fn crypto(&self, args_json: &str) -> String;
    /// `__host_random(n)` -> base64
    fn random(&self, n: f64) -> String;
    /// `__host_uuid()` -> string
    fn uuid(&self) -> String;
    /// `__host_fetch(json)` -> Promise<json>: start the request; the worker
    /// settles the op with the response JSON.
    fn start_fetch(&self, args_json: String) -> OpId;
    /// `__host_sleep(json)` -> Promise<"fired" | "cancelled">
    fn start_sleep(&self, args_json: &str) -> Result<OpId, String>;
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

/// Where the driver promise of the current call stands.
pub(crate) enum CallStatus {
    Pending,
    /// The JSON text the driver resolved to, or the error message.
    Done(Result<String, String>),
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
    /// Set `__input` / `__user` / `__env` and evaluate the driver.
    fn start_call(
        &mut self,
        driver: &str,
        input: &str,
        user: &str,
        env_json: &str,
    ) -> Result<(), String>;
    /// Run pending jobs (promise reactions) until the queue is empty.
    fn run_jobs(&mut self);
    fn call_status(&mut self) -> CallStatus;
    /// Resolve the promise of async host call `op` with `value`.
    fn settle(&mut self, op: OpId, value: &str);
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
