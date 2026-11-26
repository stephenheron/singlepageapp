//! single-page: a multi-tenant web host. Rust port of the Bun server in `src/`,
//! kept at behavioural parity with it (see `docs/rust-rewrite.md`).
//!
//! Module map (mirrors the TypeScript files where one exists):
//!
//! | Module         | TS source            | Role |
//! | -------------- | -------------------- | ---- |
//! | [`app`]        | `index.ts`           | Request dispatch in Bun's exact route order. |
//! | [`config`]     | `config.ts`          | Env config, request origin. |
//! | [`state`]      | —                    | Shared [`AppState`] handed to every handler. |
//! | [`sites`]      | `sites.ts`           | Host → site resolution, `site_dir`, TLS ask gate. |
//! | [`static_files`] | `sites.ts`         | `public/` serving, HTML injection, ranges. |
//! | [`apex`]       | `sites.ts`           | Apex listing page. |
//! | [`inject`]     | `sites.ts`           | `/__inject.js` (embedded `src/client/inject.js`). |
//! | [`domains`]    | `domains.ts`         | Custom domains: records, index, DNS checks, sweep. |
//! | [`kv`]         | `kv.ts`              | Per-site SQLite: KV with classes and quotas, logs, meta. |
//! | [`kv_route`]   | `kv.ts`              | `/__kv` and the size-limited body reader. |
//! | [`events`]     | `events.ts`          | `/__events` WebSocket hub, storage change frames. |
//! | [`identity`]   | `identity.ts`        | Signed `sp_uid` cookie, `/__me`, `/__me/kv`. |
//! | [`ratelimit`]  | `ratelimit.ts`       | Token buckets, client IP. |
//! | [`env`]        | `env.ts`             | Per-site `.env` (`ctx.env`), mtime-cached. |
//! | [`api`]        | `api.ts`             | Management API, custom-domain routes included. |
//! | [`reserved`]   | —                    | Reserved route classes (`/__me`, `/__kv`, `/__fn`). |
//! | [`functions`]  | `server.ts`          | `/__fn`: request marshalling, sandbox run, `toResponse`. |
//! | [`sandbox_host`] | `sandbox.ts` imports | The sandbox's KV / log / `.env` host over [`kv`] and [`env`]. |
//! | [`cron`]       | `cron.ts`            | Cron schedules from `singlepage.json`. |
//! | [`http`]       | —                    | Response helpers reproducing Bun's wire details. |
//! | [`js`]         | —                    | JS built-in semantics the TS code relies on. |
//! | [`memory`]     | —                    | Host memory detection; sizes the sandbox context cap. |
//! | [`mime`]       | Bun's MIME table     | Extension → Content-Type exactly as Bun sends it. |
//! | [`node_path`]  | `node:path`          | Lexical `path.resolve` / `join`. |

pub mod apex;
pub mod api;
pub mod app;
pub mod config;
pub mod cron;
pub mod domains;
pub mod env;
pub mod events;
pub mod functions;
pub mod http;
pub mod identity;
pub mod inject;
pub mod js;
pub mod kv;
pub mod kv_route;
pub mod memory;
pub mod mime;
mod mime_table;
pub mod node_path;
pub mod ratelimit;
pub mod reserved;
pub mod sandbox_host;
pub mod sites;
pub mod state;
pub mod static_files;

use std::future::Future;
use std::io;
use std::time::Duration;

pub use app::router;
pub use config::Config;
pub use state::AppState;

/// How long in-flight requests may keep running after a shutdown signal before
/// the server exits anyway. Kamal waits 30 s between SIGTERM and SIGKILL, and
/// kamal-proxy has already stopped routing new requests here by then.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Serve `state` on `listener` until `shutdown` resolves, then drain in-flight
/// requests (server functions included) and cron runs for at most
/// [`SHUTDOWN_GRACE`]. Also runs every site's cron schedule and the
/// pending-domain sweep for as long as it serves; shutdown stops both.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _sweep = AbortOnDrop(domains::start_sweep(state.clone()));
    state.start_cron();
    let cron_state = state.clone();
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    // The peer address is the rate limiter's fallback client IP.
    let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown.await;
        let _ = signalled_tx.send(());
    });
    let server = server.into_future();
    tokio::pin!(server);
    let res = tokio::select! {
        res = &mut server => res,
        // Shutdown requested: no more cron ticks; keep draining requests and
        // cron runs, but not forever (long-lived WebSockets would otherwise
        // hold the process open).
        Ok(()) = signalled_rx => {
            cron_state.cron().shutdown();
            let drain = async {
                let res = (&mut server).await;
                cron_state.cron().drain().await;
                res
            };
            match tokio::time::timeout(SHUTDOWN_GRACE, drain).await {
                Ok(res) => res,
                Err(_) => {
                    eprintln!("shutdown: grace period elapsed with requests still open; exiting");
                    Ok(())
                }
            }
        }
    };
    cron_state.cron().shutdown();
    res
}

#[cfg(test)]
mod build_guard {
    /// The server's JSON handling (number conversion in `js`, `functions`,
    /// `events`) assumes serde_json WITHOUT `arbitrary_precision`. Cargo
    /// unifies features across a build, so a crate that enables it (Rolldown
    /// does) built in the same invocation silently changes the server. That is
    /// why the CLI is a separate workspace (root `Cargo.toml`). With the feature
    /// on, a parsed `1e2` keeps its source text; without it, it becomes the
    /// f64 100 and re-serialises as `100.0`.
    #[test]
    fn serde_json_is_built_without_arbitrary_precision() {
        let v: serde_json::Value = serde_json::from_str("1e2").expect("valid JSON");
        assert_eq!(
            v.to_string(),
            "100.0",
            "serde_json was compiled with `arbitrary_precision`, which changes the server's \
             number handling. Something in this build enables it (Rolldown does): build the \
             server from the root workspace only (`cargo build -p singlepage-server`) and keep \
             Rolldown-dependent crates in the cli/ workspace. `cargo tree -e features -i serde_json` \
             shows who enables it."
        );
    }
}
