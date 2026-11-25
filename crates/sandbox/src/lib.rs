//! The sandbox that runs untrusted site code (server functions and cron jobs)
//! in QuickJS: the Rust port of src/sandbox.ts.
//!
//! The public surface is [`Sandbox`] (`run_module`, `invalidate`,
//! `invalidate_site`, `pool_snapshot`), the [`SandboxHost`] trait the server
//! implements, [`SandboxConfig`], [`fn_relpath`] for mapping `/__fn` paths, and
//! the [`ssrf`] rules. The JS engine is an implementation detail behind an
//! internal seam (`engine`), so QuickJS-in-wasmtime could replace rquickjs
//! without changing this API.
//!
//! Threading: every context is owned by its own worker thread for its whole
//! life (QuickJS runtimes are single-threaded and `!Send`). Calls are handed to
//! the thread over a channel and answered over a oneshot, so CPU-bound handler
//! code never blocks the caller's async runtime, other handlers or other
//! sites. See `pool.rs` and `worker.rs`.

mod config;
mod crypto;
mod engine;
mod fetch;
mod host;
mod js;
mod paths;
mod pool;
pub mod ssrf;
mod text;
mod worker;

use std::time::Duration;

pub use config::{DnsResolver, SandboxConfig, SystemDns};
pub use host::{HostError, HostErrorKind, LogLine, MemoryHost, SandboxHost};
pub use paths::{FnPathError, fn_relpath};
pub use pool::{PoolSnapshot, Sandbox, SandboxStats};

/// Per-call options (`runModule`'s `opts`).
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Wall-clock budget for the call, from when a context starts it.
    pub deadline: Duration,
    /// The log `source` (e.g. "server/x.js"); defaults to "server".
    pub source: Option<String>,
    /// The verified caller id for `ctx.user`; `None` for cron / no caller.
    pub user: Option<String>,
}

impl RunOptions {
    pub fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            source: None,
            user: None,
        }
    }
}

/// The outcome of a call (`RunResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunResult {
    /// The JSON text of the handler's return value (`undefined` -> `null`).
    Ok(String),
    /// The handler (or loading it) failed; the message as the Bun sandbox gave it.
    Error(String),
    /// Out of time: "interrupted" (CPU-bound code was stopped) or "deadline
    /// exceeded" (still awaiting at the deadline). The server answers 504.
    Timeout(String),
    /// No such script.
    NotFound,
}

impl RunResult {
    /// The `error` text src/sandbox.ts reported, if this is not `Ok`.
    pub fn error_message(&self) -> Option<&str> {
        match self {
            RunResult::Ok(_) => None,
            RunResult::Error(m) | RunResult::Timeout(m) => Some(m),
            RunResult::NotFound => Some("not found"),
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, RunResult::Timeout(_))
    }
}
