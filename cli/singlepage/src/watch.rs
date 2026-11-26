//! `singlepage watch`: the initial sync, then file-system events (FSEvents on
//! macOS, inotify on Linux) as a low-latency trigger for `reconcile`, plus a
//! periodic rescan as the safety net. Reconcile does the real work, so missed
//! or coalesced events (atomic-rename saves, new subdirectories) don't matter.

use std::path::PathBuf;
use std::time::Duration;

use notify::{RecursiveMode, Watcher as _};
use reqwest::Method;

use crate::dotenv::DotEnv;
use crate::http::{Api, Body, Token};
use crate::project::{CREDS, DEPLOY_KEY_VAR, load_config, load_creds};
use crate::sync::{EXTRA_FILES, Engine, Rolldown, SYNC_DIRS, ScanError, Uploader};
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

fn scan_failed(e: ScanError) -> ! {
    eprintln!("error: {e}");
    std::process::exit(1)
}

pub async fn watch(env: &DotEnv) -> anyhow::Result<()> {
    let cfg = load_config()?;
    let Some(key) = crate::project::deploy_key(&load_creds()?, env) else {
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

    // 1) Initial full upload; the snapshot is the baseline afterwards.
    let files = engine.start()?;
    println!(
        "Uploading {} file(s) to site \"{}\" on {}...",
        files.len(),
        cfg.site,
        cfg.endpoint_str()
    );
    engine.upload_all(files).await;
    engine.sync_code().await;

    // 2) fs events are only a trigger; reconcile rescans.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let mut watcher = match notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
        let _ = tx.send(());
    }) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!(
                "warning: cannot watch files ({e}); changes are picked up by the periodic rescan"
            );
            None
        }
    };
    if let Some(w) = watcher.as_mut() {
        for dir in SYNC_DIRS {
            if let Err(e) = w.watch(&project.join(dir), RecursiveMode::Recursive) {
                eprintln!("warning: cannot watch {dir}/: {e}");
            }
        }
        for f in EXTRA_FILES {
            // The file may not exist yet; the periodic rescan picks it up.
            let _ = w.watch(&project.join(f), RecursiveMode::NonRecursive);
        }
    }

    let debounced = engine.clone();
    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            tokio::time::sleep(DEBOUNCE).await;
            while rx.try_recv().is_ok() {}
            if let Err(e) = debounced.reconcile() {
                scan_failed(e);
            }
        }
    });
    let swept = engine.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + RECONCILE_EVERY,
            RECONCILE_EVERY,
        );
        loop {
            tick.tick().await;
            if let Err(e) = swept.reconcile() {
                scan_failed(e);
            }
        }
    });

    println!(
        "Watching {} and {}. Press Ctrl-C to stop.",
        SYNC_DIRS.map(|d| format!("{d}/")).join(", "),
        EXTRA_FILES.join(", ")
    );

    let _ = tokio::signal::ctrl_c().await;
    println!("\nStopped.");
    drop(watcher);
    Ok(())
}
