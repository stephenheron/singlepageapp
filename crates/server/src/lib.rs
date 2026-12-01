//! single-page: a multi-tenant web host. Sites live on subdomains (and
//! custom domains) and get static files with an injected client, a KV store
//! with visibility classes, per-visitor identity, sandboxed server functions,
//! cron and live reload. See `README.md`.
//!
//! | Module         | Role |
//! | -------------- | ---- |
//! | [`app`]        | Request dispatch: Host and path routing. |
//! | [`config`]     | Typed env config, request origin. |
//! | [`state`]      | Shared [`AppState`] handed to every handler. |
//! | [`sites`]      | Host → site resolution, `site_dir`, TLS ask gate. |
//! | [`static_files`] | `public/` serving: HTML injection, validators, ranges. |
//! | [`apex`]       | Apex listing page. |
//! | [`inject`]     | `/__inject.js` (embedded `src/inject.js`). |
//! | [`domains`]    | Custom domains: records, index, DNS checks, sweep. |
//! | [`storage`]    | Per-site SQLite: `site.sqlite` (meta, logs, stats), `kv.sqlite` (KV, quotas), `app.sqlite`, `files.sqlite`. |
//! | [`stats`]      | Hourly page-load and function-call counters, flushed to `site.sqlite`. |
//! | [`files`]      | Stored files: `FileStore`, blobs, the sweep (`ctx.files`, `/__files`, the objects API). |
//! | [`files_route`] | `/__files`, `ctx.files.response` and object downloads: the serving rules. |
//! | [`objects_api`] | The management API for stored files (`/api/sites/<name>/objects…`). |
//! | [`kv_route`]   | `/__kv` and the size-limited body reader. |
//! | [`events`]     | `/__events` WebSocket hub, storage change frames. |
//! | [`identity`]   | Signed `sp_uid` cookie, `/__me`, `/__me/kv`. |
//! | [`ratelimit`]  | Token buckets. |
//! | [`proxy`]      | Client IP and scheme behind trusted proxies. |
//! | [`env`]        | Per-site `.env` (`ctx.env`), mtime-cached. |
//! | [`api`]        | Management API, custom-domain routes included. |
//! | [`releases`]   | A site's code: what promote, rollback and preview reset move. |
//! | [`reserved`]   | Reserved route classes (`/__me`, `/__kv`, `/__fn`, `/__files`). |
//! | [`functions`]  | `/__fn`: the `req` object, sandbox run, response conversion. |
//! | [`sandbox_host`] | The sandbox's KV / log / `.env` host over [`storage`] and [`env`]. |
//! | [`cron`]       | Cron schedules from `singlepage.json`. |
//! | [`http`]       | Response helpers, the JSON error shape, percent-decoding. |
//! | [`memory`]     | Host memory detection; sizes the sandbox context cap. |
//! | [`mime`]       | Extension → Content-Type for static files. |
//! | [`preview`]    | Preview access: token links, the `sp_preview` cookie, noindex. |

pub mod access;
pub mod apex;
pub mod api;
pub mod app;
pub mod config;
pub mod cron;
pub mod domains;
pub mod env;
pub mod events;
pub mod files;
pub mod files_route;
pub mod functions;
pub mod http;
pub mod identity;
pub mod inject;
pub mod kv_route;
pub mod link_gate;
pub mod memory;
pub mod mime;
pub mod objects_api;
pub mod preview;
pub mod proxy;
pub mod ratelimit;
pub mod releases;
pub mod reserved;
pub mod routes;
pub mod sandbox_host;
pub mod sites;
pub mod state;
pub mod static_files;
pub mod stats;
pub mod storage;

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
/// [`SHUTDOWN_GRACE`]. Also runs every site's cron schedule, the
/// pending-domain sweep, the stored files' sweep and the stats flush for as long as it serves;
/// shutdown stops them, then writes the counts still pending.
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
    let flusher = AbortOnDrop(stats::start_flusher(state.clone()));
    let _files_sweep = AbortOnDrop(files::sweep::start(
        state.files().clone(),
        state.config().sites_dir.clone(),
    ));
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
    // Requests have drained (or the grace period is over): the last counts.
    drop(flusher);
    stats::flush(&cron_state).await;
    res
}

#[cfg(test)]
mod build_guard {
    /// The server's JSON handling (numbers in `/__fn` response descriptors:
    /// statuses and numeric header values) assumes serde_json WITHOUT
    /// `arbitrary_precision`. Cargo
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
