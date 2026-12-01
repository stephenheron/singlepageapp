//! `files`: the site's stored files (`ctx.files`), through
//! `/api/sites/<name>/objects…` with the deploy key. Every command works on
//! the preview unless `--live`, as `watch`, `logs` and `eval` do.
//!
//! Uploads stream from disk with `Content-Length` and `Content-Digest`;
//! downloads stream to a temp file that is renamed into place. `sync` is
//! one-way, local to remote: size plus SHA-256 decides what changed (the
//! server's SHA-256 is the object's ETag), since modification times don't
//! survive a checkout.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use url::Url;

use crate::FilesCommand;
use crate::http::{Api, Body, Response};
use crate::project::Config;
use crate::releases::{confirm, deploy_api};

/// Uploads `sync` runs at once: the server's per-slot upload limit
/// (`SLOT_UPLOADS` in `crates/server/src/files/mod.rs`; keep them equal).
/// More would only wait for the server's permits, and time out into 503s.
const MAX_CONCURRENT: usize = 4;
/// Attempts per file (the first try and two retries). Waiting out a 503
/// doesn't count as one, unless it keeps happening ([`MAX_BUSY_WAITS`]).
const ATTEMPTS: usize = 3;
/// How many 503s a file may wait out before they count as failures.
const MAX_BUSY_WAITS: usize = 10;
/// The longest `Retry-After` honoured, and the wait when there is none.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);

/// The server answered 503 (its upload permits are taken): wait this long.
#[derive(Debug)]
struct Busy(Duration);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server is busy with other uploads")
    }
}

impl std::error::Error for Busy {}

/// `Retry-After` in seconds (an HTTP date counts as the default), capped.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_RETRY_AFTER, Duration::from_secs)
        .min(MAX_RETRY_AFTER)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub key: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
    pub public: bool,
    pub modified: i64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Listing {
    pub objects: Vec<Info>,
    pub prefixes: Vec<String>,
    #[serde(skip_serializing)]
    pub next: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    bytes: u64,
    objects: u64,
    /// Old versions waiting to be unlinked (absent from older servers).
    #[serde(default)]
    garbage_bytes: u64,
    max_bytes: u64,
    max_objects: u64,
    max_object_bytes: u64,
}

/// One slot's objects: the client, the site and the slot.
struct Store {
    api: Api,
    cfg: Config,
    live: bool,
}

impl Store {
    fn new(live: bool) -> anyhow::Result<Store> {
        let (cfg, api) = deploy_api()?;
        Ok(Store { api, cfg, live })
    }

    fn slot(&self) -> &'static str {
        if self.live { "live" } else { "preview" }
    }

    /// `…/objects[/<rest>]?slot=…&<query>`.
    fn url(&self, rest: &[&str], query: &[(&str, &str)]) -> Url {
        let mut segs = vec![self.cfg.site.as_str(), "objects"];
        segs.extend(rest);
        let mut url = self.api.url(&segs);
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("slot", self.slot());
            for (k, v) in query {
                q.append_pair(k, v);
            }
        }
        url
    }

    fn object_url(&self, key: &str, query: &[(&str, &str)]) -> Url {
        let mut q = vec![("key", key)];
        q.extend_from_slice(query);
        self.url(&["object"], &q)
    }

    /// Fail with the server's message, or a hint when the server has no
    /// file storage (its router answers `not found`).
    fn check(&self, res: Response) -> anyhow::Result<Response> {
        if res.status == StatusCode::NOT_FOUND && res.error_message() == "not found" {
            bail!(
                "{} has no file storage yet (its server predates it); update it",
                self.cfg.endpoint_str()
            );
        }
        if res.status == StatusCode::CONFLICT
            && res
                .error_message()
                .starts_with("the site has no preview yet")
        {
            bail!(
                "the site has no preview yet: create it with `singlepage watch` (or \
                 `singlepage preview reset --from-live`), or pass --live for live's files"
            );
        }
        res.check()
    }

    async fn list_page(
        &self,
        prefix: &str,
        delimiter: &str,
        after: Option<&str>,
    ) -> anyhow::Result<Listing> {
        let mut q = vec![("prefix", prefix), ("delimiter", delimiter)];
        if let Some(a) = after {
            q.push(("after", a));
        }
        let res = self
            .api
            .send(Method::GET, self.url(&[], &q), Body::None)
            .await?;
        self.check(res)?.json()
    }

    /// Every object and prefix under `prefix`, paging through `next`.
    async fn list_all(&self, prefix: &str, delimiter: &str) -> anyhow::Result<Listing> {
        let mut out = Listing::default();
        let mut after: Option<String> = None;
        loop {
            let page = self.list_page(prefix, delimiter, after.as_deref()).await?;
            out.objects.extend(page.objects);
            out.prefixes.extend(page.prefixes);
            match page.next {
                Some(n) => after = Some(n),
                None => return Ok(out),
            }
        }
    }

    /// Upload the file at `path` as `key`.
    async fn put(
        &self,
        path: &Path,
        key: &str,
        public: Option<bool>,
        content_type: Option<&str>,
    ) -> anyhow::Result<Info> {
        let (len, digest) = hash_file(path)?;
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut query = Vec::new();
        if let Some(p) = public {
            query.push(("public", if p { "true" } else { "false" }));
        }
        let mut req = self
            .api
            .request(Method::PUT, self.object_url(key, &query))
            .header(reqwest::header::CONTENT_LENGTH, len)
            .header(
                "content-digest",
                format!(
                    "sha-256=:{}:",
                    base64::engine::general_purpose::STANDARD.encode(digest)
                ),
            )
            .body(reqwest::Body::from(file));
        // reqwest adds no Content-Type for a body, so without one the
        // server keeps an existing object's type (or guesses a new one's).
        if let Some(ct) = content_type {
            req = req.header(reqwest::header::CONTENT_TYPE, ct);
        }
        let res = self.api.start(req).await?;
        let status = res.status();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            return Err(Busy(retry_after(res.headers())).into());
        }
        let body = res
            .bytes()
            .await
            .map_err(|e| anyhow!("uploading {key}: {e}"))?;
        self.check(self.api.response(status, body.to_vec()))?.json()
    }

    /// [`Store::put`], retried: up to [`ATTEMPTS`] failures, and 503s
    /// waited out (for their `Retry-After`) without counting as failures
    /// until there have been [`MAX_BUSY_WAITS`] of them.
    async fn put_retrying(
        &self,
        path: &Path,
        key: &str,
        public: Option<bool>,
        content_type: Option<&str>,
    ) -> anyhow::Result<Info> {
        let (mut failures, mut waits) = (0, 0);
        loop {
            match self.put(path, key, public, content_type).await {
                Ok(info) => return Ok(info),
                Err(e) => {
                    if let Some(Busy(wait)) = e.downcast_ref::<Busy>()
                        && waits < MAX_BUSY_WAITS
                    {
                        waits += 1;
                        tokio::time::sleep(*wait).await;
                        continue;
                    }
                    failures += 1;
                    if failures >= ATTEMPTS {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Set an object's public flag.
    async fn set_public(&self, key: &str, public: bool) -> anyhow::Result<Info> {
        let res = self
            .api
            .send(
                Method::PATCH,
                self.object_url(key, &[]),
                Body::Json(serde_json::json!({ "public": public })),
            )
            .await?;
        if res.status == StatusCode::NOT_FOUND && res.error_message() == "no such object" {
            bail!("no such object: {key}");
        }
        self.check(res)?.json()
    }
}

/// The size and SHA-256 of a file, read in pieces.
pub fn hash_file(path: &Path) -> anyhow::Result<(u64, [u8; 32])> {
    let mut f =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut len = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            break;
        }
        len += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((len, hasher.finalize().into()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `KEY`, or `KEY` + the file's name when it ends in `/`.
pub fn put_key(key: &str, local: &Path) -> anyhow::Result<String> {
    if !key.ends_with('/') {
        return Ok(key.to_owned());
    }
    let name = local
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{} has no file name to append to {key}", local.display()))?;
    Ok(format!("{key}{name}"))
}

/// Where `get` writes `key` by default: its last segment.
pub fn default_local(key: &str) -> anyhow::Result<String> {
    match key.rsplit('/').next() {
        Some(name) if !name.is_empty() && name != "." && name != ".." => Ok(name.to_owned()),
        _ => bail!("{key} has no file name; give a local path"),
    }
}

/// `1.2 MB`-style sizes (powers of 1024, as `du -h`).
pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// One `ls` line: size, local modified time, `public` or blank, key.
pub fn format_info(info: &Info, tz: &TimeZone) -> String {
    let at = Timestamp::from_millisecond(info.modified)
        .map(|t| {
            t.to_zoned_datetime(tz.clone())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let public = if info.public { "public" } else { "" };
    format!(
        "{:>10}  {at}  {public:<6}  {}",
        human_size(info.size),
        info.key
    )
}

pub async fn run(cmd: FilesCommand) -> anyhow::Result<()> {
    match cmd {
        FilesCommand::Ls {
            prefix,
            recursive,
            live,
            json,
        } => {
            ls(
                &Store::new(live)?,
                prefix.unwrap_or_default(),
                recursive,
                json,
            )
            .await
        }
        FilesCommand::Put {
            local,
            key,
            public,
            content_type,
            live,
        } => {
            let store = Store::new(live)?;
            let path = PathBuf::from(&local);
            if !path.is_file() {
                bail!("{local} is not a file");
            }
            let key = put_key(&key, &path)?;
            let info = store
                .put_retrying(&path, &key, public.then_some(true), content_type.as_deref())
                .await
                .with_context(|| format!("uploading {key}"))?;
            println!(
                "Uploaded {} ({}) to the {}{}.",
                info.key,
                human_size(info.size),
                store.slot(),
                if info.public { ", public" } else { "" }
            );
            Ok(())
        }
        FilesCommand::Get { key, local, live } => get(&Store::new(live)?, &key, local).await,
        FilesCommand::Rm {
            keys,
            prefix,
            yes,
            live,
        } => rm(&Store::new(live)?, keys, prefix, yes).await,
        FilesCommand::Public { key, off, live } => {
            let store = Store::new(live)?;
            let info = store.set_public(&key, !off).await?;
            if info.public {
                println!("{} is public: /__files/{}", info.key, url_path(&info.key));
            } else {
                println!("{} is private.", info.key);
            }
            Ok(())
        }
        FilesCommand::Sync {
            dir,
            prefix,
            public,
            delete,
            dry_run,
            yes,
            live,
        } => {
            let opts = SyncOptions {
                public,
                delete,
                dry_run,
                yes,
            };
            sync(Store::new(live)?, &dir, prefix.unwrap_or_default(), opts).await
        }
        FilesCommand::Usage { live, json } => {
            let store = Store::new(live)?;
            let res = store
                .api
                .send(Method::GET, store.url(&["usage"], &[]), Body::None)
                .await?;
            let res = store.check(res)?;
            if json {
                println!("{}", String::from_utf8_lossy(&res.body));
                return Ok(());
            }
            let u: Usage = res.json()?;
            println!(
                "{}: {} of {} ({} of {} objects); at most {} per object.",
                store.slot(),
                human_size(u.bytes),
                human_size(u.max_bytes),
                u.objects,
                u.max_objects,
                human_size(u.max_object_bytes)
            );
            if u.garbage_bytes > 0 {
                println!(
                    "{} of replaced or deleted files are still on disk; the server removes them about 15 minutes after.",
                    human_size(u.garbage_bytes)
                );
            }
            Ok(())
        }
    }
}

/// `/__files/<key>` with each segment percent-encoded (`ctx.files.url`).
pub fn url_path(key: &str) -> String {
    let mut url = Url::parse("http://x/").expect("static URL");
    if let Ok(mut p) = url.path_segments_mut() {
        p.clear().extend(key.split('/'));
    }
    url.path().trim_start_matches('/').to_owned()
}

async fn ls(store: &Store, prefix: String, recursive: bool, json: bool) -> anyhow::Result<()> {
    let listing = store
        .list_all(&prefix, if recursive { "" } else { "/" })
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&listing)?);
        return Ok(());
    }
    if listing.objects.is_empty() && listing.prefixes.is_empty() {
        eprintln!(
            "No stored files under {:?} in the {}.",
            prefix,
            store.slot()
        );
        return Ok(());
    }
    let tz = TimeZone::system();
    // Prefixes and objects together, in key order.
    let mut lines: BTreeMap<&str, String> = BTreeMap::new();
    for p in &listing.prefixes {
        lines.insert(p, format!("{:>10}  {:16}  {:<6}  {p}", "", "", ""));
    }
    for o in &listing.objects {
        lines.insert(&o.key, format_info(o, &tz));
    }
    for line in lines.values() {
        println!("{}", line.trim_end());
    }
    Ok(())
}

async fn get(store: &Store, key: &str, local: Option<String>) -> anyhow::Result<()> {
    let local = match local {
        Some(l) => l,
        None => default_local(key)?,
    };
    let req = store.api.request(Method::GET, store.object_url(key, &[]));
    let mut res = store.api.start(req).await?;
    if !res.status().is_success() {
        let status = res.status();
        let body = res.bytes().await.unwrap_or_default().to_vec();
        let r = store.api.response(status, body);
        if status == StatusCode::NOT_FOUND && r.error_message() == "no such object" {
            bail!("no such object: {key}");
        }
        store.check(r)?;
        bail!("unexpected status {status}");
    }
    if local == "-" {
        let mut out = std::io::stdout().lock();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| anyhow!("download failed: {e}"))?
        {
            out.write_all(&chunk)?;
        }
        out.flush()?;
        return Ok(());
    }
    let dest = PathBuf::from(&local);
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{local} is not a file path"))?;
    let tmp = dir.join(format!(".{name}.{}.part", std::process::id()));
    let written = async {
        let mut f = tokio::fs::File::create(&tmp)
            .await
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        let mut n = 0u64;
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| anyhow!("download failed: {e}"))?
        {
            f.write_all(&chunk).await?;
            n += chunk.len() as u64;
        }
        f.sync_all().await?;
        tokio::fs::rename(&tmp, &dest)
            .await
            .with_context(|| format!("cannot write {}", dest.display()))?;
        anyhow::Ok(n)
    }
    .await;
    match written {
        Ok(n) => {
            eprintln!("Downloaded {key} ({}) to {local}.", human_size(n));
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

async fn delete(store: &Store, key: &str) -> anyhow::Result<bool> {
    let res = store
        .api
        .send(Method::DELETE, store.object_url(key, &[]), Body::None)
        .await?;
    #[derive(Deserialize)]
    struct Deleted {
        deleted: bool,
    }
    Ok(store.check(res)?.json::<Deleted>()?.deleted)
}

async fn rm(
    store: &Store,
    keys: Vec<String>,
    prefix: Option<String>,
    yes: bool,
) -> anyhow::Result<()> {
    let mut keys = keys;
    if let Some(prefix) = prefix {
        let listing = store.list_all(&prefix, "").await?;
        if listing.objects.is_empty() {
            eprintln!("No stored files under {prefix:?} in the {}.", store.slot());
        } else {
            let n = listing.objects.len();
            let bytes: u64 = listing.objects.iter().map(|o| o.size).sum();
            let q = format!(
                "Delete {n} object{} ({}) under {prefix:?} from the {}?",
                if n == 1 { "" } else { "s" },
                human_size(bytes),
                store.slot()
            );
            if !yes && !confirm(&q) {
                bail!("cancelled; nothing deleted");
            }
            keys.extend(listing.objects.into_iter().map(|o| o.key));
        }
    }
    for key in &keys {
        if delete(store, key).await? {
            println!("Deleted {key}.");
        } else {
            eprintln!("No such object: {key}");
        }
    }
    Ok(())
}

/// A file `sync` found: its key and path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    pub rel: String,
    pub path: PathBuf,
}

/// Regular files under `dir` (relative paths with `/`), and what was
/// skipped: symlinks and dotfiles (and anything under a dot-directory).
pub fn scan(dir: &Path) -> anyhow::Result<(Vec<LocalFile>, Vec<String>)> {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, rel)) = stack.pop() {
        let entries =
            std::fs::read_dir(&path).with_context(|| format!("cannot read {}", path.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                skipped.push(format!("{rel}{}", name.to_string_lossy()));
                continue;
            };
            let r = format!("{rel}{name}");
            let ft = entry.file_type()?;
            if name.starts_with('.') || ft.is_symlink() {
                skipped.push(r);
            } else if ft.is_dir() {
                stack.push((entry.path(), format!("{r}/")));
            } else if ft.is_file() {
                files.push(LocalFile {
                    rel: r,
                    path: entry.path(),
                });
            } else {
                skipped.push(r);
            }
        }
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    skipped.sort();
    Ok((files, skipped))
}

/// `sync`'s flags.
struct SyncOptions {
    /// Upload new and changed files public, and make unchanged ones that
    /// are private public too (the folder is asked to be public). Without
    /// it, uploads keep an existing object's flag (new ones are private)
    /// and unchanged files are left as they are.
    public: bool,
    delete: bool,
    dry_run: bool,
    yes: bool,
}

async fn sync(store: Store, dir: &str, prefix: String, opts: SyncOptions) -> anyhow::Result<()> {
    let SyncOptions {
        public,
        delete: delete_extra,
        dry_run,
        yes,
    } = opts;
    let root = PathBuf::from(dir);
    if !root.is_dir() {
        bail!("{dir} is not a directory");
    }
    let prefix = if prefix.is_empty() || prefix.ends_with('/') {
        prefix
    } else {
        format!("{prefix}/")
    };
    let (files, skipped) = scan(&root)?;
    for s in &skipped {
        eprintln!("Skipped {s} (a symlink, dotfile or not a regular file).");
    }
    let remote: BTreeMap<String, Info> = store
        .list_all(&prefix, "")
        .await?
        .objects
        .into_iter()
        .map(|o| (o.key.clone(), o))
        .collect();

    // What to upload: new keys, or a different size or hash.
    let mut uploads = Vec::new();
    let mut unchanged = 0usize;
    // Unchanged but private, with --public: made public without uploading.
    let mut publish = Vec::new();
    for f in &files {
        let key = format!("{prefix}{}", f.rel);
        let same = match remote.get(&key) {
            Some(r) => {
                let (len, digest) = hash_file(&f.path)?;
                r.size == len && r.sha256 == hex(&digest)
            }
            None => false,
        };
        if same {
            unchanged += 1;
            if public && remote.get(&key).is_some_and(|r| !r.public) {
                publish.push(key);
            }
        } else {
            uploads.push((key, f.path.clone()));
        }
    }
    let local_keys: std::collections::HashSet<String> =
        files.iter().map(|f| format!("{prefix}{}", f.rel)).collect();
    let extra: Vec<&Info> = remote
        .values()
        .filter(|r| !local_keys.contains(&r.key))
        .collect();

    if dry_run {
        for (key, _) in &uploads {
            println!("would upload {key}");
        }
        for key in &publish {
            println!("would make {key} public");
        }
        if delete_extra {
            for r in &extra {
                println!("would delete {}", r.key);
            }
        }
        println!(
            "Dry run: {} to upload, {unchanged} unchanged{}.",
            uploads.len(),
            if delete_extra {
                format!(", {} to delete", extra.len())
            } else {
                String::new()
            }
        );
        return Ok(());
    }

    let store = Arc::new(store);
    let mut set = tokio::task::JoinSet::new();
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT));
    for (key, path) in uploads.iter().cloned() {
        let (store, sem) = (Arc::clone(&store), Arc::clone(&sem));
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            match store
                .put_retrying(&path, &key, public.then_some(true), None)
                .await
            {
                Ok(_) => (key, None),
                Err(e) => (key, Some(format!("{e:#}"))),
            }
        });
    }
    let mut failed = 0usize;
    let mut uploaded = 0usize;
    while let Some(done) = set.join_next().await {
        match done {
            Ok((key, None)) => {
                uploaded += 1;
                println!("Uploaded {key}.");
            }
            Ok((key, Some(e))) => {
                failed += 1;
                eprintln!("Failed {key}: {e}");
            }
            Err(e) => {
                failed += 1;
                eprintln!("Failed: {e}");
            }
        }
    }

    for key in &publish {
        match store.set_public(key, true).await {
            Ok(_) => println!("Made {key} public."),
            Err(e) => {
                failed += 1;
                eprintln!("Failed to make {key} public: {e:#}");
            }
        }
    }

    let mut deleted = 0usize;
    if delete_extra && !extra.is_empty() {
        println!("Not in {dir}:");
        for r in &extra {
            println!("  {}", r.key);
        }
        let q = format!(
            "Delete these {} object{} from the {}?",
            extra.len(),
            if extra.len() == 1 { "" } else { "s" },
            store.slot()
        );
        // Deleting from live always asks, even with -y.
        let ok = if store.live {
            if yes {
                println!("Deleting from live asks even with -y.");
            }
            confirm(&q)
        } else {
            yes || confirm(&q)
        };
        if ok {
            for r in &extra {
                if delete(&store, &r.key).await? {
                    deleted += 1;
                    println!("Deleted {}.", r.key);
                }
            }
        } else {
            println!("Nothing deleted.");
        }
    }
    println!(
        "{uploaded} uploaded, {unchanged} unchanged{}{}.",
        if delete_extra {
            format!(", {deleted} deleted")
        } else {
            String::new()
        },
        if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        }
    );
    if failed > 0 {
        bail!(
            "{failed} file{} failed to upload",
            if failed == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_runs_as_many_uploads_as_the_server_admits_per_slot() {
        let server = include_str!("../../../crates/server/src/files/mod.rs");
        assert!(
            server.contains(&format!(
                "pub const SLOT_UPLOADS: usize = {MAX_CONCURRENT};"
            )),
            "MAX_CONCURRENT differs from SLOT_UPLOADS in crates/server/src/files/mod.rs"
        );
    }

    #[test]
    fn retry_after_is_honoured_within_bounds() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let with = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(RETRY_AFTER, HeaderValue::from_str(v).expect("value"));
            retry_after(&h)
        };
        assert_eq!(with("5"), Duration::from_secs(5));
        assert_eq!(with("3600"), MAX_RETRY_AFTER);
        assert_eq!(with("Wed, 21 Oct 2015 07:28:00 GMT"), DEFAULT_RETRY_AFTER);
        assert_eq!(retry_after(&HeaderMap::new()), DEFAULT_RETRY_AFTER);
    }

    #[test]
    fn keys_and_paths() {
        assert_eq!(put_key("a/b", Path::new("x.png")).expect("key"), "a/b");
        assert_eq!(
            put_key("photos/", Path::new("dir/x.png")).expect("key"),
            "photos/x.png"
        );
        assert_eq!(default_local("a/b/c.txt").expect("local"), "c.txt");
        assert!(default_local("a/").is_err());
        assert!(default_local("a/..").is_err());
        assert_eq!(url_path("a b/c?d#é"), "a%20b/c%3Fd%23%C3%A9");
        assert_eq!(human_size(10), "10 B");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(256 * 1024 * 1024), "256.0 MiB");
    }

    #[test]
    fn scan_skips_dotfiles_and_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path();
        std::fs::create_dir_all(p.join("a/b")).expect("dirs");
        std::fs::create_dir_all(p.join(".git")).expect("dirs");
        std::fs::write(p.join("a/b/c.txt"), "c").expect("write");
        std::fs::write(p.join("top"), "t").expect("write");
        std::fs::write(p.join(".env"), "x").expect("write");
        std::fs::write(p.join(".git/HEAD"), "x").expect("write");
        #[cfg(unix)]
        std::os::unix::fs::symlink(p.join("top"), p.join("link")).expect("symlink");
        let (files, skipped) = scan(p).expect("scan");
        let rels: Vec<_> = files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, ["a/b/c.txt", "top"]);
        #[cfg(unix)]
        assert_eq!(skipped, [".env", ".git", "link"]);
    }

    #[test]
    fn hashing_matches_sha256() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f = dir.path().join("x");
        std::fs::write(&f, "hello").expect("write");
        let (len, digest) = hash_file(&f).expect("hash");
        assert_eq!(len, 5);
        assert_eq!(
            hex(&digest),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
