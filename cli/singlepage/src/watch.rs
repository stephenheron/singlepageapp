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

use crate::http::{Api, Body, Token};
use crate::project::{CREDS, DEPLOY_KEY_VAR, load_config, load_creds};
use crate::sync::{EXTRA_FILES, Engine, Rolldown, SYNC_DIRS, Uploader};
use crate::ui::Stdio;

/// Collapse a burst of fs events into one reconcile.
const DEBOUNCE: Duration = Duration::from_millis(150);
/// Periodic safety-net rescan.
const RECONCILE_EVERY: Duration = Duration::from_millis(2000);

/// Uploads with the site's deploy key.
pub struct HttpUploader {
    api: Api,
    site: String,
}

impl HttpUploader {
    async fn send(&self, method: Method, rel: &str, body: Body) -> Result<(), String> {
        let mut url = self.api.url(&[&self.site, "files"]);
        url.query_pairs_mut().append_pair("path", rel);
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
}

/// File-system watches: the project root (for the site-root files and sync
/// directories appearing) and every sync directory that exists, re-checked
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
        for dir in SYNC_DIRS {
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

pub async fn watch() -> anyhow::Result<()> {
    let cfg = load_config()?;
    let Some(key) = crate::project::deploy_key(&load_creds()?) else {
        anyhow::bail!(
            "no deploy key in {CREDS} or {DEPLOY_KEY_VAR}; run `singlepage init` (new site) or `singlepage rotate-key` (existing site) to issue one"
        );
    };
    let project = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let up = HttpUploader {
        api: Api::new(&cfg.endpoint, Token::Deploy, key),
        site: cfg.site.clone(),
    };
    let engine = Engine::new(project.clone(), up, Rolldown, Stdio);

    // 1) The first pass uploads everything; what fails is retried later.
    println!(
        "Uploading {} file(s) to site \"{}\" on {}...",
        engine.local_files().len(),
        cfg.site,
        cfg.endpoint_str()
    );
    engine.sync_once().await;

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
        SYNC_DIRS.map(|d| format!("{d}/")).join(", "),
        EXTRA_FILES.join(", ")
    );

    let _ = tokio::signal::ctrl_c().await;
    println!("\nStopped.");
    drop(watches);
    Ok(())
}
