//! Shared server state, cloned (cheaply) into every request.
//!
//! Each subsystem owns its own interior locking: the custom-domain index
//! ([`DomainIndex`]), the per-site SQLite handles ([`Storage`]), the `.env`
//! cache ([`EnvCache`]), the `/__events` subscribers ([`EventHub`], which is
//! also storage's change listener), the token buckets ([`RateLimiter`]), the
//! sandbox's context pools ([`Sandbox`]), the cron [`Scheduler`] and the
//! pending page and function counters ([`Stats`]). The hook
//! methods at the bottom are what the management API calls when files change
//! or a site is deleted.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use singlepage_sandbox::{RunOptions, Sandbox, SandboxConfig};

use crate::access::{AccessIndex, Mode};
use crate::config::Config;
use crate::cron::{self, BoxFuture, JobRunner, Scheduler};
use crate::domains::{self, DomainIndex};
use crate::env::EnvCache;
use crate::events::EventHub;
use crate::files::FileStore;
use crate::ratelimit::RateLimiter;
use crate::routes::RouteIndex;
use crate::sandbox_host::ServerHost;
use crate::sites;
use crate::stats::Stats;
use crate::storage::{self, Storage};

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    domains: DomainIndex,
    /// Each live site's access mode (from its `singlepage.json`).
    access: AccessIndex,
    /// Each site's routes (from its `singlepage.json`).
    routes: RouteIndex,
    storage: Storage,
    /// Stored files (`ctx.files`, `/__files`, the objects API).
    files: FileStore,
    env: EnvCache,
    events: Arc<EventHub>,
    rate_limiter: RateLimiter,
    sandbox: Sandbox,
    cron: Scheduler,
    stats: Stats,
    /// What cron ticks call back into (holds a weak reference to this state).
    cron_runner: Arc<dyn JobRunner>,
}

impl AppState {
    /// Build the state: clear what interrupted site deletions left behind,
    /// then load the custom-domain index from disk (eagerly, so the first
    /// request after a restart routes like the last one before).
    /// DNS uses the real resolver, behind `SINGLEPAGE_UNSAFE_TEST_DNS` if set.
    pub fn new(config: Config) -> AppState {
        let resolver = domains::default_resolver(&config.unsafe_test_dns);
        AppState::with_resolver(config, resolver)
    }

    /// [`AppState::new`] with a given DNS resolver (tests).
    pub fn with_resolver(config: Config, resolver: Box<dyn domains::Resolve>) -> AppState {
        let events = EventHub::new(config.event_limits);
        let storage = Storage::new(
            config.sites_dir.clone(),
            config.kv_quota,
            config.sql_bytes,
            events.clone(),
        );
        let files = FileStore::local(storage.clone(), config.sites_dir.clone(), config.files);
        let env = EnvCache::new(config.sites_dir.clone());
        sites::purge_deleted(&config.sites_dir);
        let domains = DomainIndex::new(&config.base_domain, config.public_ips.clone(), resolver);
        domains.load(&storage, &config.sites_dir);
        let access = AccessIndex::new(config.sites_dir.clone());
        access.load_all();
        // Sandbox limits are SandboxConfig's defaults, except the global
        // context cap, which is sized to the host.
        let sandbox_config = SandboxConfig {
            unsafe_test_fetch_hosts: config.unsafe_test_fetch_hosts.clone(),
            max_contexts_total: config.max_contexts.value,
            ..SandboxConfig::default()
        };
        let host = ServerHost::new(
            config.sites_dir.clone(),
            storage.clone(),
            env.clone(),
            files.clone(),
            tokio::runtime::Handle::try_current().ok(),
        );
        let sandbox = Sandbox::new(sandbox_config, Arc::new(host));
        AppState {
            inner: Arc::new_cyclic(|me| Inner {
                config,
                domains,
                access,
                routes: RouteIndex::new(),
                storage,
                files,
                env,
                events,
                rate_limiter: RateLimiter::new(),
                sandbox,
                cron: Scheduler::new(),
                stats: Stats::new(),
                cron_runner: Arc::new(CronRunner(me.clone())),
            }),
        }
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub fn domains(&self) -> &DomainIndex {
        &self.inner.domains
    }

    /// Each live site's access mode.
    pub fn access(&self) -> &AccessIndex {
        &self.inner.access
    }

    /// Each site's routes, per slot.
    pub fn routes(&self) -> &RouteIndex {
        &self.inner.routes
    }

    /// The per-site databases (KV, logs, meta). Also what the identity module
    /// and the sandbox host functions call.
    pub fn storage(&self) -> &Storage {
        &self.inner.storage
    }

    /// Each slot's stored files.
    pub fn files(&self) -> &FileStore {
        &self.inner.files
    }

    /// Per-site `.env` values (`ctx.env` for the sandbox).
    pub fn env(&self) -> &EnvCache {
        &self.inner.env
    }

    /// The `/__events` subscribers. Storage already reports KV and log changes
    /// here; the sandbox needs nothing else.
    pub fn events(&self) -> &Arc<EventHub> {
        &self.inner.events
    }

    /// The `fn` / `write` token buckets.
    pub fn rate_limiter(&self) -> &RateLimiter {
        &self.inner.rate_limiter
    }

    /// The QuickJS sandbox that runs `/__fn` handlers and cron jobs.
    pub fn sandbox(&self) -> &Sandbox {
        &self.inner.sandbox
    }

    /// The cron scheduler.
    pub fn cron(&self) -> &Scheduler {
        &self.inner.cron
    }

    /// Page-load and function-call counters not yet written to storage.
    pub fn stats(&self) -> &Stats {
        &self.inner.stats
    }

    /// Schedule every site found on disk (server boot).
    pub fn start_cron(&self) {
        self.inner.cron.start_all(
            &self.inner.config.sites_dir,
            |site| self.site_dir(site).join("singlepage.json"),
            &self.inner.cron_runner,
        );
    }

    /// The directory backing a site key ([`sites::site_dir`]): `sites/<name>/`,
    /// or `sites/<name>/preview/` for `preview--<name>`.
    pub fn site_dir(&self, key: &str) -> PathBuf {
        sites::site_dir(&self.inner.config.sites_dir, key)
    }

    // --- Hooks the management API calls --------------------------------------

    /// A file under `public/` was written or deleted;
    /// send `{"type":"change","data":browser_path}` to every socket of the
    /// site. `browser_path` is `/` + the path below `public/`.
    pub fn hook_reload(&self, site: &str, browser_path: &str) {
        self.inner.events.reload(site, browser_path);
    }

    /// The site is being deleted; close each of its
    /// sockets with code 4000, reason `site deleted`.
    pub fn hook_close_site_sockets(&self, site: &str) {
        self.inner.events.close_site(site);
    }

    /// `invalidate`: a `server/` or `cron/` source file changed; drop cached
    /// contexts built from it (busy ones once their call ends). `rel` is the
    /// normalised site-relative path, e.g. `server/api/x.js`. (Modules it
    /// imports are also re-checked by mtime on every call.)
    pub fn hook_sandbox_invalidate(&self, site: &str, rel: &str) {
        self.inner.sandbox.invalidate(site, rel);
    }

    /// Drop every cached context of the site.
    pub fn hook_sandbox_invalidate_site(&self, site: &str) {
        self.inner.sandbox.invalidate_site(site);
    }

    /// `singlepage.json` changed (written or deleted);
    /// re-read its cron config and reschedule the site's jobs. Called within
    /// the Tokio runtime. Previews never run cron (their jobs would run
    /// twice, sending the same emails and API calls as live's).
    pub fn hook_cron_reschedule(&self, site: &str) {
        if sites::is_preview(site) {
            return;
        }
        let config = self.site_dir(site).join("singlepage.json");
        self.inner
            .cron
            .reschedule(site, &config, &self.inner.cron_runner);
    }

    /// Live's `singlepage.json` changed (written, deleted, promoted or
    /// rolled back): re-read its access mode. Previews are always gated, so
    /// their file is ignored. Blocking.
    pub fn hook_access_reload(&self, site: &str) -> Option<Mode> {
        if sites::is_preview(site) {
            return None;
        }
        Some(self.inner.access.reload(&self.inner.storage, site))
    }

    /// Stop the site's cron jobs (site deletion).
    pub fn hook_cron_stop(&self, site: &str) {
        self.inner.cron.stop_site(site);
    }

    /// Custom domains (`forgetSite`): drop the site's domains from the routing
    /// index so they stop routing and stop passing the TLS gate.
    pub fn hook_domains_forget_site(&self, site: &str) {
        self.inner.domains.forget_site(site);
    }
}

/// Runs cron jobs against the state that owns the scheduler.
struct CronRunner(Weak<Inner>);

impl JobRunner for CronRunner {
    /// One tick of a job: run `cron/<job>.js` with `{ job, scheduledAt }` (no
    /// `ctx.user`) under the 30 s deadline, and log a failure as
    /// `cron "<job>" failed: <error>`.
    fn run(&self, site: &str, job: &str) -> BoxFuture {
        let Some(inner) = self.0.upgrade() else {
            return Box::pin(async {});
        };
        let state = AppState { inner };
        let (site, job) = (site.to_owned(), job.to_owned());
        Box::pin(async move {
            let relpath = format!("cron/{job}.js");
            let input =
                serde_json::json!({ "job": job, "scheduledAt": storage::now_ms() }).to_string();
            let opts = RunOptions {
                deadline: cron::CRON_DEADLINE,
                source: Some(relpath.clone()),
                user: None,
                body: None,
            };
            let result = state
                .sandbox()
                .run_module(&site, &relpath, &input, opts)
                .await;
            if let Some(err) = result.error_message() {
                let message = format!("cron \"{job}\" failed: {err}");
                let st = state.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = st.storage().append_log(&site, &relpath, "error", &message) {
                        eprintln!("cron: log append failed for {site}: {e}");
                    }
                })
                .await;
            }
        })
    }

    fn log(&self, site: &str, source: &str, level: &str, message: &str) {
        if let Some(inner) = self.0.upgrade()
            && let Err(e) = inner.storage.append_log(site, source, level, message)
        {
            eprintln!("cron: log append failed for {site}: {e}");
        }
    }
}
