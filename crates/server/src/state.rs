//! Shared server state, cloned (cheaply) into every request.
//!
//! Each subsystem owns its own interior locking: the custom-domain index
//! ([`DomainIndex`]), the per-site SQLite handles ([`Storage`]), the `.env`
//! cache ([`EnvCache`]), the `/__events` subscribers ([`EventHub`], which is
//! also storage's change listener), the token buckets ([`RateLimiter`]), the
//! sandbox's context pools ([`Sandbox`]) and the cron [`Scheduler`]. The hook
//! methods at the bottom are what the management API calls where the TS calls
//! into events.ts / sandbox.ts / cron.ts / domains.ts.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use singlepage_sandbox::{RunOptions, Sandbox, SandboxConfig};

use crate::config::Config;
use crate::cron::{self, BoxFuture, JobRunner, Scheduler};
use crate::domains::{self, DomainIndex};
use crate::env::EnvCache;
use crate::events::EventHub;
use crate::js::JsonValue;
use crate::kv::{self, Storage};
use crate::ratelimit::RateLimiter;
use crate::sandbox_host::ServerHost;
use crate::sites;

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    domains: DomainIndex,
    storage: Storage,
    env: EnvCache,
    events: Arc<EventHub>,
    rate_limiter: RateLimiter,
    sandbox: Sandbox,
    cron: Scheduler,
    /// What cron ticks call back into (holds a weak reference to this state).
    cron_runner: Arc<dyn JobRunner>,
}

impl AppState {
    /// Build the state and load the custom-domain index from disk (eagerly,
    /// so the first request after a restart routes like the last one before).
    /// DNS uses the real resolver, behind `SINGLEPAGE_UNSAFE_TEST_DNS` if set.
    pub fn new(config: Config) -> AppState {
        let resolver = domains::default_resolver(&config.unsafe_test_dns);
        AppState::with_resolver(config, resolver)
    }

    /// [`AppState::new`] with a given DNS resolver (tests).
    pub fn with_resolver(config: Config, resolver: Box<dyn domains::Resolve>) -> AppState {
        let events = EventHub::new(config.event_limits);
        let storage = Storage::new(config.sites_dir.clone(), config.kv_quota, events.clone());
        let env = EnvCache::new(config.sites_dir.clone());
        let domains = DomainIndex::new(&config.base_domain, config.public_ips.clone(), resolver);
        domains.load(&storage, &config.sites_dir);
        // Sandbox limits are the Bun sandbox's (SandboxConfig's defaults),
        // except the global context cap, which is sized to the host.
        let sandbox_config = SandboxConfig {
            unsafe_test_fetch_hosts: config.unsafe_test_fetch_hosts.clone(),
            max_contexts_total: config.max_contexts.value,
            ..SandboxConfig::default()
        };
        let host = ServerHost::new(config.sites_dir.clone(), storage.clone(), env.clone());
        let sandbox = Sandbox::new(sandbox_config, Arc::new(host));
        AppState {
            inner: Arc::new_cyclic(|me| Inner {
                config,
                domains,
                storage,
                env,
                events,
                rate_limiter: RateLimiter::new(),
                sandbox,
                cron: Scheduler::new(),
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

    /// The per-site databases (KV, logs, meta). Also what the identity module
    /// and the sandbox host functions call.
    pub fn storage(&self) -> &Storage {
        &self.inner.storage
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

    /// `startCron`: schedule every site found on disk (server boot).
    pub fn start_cron(&self) {
        self.inner.cron.start_all(
            &self.inner.config.sites_dir,
            |site| self.site_dir(site).join("singlepage.json"),
            &self.inner.cron_runner,
        );
    }

    /// The directory backing a site key. Every path into a site goes through
    /// [`sites::site_dir`], so the preview-slot plan (`docs/preview-slots.md`)
    /// can map `preview--<name>` to `sites/<name>/preview/` in one place.
    /// Today it is `path.join(SITES_DIR, key)`.
    pub fn site_dir(&self, key: &str) -> PathBuf {
        sites::site_dir(&self.inner.config.sites_dir, key)
    }

    // --- Hooks for later phases ------------------------------------------------
    // Called by the management API exactly where `src/api.ts` calls into
    // events.ts / sandbox.ts / cron.ts / domains.ts. No-ops until those
    // subsystems exist; each phase replaces the body of its own hooks.

    /// `notifyReloadForPath`: a file under `public/` was written or deleted;
    /// send `{"type":"change","data":browser_path}` to every socket of the
    /// site. `browser_path` is `/` + the path below `public/`.
    pub fn hook_reload(&self, site: &str, browser_path: &str) {
        self.inner.events.reload(site, browser_path);
    }

    /// `closeSiteSockets`: the site is being deleted; close each of its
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

    /// `invalidateSite`: drop every cached context of the site.
    pub fn hook_sandbox_invalidate_site(&self, site: &str) {
        self.inner.sandbox.invalidate_site(site);
    }

    /// `rescheduleSite`: `singlepage.json` changed (written or deleted);
    /// re-read its cron config and reschedule the site's jobs. Called within
    /// the Tokio runtime.
    pub fn hook_cron_reschedule(&self, site: &str) {
        let config = self.site_dir(site).join("singlepage.json");
        self.inner
            .cron
            .reschedule(site, &config, &self.inner.cron_runner);
    }

    /// `stopSite`: stop the site's cron jobs (site deletion).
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
    /// One tick of `rescheduleSite`'s job: run `cron/<job>.js` with
    /// `{ job, scheduledAt }` (no `ctx.user`) under the 30 s deadline, and log
    /// a failure as `cron "<job>" failed: <error>`.
    fn run(&self, site: &str, job: &str) -> BoxFuture {
        let Some(inner) = self.0.upgrade() else {
            return Box::pin(async {});
        };
        let state = AppState { inner };
        let (site, job) = (site.to_owned(), job.to_owned());
        Box::pin(async move {
            let relpath = format!("cron/{job}.js");
            let input = JsonValue::Object(vec![
                ("job".to_owned(), JsonValue::String(job.clone())),
                (
                    "scheduledAt".to_owned(),
                    JsonValue::Number(kv::now_ms() as f64),
                ),
            ])
            .stringify();
            let opts = RunOptions {
                deadline: cron::CRON_DEADLINE,
                source: Some(relpath.clone()),
                user: None,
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
