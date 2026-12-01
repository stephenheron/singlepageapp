//! The sandbox that runs untrusted site code (server functions and cron jobs)
//! in QuickJS.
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
mod keys;
mod paths;
mod pool;
mod segment;
pub mod ssrf;
mod text;
mod wasm;
mod web_url;
mod worker;

use std::time::Duration;

pub use config::{DnsResolver, SandboxConfig, SystemDns};
pub use host::{
    HostError, HostErrorKind, ListPage, ListQuery, LogLine, MAX_FILES_CALL_BYTES, MemoryHost,
    ObjectInfo, PutOptions, SandboxHost, SqlCall, SqlOutcome, SqlParams, SqlStatement, SqlValue,
};
pub use paths::{FnPathError, fn_relpath};
pub use pool::{PoolSnapshot, Sandbox, SandboxStats};

/// Per-call options.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Wall-clock budget for the call, from when a context starts it.
    pub deadline: Duration,
    /// The log `source` (e.g. "server/x.js"); defaults to "server".
    pub source: Option<String>,
    /// The verified caller id for `ctx.user`; `None` for cron / no caller.
    pub user: Option<String>,
    /// The request body, for `/__fn`. The handler's input (a JSON object)
    /// gets it as `bytes` (a `Uint8Array`) and `body` (decoded as UTF-8,
    /// BOM dropped, invalid sequences replaced). `None` leaves the input as
    /// it is.
    pub body: Option<Vec<u8>>,
}

impl RunOptions {
    pub fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            source: None,
            user: None,
            body: None,
        }
    }
}

/// What a handler returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The JSON text of the return value (`undefined` -> `null`). A returned
    /// `Response`, or an object with an own `body`, becomes a
    /// `{ status?, headers, body }` descriptor (see `js::DRIVER`).
    pub json: String,
    /// The exact bytes of the descriptor's body when it was binary (a
    /// `Response`, an `ArrayBuffer` or a typed array); the descriptor's
    /// `body` is then `null`.
    pub body: Option<Vec<u8>>,
    /// The handler returned `ctx.files.response(key, ...)`: `json` is then
    /// `{ key, status, headers: [[name, value]], download }` and the server
    /// streams the stored object itself.
    pub file: bool,
}

impl From<&str> for Reply {
    /// A reply with no binary body.
    fn from(json: &str) -> Self {
        Self {
            json: json.to_owned(),
            body: None,
            file: false,
        }
    }
}

/// The outcome of a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunResult {
    /// What the handler returned.
    Ok(Reply),
    /// The handler (or loading it) failed, with the error's message.
    Error(String),
    /// Out of time: "interrupted" (CPU-bound code was stopped) or "deadline
    /// exceeded" (still awaiting at the deadline). The server answers 504.
    Timeout(String),
    /// No such script.
    NotFound,
}

impl RunResult {
    /// The error text, if this is not `Ok`.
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

#[cfg(test)]
mod build_guard {
    /// The sandbox is part of the server's dependency graph, where serde_json
    /// must be built without `arbitrary_precision` (with it, a parsed `1e2`
    /// keeps its source text instead of re-serialising as `100.0`, which
    /// changes the server's JSON). Rolldown enables it, which is why the CLI
    /// is a separate workspace (root `Cargo.toml`); the bundler there uses
    /// this crate only as a dev-dependency.
    #[test]
    fn serde_json_is_built_without_arbitrary_precision() {
        let v: serde_json::Value = serde_json::from_str("1e2").expect("valid JSON");
        assert_eq!(
            v.to_string(),
            "100.0",
            "serde_json was compiled with `arbitrary_precision`, which changes how the \
             sandbox's host bridges render numbers. Something in this build enables it \
             (Rolldown does): build from the root workspace only and keep Rolldown-dependent \
             crates in the cli/ workspace. `cargo tree -e features -i serde_json` shows who \
             enables it."
        );
    }
}
