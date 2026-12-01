//! `promote`, `rollback`, `releases`, `diff`, `release` and `preview ...`:
//! the preview → live flow and the release history, with the deploy key.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::bail;
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::PreviewCommand;
use crate::http::{Api, Body, Token};
use crate::project::{CREDS, Config, DEPLOY_KEY_VAR, deploy_key, load_config, load_creds};
use crate::ui::prompt;

/// The project's config and a deploy-key client for its site.
pub fn deploy_api() -> anyhow::Result<(Config, Api)> {
    let cfg = load_config()?;
    let Some(key) = deploy_key(&load_creds()?) else {
        bail!(
            "no deploy key in {CREDS} or {DEPLOY_KEY_VAR}; run `singlepage init` (new site) or `singlepage rotate-key` (existing site) to issue one"
        );
    };
    let api = Api::new(&cfg.endpoint, Token::Deploy, key);
    Ok((cfg, api))
}

#[derive(Debug, Clone, Deserialize)]
pub struct Git {
    pub commit: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub id: u64,
    pub created_at: i64,
    pub source: String,
    pub restored_from: Option<u64>,
    pub message: Option<String>,
    pub git: Option<Git>,
    pub files: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub id: u64,
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// `+ added`, `~ changed`, `- removed`, sorted by path.
    fn lines(&self) -> Vec<String> {
        let mut all: Vec<(&str, char)> = Vec::new();
        all.extend(self.added.iter().map(|p| (p.as_str(), '+')));
        all.extend(self.changed.iter().map(|p| (p.as_str(), '~')));
        all.extend(self.removed.iter().map(|p| (p.as_str(), '-')));
        all.sort();
        all.into_iter().map(|(p, c)| format!("  {c} {p}")).collect()
    }

    fn print(&self, none: &str) {
        if self.is_empty() {
            println!("  {none}");
        }
        for l in self.lines() {
            println!("{l}");
        }
    }
}

/// The file changes between two manifests.
pub fn diff(from: &Manifest, to: &Manifest) -> Changes {
    let mut c = Changes::default();
    for (path, f) in &to.files {
        match from.files.get(path) {
            None => c.added.push(path.clone()),
            Some(old) if old.sha256 != f.sha256 => c.changed.push(path.clone()),
            Some(_) => {}
        }
    }
    c.removed = from
        .files
        .keys()
        .filter(|p| !to.files.contains_key(*p))
        .cloned()
        .collect();
    c
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct List {
    current: Option<u64>,
    live_dirty: bool,
    releases: Vec<Summary>,
}

#[derive(Debug, Deserialize)]
struct Outcome {
    release: Option<Summary>,
    target: Option<Summary>,
    changes: Changes,
    /// Live's access mode before and after (servers without private sites
    /// leave it out).
    #[serde(default)]
    access: Option<AccessChange>,
    /// Promote: the migrations that ran (or, dry, will run) on live.
    #[serde(default)]
    migrations: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct AccessChange {
    before: String,
    after: String,
}

impl AccessChange {
    fn changes(&self) -> bool {
        self.before != self.after
    }

    fn makes_public(&self) -> bool {
        self.changes() && self.after == "public"
    }

    fn makes_private(&self) -> bool {
        self.changes() && self.after == "link"
    }

    /// The summary line for a change of access, if there is one.
    fn line(&self) -> Option<String> {
        if !self.changes() {
            return None;
        }
        let note = if self.makes_public() {
            ": anyone with the URL can open it"
        } else {
            ""
        };
        let mut after = crate::access::label(&self.after);
        if self.makes_public() {
            after = after.to_uppercase();
        }
        Some(format!(
            "  Access: {} → {after}{note}",
            crate::access::label(&self.before)
        ))
    }
}

/// Print an access change, and whether it needs asking even with `-y`
/// (making a site public does).
fn show_access(change: Option<&AccessChange>) -> bool {
    let Some(c) = change else {
        return false;
    };
    if let Some(line) = c.line() {
        println!("{line}");
    }
    c.makes_public()
}

/// After a change to private: the link, since a fresh browser now gets a 401.
async fn print_link_if_private(
    api: &Api,
    cfg: &Config,
    change: Option<&AccessChange>,
) -> anyhow::Result<()> {
    if change.is_some_and(AccessChange::makes_private) {
        println!(
            "  Live is now private. Link: {}",
            crate::access::link(api, &cfg.site, false).await?
        );
    }
    Ok(())
}

/// `-y` skips the question, except for one that makes the site public.
fn approved(question: &str, yes: bool, makes_public: bool) -> bool {
    if yes && !makes_public {
        return true;
    }
    if yes {
        println!("This makes the site public, so it asks even with -y.");
    }
    confirm(question)
}

/// `v<id>`.
fn v(id: u64) -> String {
    format!("v{id}")
}

/// "just now", "5m ago", "3h ago", "2d ago".
pub fn age(created_ms: i64, now_ms: i64) -> String {
    let s = (now_ms - created_ms).max(0) / 1000;
    match s {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `promote` / `rollback ← v4` / `snapshot` / `baseline`.
fn source(s: &Summary) -> String {
    match (s.source.as_str(), s.restored_from) {
        ("rollback", Some(from)) => format!("rollback ← {}", v(from)),
        (other, _) => other.to_owned(),
    }
}

/// `abc1234` or `abc1234+` (uncommitted changes), short.
fn commit(s: &Summary) -> String {
    s.git
        .as_ref()
        .map(|g| {
            let short: String = g.commit.chars().take(7).collect();
            if g.dirty { format!("{short}+") } else { short }
        })
        .unwrap_or_default()
}

/// One line describing a release: `v4 (promote, 3h ago, abc1234, "msg")`.
fn describe(s: &Summary, now: i64) -> String {
    let mut parts = vec![source(s), age(s.created_at, now)];
    let c = commit(s);
    if !c.is_empty() {
        parts.push(c);
    }
    if let Some(m) = &s.message {
        parts.push(format!("\"{m}\""));
    }
    format!("{} ({})", v(s.id), parts.join(", "))
}

/// The commit of the working tree, when it is a git work tree and git is
/// installed; `None` otherwise (that's not an error).
pub fn git_info() -> Option<serde_json::Value> {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let commit = run(&["rev-parse", "HEAD"])?.trim().to_owned();
    if commit.is_empty() || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let status = run(&["status", "--porcelain"])?;
    Some(serde_json::json!({ "commit": commit, "dirty": !status.trim().is_empty() }))
}

/// Ask `question [y/N]`; true only for yes.
/// Ask a yes/no question; anything but y / yes is no.
pub fn confirm(question: &str) -> bool {
    matches!(
        prompt(&format!("{question} [y/N]"))
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("y" | "yes")
    )
}

async fn list(api: &Api, cfg: &Config) -> anyhow::Result<List> {
    api.call(Method::GET, &[&cfg.site, "releases"], Body::None)
        .await?
        .json()
}

async fn manifest(api: &Api, cfg: &Config, id: u64) -> anyhow::Result<Manifest> {
    let res = api
        .call(
            Method::GET,
            &[&cfg.site, "releases", &id.to_string()],
            Body::None,
        )
        .await?;
    if res.status == StatusCode::NOT_FOUND {
        bail!(
            "there is no release {} (`singlepage releases` lists them)",
            v(id)
        );
    }
    res.json()
}

// --- promote ------------------------------------------------------------------------

pub async fn promote(message: Option<String>, yes: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let path = [cfg.site.as_str(), "promote"];
    let dry: Outcome = match api
        .call(
            Method::POST,
            &path,
            Body::Json(serde_json::json!({ "dryRun": true })),
        )
        .await?
    {
        r if r.status == StatusCode::CONFLICT => {
            let msg = r.error_message();
            if msg.contains("no preview") {
                bail!("{msg}; run `singlepage watch` to deploy one");
            }
            bail!("{msg}");
        }
        r => r.json()?,
    };
    println!("Promoting the preview of \"{}\" to live:", cfg.site);
    dry.changes.print("no file changes");
    if !dry.migrations.is_empty() {
        println!("Migrations to run on live's database first:");
        for m in &dry.migrations {
            println!("  migrations/{m}");
        }
    }
    let makes_public = show_access(dry.access.as_ref());
    if !approved("Promote?", yes, makes_public) {
        bail!("not promoted");
    }
    let mut body = serde_json::json!({});
    if let Some(m) = message {
        body["message"] = m.into();
    }
    if let Some(g) = git_info() {
        body["git"] = g;
    }
    let out: Outcome = api
        .call(Method::POST, &path, Body::Json(body))
        .await?
        .json()?;
    for m in &out.migrations {
        println!("✓ Ran migrations/{m} on live");
    }
    let release = out.release.map(|r| r.id).unwrap_or_default();
    println!("✓ Released {} to {}", v(release), cfg.site_url()?);
    print_link_if_private(&api, &cfg, out.access.as_ref()).await?;
    println!("  `singlepage rollback` puts the previous release back.");
    Ok(())
}

// --- rollback -----------------------------------------------------------------------

pub async fn rollback(to: Option<u64>, yes: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let path = [cfg.site.as_str(), "rollback"];
    let mut body = serde_json::json!({});
    if let Some(id) = to {
        body["to"] = id.into();
    }
    let mut dry_body = body.clone();
    dry_body["dryRun"] = true.into();
    let dry: Outcome = match api.call(Method::POST, &path, Body::Json(dry_body)).await? {
        r if r.status == StatusCode::CONFLICT => bail!("{}", r.error_message()),
        r if r.status == StatusCode::NOT_FOUND && to.is_some() => {
            bail!("{} (`singlepage releases` lists them)", r.error_message())
        }
        r => r.json()?,
    };
    let now = now_ms();
    let Some(target) = dry.target else {
        bail!("unexpected response from the server");
    };
    println!(
        "Rolling \"{}\" back to {}:",
        cfg.site,
        describe(&target, now)
    );
    dry.changes.print("no file changes");
    let makes_public = show_access(dry.access.as_ref());
    if list(&api, &cfg).await?.live_dirty {
        println!(
            "warning: live has changes that aren't in any release (from `watch --live`); rolling back discards them. `singlepage release` records them first."
        );
    }
    println!("KV data, the SQL database (schema included) and .env are not rolled back.");
    if !approved("Roll back?", yes, makes_public) {
        bail!("not rolled back");
    }
    let out: Outcome = api
        .call(Method::POST, &path, Body::Json(body))
        .await?
        .json()?;
    let release = out.release.map(|r| r.id).unwrap_or_default();
    println!(
        "✓ Live is now {} (restored from {}).",
        v(release),
        v(target.id)
    );
    print_link_if_private(&api, &cfg, out.access.as_ref()).await?;
    Ok(())
}

// --- releases / diff / release -----------------------------------------------------------

pub async fn releases(show: Option<u64>) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    if let Some(id) = show {
        let m = manifest(&api, &cfg, id).await?;
        let width = m
            .files
            .values()
            .map(|f| f.size.to_string().len())
            .max()
            .unwrap_or(1);
        println!("{} has {} file(s):", v(m.id), m.files.len());
        for (path, f) in &m.files {
            println!("  {:>width$}  {path}", f.size);
        }
        return Ok(());
    }
    let l = list(&api, &cfg).await?;
    if l.releases.is_empty() {
        println!(
            "No releases yet for \"{}\". `singlepage promote` makes the first.",
            cfg.site
        );
        return Ok(());
    }
    let now = now_ms();
    let rows: Vec<[String; 6]> = l
        .releases
        .iter()
        .map(|r| {
            [
                if Some(r.id) == l.current {
                    "*".into()
                } else {
                    " ".into()
                },
                v(r.id),
                age(r.created_at, now),
                source(r),
                commit(r),
                r.message.clone().unwrap_or_default(),
            ]
        })
        .collect();
    let headers = ["", "RELEASE", "WHEN", "SOURCE", "COMMIT", "MESSAGE"];
    let widths: Vec<usize> = (0..6)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([headers[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: [&str; 6]| {
        let mut out = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i == 5 {
                out.push_str(c);
            } else {
                let pad = widths[i] - c.chars().count();
                out.push_str(c);
                out.push_str(&" ".repeat(pad + 2));
            }
        }
        out.trim_end().to_owned()
    };
    println!("{}", line(headers));
    for r in &rows {
        println!("{}", line([&r[0], &r[1], &r[2], &r[3], &r[4], &r[5]]));
    }
    if l.live_dirty {
        println!();
        println!(
            "Live has changes that aren't in any release (from `watch --live`). `singlepage release` records them."
        );
    }
    Ok(())
}

pub async fn diff_releases(a: u64, b: Option<u64>) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let b = match b {
        Some(b) => b,
        None => match list(&api, &cfg).await?.current {
            Some(c) => c,
            None => bail!("there are no releases yet"),
        },
    };
    let (from, to) = (
        manifest(&api, &cfg, a).await?,
        manifest(&api, &cfg, b).await?,
    );
    println!("{} → {}:", v(a), v(b));
    diff(&from, &to).print("no file changes");
    Ok(())
}

pub async fn release(message: Option<String>) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let mut body = serde_json::json!({});
    if let Some(m) = message {
        body["message"] = m.into();
    }
    if let Some(g) = git_info() {
        body["git"] = g;
    }
    #[derive(Deserialize)]
    struct Recorded {
        release: Summary,
    }
    let r: Recorded = api
        .call(Method::POST, &[&cfg.site, "releases"], Body::Json(body))
        .await?
        .json()?;
    println!(
        "✓ Recorded live as {} ({} file(s)).",
        v(r.release.id),
        r.release.files
    );
    Ok(())
}

// --- preview ------------------------------------------------------------------------

/// The preview's private link (`rotate`: a new one; earlier links stop working).
pub async fn preview_link(api: &Api, cfg: &Config, rotate: bool) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Link {
        url: String,
    }
    let body = serde_json::json!({ "rotate": rotate });
    let link: Link = api
        .call(
            Method::POST,
            &[&cfg.site, "preview", "link"],
            Body::Json(body),
        )
        .await?
        .json()?;
    Ok(link.url)
}

pub async fn preview(cmd: PreviewCommand) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    match cmd {
        PreviewCommand::Url { rotate } => {
            let url = preview_link(&api, &cfg, rotate).await?;
            if rotate {
                eprintln!("Issued a new preview link; earlier links and cookies no longer work.");
            }
            println!("{url}");
        }
        PreviewCommand::Reset { from_live } => {
            let body = serde_json::json!({ "fromLive": from_live });
            api.call(
                Method::POST,
                &[&cfg.site, "preview", "reset"],
                Body::Json(body),
            )
            .await?
            .check()?;
            if from_live {
                println!(
                    "✓ Reset the preview of \"{}\" to a copy of live (code, KV and SQL).",
                    cfg.site
                );
            } else {
                println!("✓ Emptied the preview of \"{}\".", cfg.site);
            }
            println!("  `singlepage watch` deploys your files to it again.");
        }
        PreviewCommand::Delete => {
            api.call(Method::DELETE, &[&cfg.site, "preview"], Body::None)
                .await?
                .check()?;
            println!(
                "✓ Deleted the preview of \"{}\". Live is untouched.",
                cfg.site
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: u64, files: &[(&str, &str)]) -> Manifest {
        Manifest {
            id,
            files: files
                .iter()
                .map(|(p, h)| {
                    (
                        (*p).to_owned(),
                        FileEntry {
                            sha256: (*h).to_owned(),
                            size: 1,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn diffs_manifests() {
        let a = m(
            1,
            &[("public/a", "1"), ("public/b", "2"), ("server/x.js", "3")],
        );
        let b = m(
            2,
            &[("public/a", "1"), ("public/b", "9"), ("cron/j.js", "4")],
        );
        let c = diff(&a, &b);
        assert_eq!(c.added, ["cron/j.js"]);
        assert_eq!(c.changed, ["public/b"]);
        assert_eq!(c.removed, ["server/x.js"]);
        assert_eq!(
            c.lines(),
            ["  + cron/j.js", "  ~ public/b", "  - server/x.js"]
        );
        assert!(diff(&a, &a).is_empty());
    }

    #[test]
    fn access_changes() {
        let c = |b: &str, a: &str| AccessChange {
            before: b.into(),
            after: a.into(),
        };
        assert_eq!(c("public", "public").line(), None);
        assert_eq!(
            c("public", "link").line().as_deref(),
            Some("  Access: public → private (link only)")
        );
        assert_eq!(
            c("link", "public").line().as_deref(),
            Some("  Access: private (link only) → PUBLIC: anyone with the URL can open it")
        );
        assert!(c("link", "public").makes_public());
        assert!(!c("public", "public").makes_public());
        assert!(c("public", "link").makes_private());
        assert!(approved("q", true, false));
    }

    #[test]
    fn ages() {
        let min = 60_000;
        assert_eq!(age(0, 59_999), "just now");
        assert_eq!(age(0, 5 * min), "5m ago");
        assert_eq!(age(0, 3 * 60 * min), "3h ago");
        assert_eq!(age(0, 49 * 60 * min), "2d ago");
        assert_eq!(age(10, 0), "just now");
    }

    #[test]
    fn describes_releases() {
        let s = Summary {
            id: 8,
            created_at: 0,
            source: "rollback".into(),
            restored_from: Some(4),
            message: Some("launch".into()),
            git: Some(Git {
                commit: "abcdef1234".into(),
                dirty: true,
            }),
            files: 3,
        };
        assert_eq!(
            describe(&s, 0),
            "v8 (rollback ← v4, just now, abcdef1+, \"launch\")"
        );
    }
}
