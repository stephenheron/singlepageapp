//! `singlepage watch`: the initial sync, then file-system events (FSEvents on
//! macOS, inotify on Linux) as a low-latency trigger for `reconcile`, plus a
//! periodic rescan as the safety net. Reconcile does the real work, so missed
//! or coalesced events (atomic-rename saves, new subdirectories) don't matter.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
use reqwest::Method;

use crate::http::{Api, Body};
use crate::project::ENV_FILE;
use crate::releases::{deploy_api, preview_link};
use crate::sync::{EXTRA_FILES, Engine, Rolldown, Uploader, WATCH_DIRS};
use crate::ui::Stdio;

/// Collapse a burst of fs events into one reconcile.
const DEBOUNCE: Duration = Duration::from_millis(150);
/// Periodic safety-net rescan.
const RECONCILE_EVERY: Duration = Duration::from_millis(2000);

/// Uploads with the site's deploy key, to the preview unless `live`.
pub struct HttpUploader {
    api: Api,
    site: String,
    live: bool,
}

impl HttpUploader {
    async fn send(&self, method: Method, rel: &str, body: Body) -> Result<(), String> {
        let mut url = self.api.url(&[&self.site, "files"]);
        url.query_pairs_mut().append_pair("path", rel);
        // `.env` belongs to the site: live and preview share it.
        if !self.live && rel != ENV_FILE {
            url.query_pairs_mut().append_pair("slot", "preview");
        }
        let res = self
            .api
            .send(method, url, body)
            .await
            .map_err(|e| format!("{e:#}"))?;
        if res.status.is_success() {
            Ok(())
        } else {
            Err(res.describe())
        }
    }
}

impl Uploader for HttpUploader {
    async fn put(&self, rel: &str, body: Vec<u8>) -> Result<(), String> {
        self.send(Method::PUT, rel, Body::Bytes(body)).await
    }
    async fn delete(&self, rel: &str) -> Result<(), String> {
        self.send(Method::DELETE, rel, Body::None).await
    }
    async fn migrate(&self) -> Result<Vec<String>, String> {
        #[derive(serde::Deserialize)]
        struct Ran {
            applied: Vec<String>,
        }
        let mut url = self.api.url(&[&self.site, "migrations"]);
        let slot = if self.live { "live" } else { "preview" };
        url.query_pairs_mut().append_pair("slot", slot);
        let res = self
            .api
            .send(Method::POST, url, Body::None)
            .await
            .map_err(|e| format!("{e:#}"))?;
        if !res.status.is_success() {
            return Err(res.describe());
        }
        res.json::<Ran>()
            .map(|r| r.applied)
            .map_err(|e| format!("{e:#}"))
    }
}

/// File-system watches: the project root (for the site-root files and
/// watched directories appearing) and every watched directory that exists, re-checked
/// on each pass as directories come and go.
struct Watches {
    watcher: Option<RecommendedWatcher>,
    project: PathBuf,
    dirs: HashSet<&'static str>,
}

impl Watches {
    fn refresh(&mut self) {
        let Some(w) = self.watcher.as_mut() else {
            return;
        };
        for dir in WATCH_DIRS {
            let path = self.project.join(dir);
            if path.is_dir() {
                if !self.dirs.contains(dir) && w.watch(&path, RecursiveMode::Recursive).is_ok() {
                    self.dirs.insert(dir);
                }
            } else if self.dirs.remove(dir) {
                let _ = w.unwatch(&path);
            }
        }
    }
}

pub async fn watch(live: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let link = if live {
        None
    } else {
        // Shown after the first pass. Fetched first on purpose: a server
        // without previews ignores `slot=preview` and would write to live.
        match preview_link(&api, &cfg, false).await {
            Ok(url) => Some(url),
            Err(e) if format!("{e}").contains("404: not found") => anyhow::bail!(
                "{} doesn't support previews yet; run `singlepage watch --live` to deploy straight to the live site",
                cfg.endpoint_str()
            ),
            Err(e) => return Err(e),
        }
    };
    let project = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let up = HttpUploader {
        api,
        site: cfg.site.clone(),
        live,
    };
    let engine = Engine::new(project.clone(), up, Rolldown, Stdio);

    // 1) The first pass uploads everything; what fails is retried later.
    let target = if live { "site" } else { "the preview of site" };
    println!(
        "Uploading {} file(s) to {target} \"{}\" on {}...",
        engine.upload_count(),
        cfg.site,
        cfg.endpoint_str()
    );
    engine.sync_once().await;
    match &link {
        Some(url) => {
            println!();
            println!("Preview: {url}");
            println!("  Private: only people with this link can open it.");
            println!("  `singlepage promote` puts it live.");
        }
        None => println!("\nLive: {}", cfg.site_url()?),
    }

    // 2) fs events are only a trigger; reconcile rescans.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let watcher = notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
        let _ = tx.send(());
    })
    .and_then(|mut w| {
        w.watch(&project, RecursiveMode::NonRecursive)?;
        Ok(w)
    });
    let watcher = match watcher {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!(
                "warning: cannot watch files ({e}); changes are picked up by a rescan every {}s",
                RECONCILE_EVERY.as_secs()
            );
            None
        }
    };
    let mut watches = Watches {
        watcher,
        project,
        dirs: HashSet::new(),
    };
    watches.refresh();
    let watches = Arc::new(Mutex::new(watches));
    let pass = {
        let watches = watches.clone();
        move || {
            engine.reconcile();
            watches.lock().unwrap_or_else(|e| e.into_inner()).refresh();
        }
    };

    let debounced = pass.clone();
    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            tokio::time::sleep(DEBOUNCE).await;
            while rx.try_recv().is_ok() {}
            debounced();
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + RECONCILE_EVERY,
            RECONCILE_EVERY,
        );
        loop {
            tick.tick().await;
            pass();
        }
    });

    println!(
        "Watching {} and {}. Press Ctrl-C to stop.",
        WATCH_DIRS.map(|d| format!("{d}/")).join(", "),
        EXTRA_FILES.join(", ")
    );

    let _ = tokio::signal::ctrl_c().await;
    println!("\nStopped.");
    drop(watches);
    Ok(())
}
