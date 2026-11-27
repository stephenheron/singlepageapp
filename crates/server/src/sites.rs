//! Host → site resolution, the TLS `ask` gate and canonical-domain redirects.
//! A site's subdomain label must be a site name ([`is_site_name`]), the only
//! names site creation ever produces, or a preview key (`preview--<name>`);
//! anything else is not a site host.
//!
//! **Site keys.** Every subsystem keys its state on a string: storage, event
//! sockets, sandbox pools, cron, `.env`, identity and rate limits. A live
//! site's key is its name; its preview's key is [`preview_key`] (the preview
//! host's label), whose directory is `sites/<name>/preview/` ([`site_dir`]).
//! No site name contains `--`, so the two never collide.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{HeaderValue, Method, StatusCode, header};
use url::Url;

use crate::http::Res;
use crate::state::AppState;

/// `[a-z0-9-]+`: the character set `slugify` produces, which is every real site
/// name. Anything else is never a site.
pub fn is_slug(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The longest site name: a DNS label is at most 63 characters, and the
/// preview's label adds [`PREVIEW_PREFIX`].
pub const MAX_SITE_NAME_LEN: usize = 63 - PREVIEW_PREFIX.len();

/// What a preview key starts with, before the site's name.
pub const PREVIEW_PREFIX: &str = "preview--";

/// The preview slot's directory inside a site's directory.
pub const PREVIEW_DIR: &str = "preview";

/// A real site's name: slug-shaped, with no `--` (which `slugify` never
/// produces, and which preview keys use), at most [`MAX_SITE_NAME_LEN`]
/// characters. Names created before the cap existed may be longer; they
/// still name their sites, they just have no preview.
pub fn is_site_name(name: &str) -> bool {
    is_slug(name) && !name.contains("--") && !name.starts_with('-') && !name.ends_with('-')
}

/// The site key of `name`'s preview.
pub fn preview_key(name: &str) -> String {
    format!("{PREVIEW_PREFIX}{name}")
}

/// What a site key names: the site, and whether it is that site's preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteKey<'a> {
    pub name: &'a str,
    pub preview: bool,
}

impl<'a> SiteKey<'a> {
    /// Split a key. Doesn't validate the name.
    pub fn parse(key: &'a str) -> SiteKey<'a> {
        match key.strip_prefix(PREVIEW_PREFIX) {
            Some(name) => SiteKey {
                name,
                preview: true,
            },
            None => SiteKey {
                name: key,
                preview: false,
            },
        }
    }
}

/// True if `key` is a preview's key.
pub fn is_preview(key: &str) -> bool {
    SiteKey::parse(key).preview
}

/// True if `key` is a live site name or the preview key of one.
fn is_site_key(key: &str) -> bool {
    let k = SiteKey::parse(key);
    is_site_name(k.name) && (!k.preview || k.name.len() <= MAX_SITE_NAME_LEN)
}

/// The directory backing a site key: `sites/<name>/` for a site,
/// `sites/<name>/preview/` for its preview. Every path into a site goes
/// through here (see [`AppState::site_dir`]); callers pass site keys only.
pub fn site_dir(sites_dir: &Path, key: &str) -> PathBuf {
    let k = SiteKey::parse(key);
    let dir = sites_dir.join(k.name);
    if k.preview {
        dir.join(PREVIEW_DIR)
    } else {
        dir
    }
}

/// The sites in `sites_dir`: its subdirectories named like sites, sorted.
/// Previews are never listed (they live inside their sites).
/// Symlinks, stray files and other names (such as an interrupted
/// deletion's leftovers) are not sites. A missing or unreadable directory
/// has none.
pub fn list(sites_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(sites_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| is_site_name(n))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Prefix of a site directory being deleted. Never slug-shaped, so the
/// directory stops being a site the moment it is renamed.
const DELETING_PREFIX: &str = ".deleting-";

/// Delete a site's directory (files and databases) as one step: rename it
/// aside, then remove the renamed tree. A crash during the removal leaves a
/// leftover that is no longer a site, rather than a site with some of its
/// files or one of its databases gone; [`purge_deleted`] clears it at the
/// next start. A missing directory is not an error.
pub fn remove_site_dir(sites_dir: &Path, name: &str) -> io::Result<()> {
    remove_aside(sites_dir, &site_dir(sites_dir, name), name)
}

/// [`remove_site_dir`] for `name`'s preview: the live site is untouched.
pub fn remove_preview_dir(sites_dir: &Path, name: &str) -> io::Result<()> {
    remove_aside(
        sites_dir,
        &site_dir(sites_dir, &preview_key(name)),
        &format!("{name}-preview"),
    )
}

/// Rename `dir` to a deletion leftover in `sites_dir` (same filesystem),
/// then remove that.
fn remove_aside(sites_dir: &Path, dir: &Path, label: &str) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let aside = sites_dir.join(format!(
        "{DELETING_PREFIX}{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::rename(dir, &aside) {
        Ok(()) => std::fs::remove_dir_all(&aside),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Remove what interrupted deletions left in `sites_dir` (server start).
pub fn purge_deleted(sites_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(sites_dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let deleting = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(DELETING_PREFIX));
        if deleting
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && let Err(e) = std::fs::remove_dir_all(entry.path())
        {
            eprintln!("[sites] removing {}: {e}", entry.path().display());
        }
    }
}

/// `host.split(":")[0]`.
pub fn strip_port(host: &str) -> &str {
    host.split(':').next().unwrap_or("")
}

/// The site a `Host` header addresses: an active custom domain, or the single
/// label in front of `.<BASE_DOMAIN>`. `None` for the apex and for hosts that
/// aren't ours.
pub fn site_from_host(state: &AppState, host: Option<&str>) -> Option<String> {
    let host = host.filter(|h| !h.is_empty())?;
    let lower = strip_port(host).to_lowercase();
    let hostname = lower.strip_suffix('.').unwrap_or(&lower); // FQDN dot
    let base = state.config().base_domain.as_str();
    if hostname == base {
        return None;
    }
    if let Some(site) = state.domains().site_for_domain(hostname) {
        return Some(site);
    }
    let label = hostname.strip_suffix(base)?.strip_suffix('.')?;
    // A single label that is a site name or a preview key: dotted labels,
    // `.`, `%41` etc. are no site at all.
    is_site_key(label).then(|| label.to_owned())
}

/// True if the site key has a directory: the site's, or for a preview both
/// the site's and its `preview/`.
pub fn site_exists(state: &AppState, key: &str) -> bool {
    let k = SiteKey::parse(key);
    state.site_dir(k.name).is_dir() && (!k.preview || state.site_dir(key).is_dir())
}

/// The on-demand TLS `ask` gate: the apex, or a host that maps to an existing site.
pub fn is_known_host(state: &AppState, host: Option<&str>) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return false;
    };
    // Lowercased but, unlike site_from_host, not stripped of a trailing dot.
    let hostname = strip_port(host).to_lowercase();
    if hostname == state.config().base_domain {
        return true;
    }
    site_from_host(state, Some(&hostname)).is_some_and(|site| site_exists(state, &site))
}

/// 301 to the site's primary custom domain when a page load (GET/HEAD, not a
/// reserved `/__*` route) arrived on another host. `None` = serve here.
pub fn canonical_redirect(
    state: &AppState,
    method: &Method,
    url: &Url,
    host: &str,
    site: &str,
) -> Option<Res> {
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    if url.path().starts_with("/__") {
        return None;
    }
    let primary = state.domains().primary_domain(site)?;
    let lower = strip_port(host).to_lowercase();
    if lower.strip_suffix('.').unwrap_or(&lower) == primary {
        return None;
    }
    // `url.search`: empty for both "no query" and a bare "?".
    let query = url
        .query()
        .filter(|q| !q.is_empty())
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let location = format!("https://{primary}{}{query}", url.path());
    let mut res = Res::new(axum::body::Body::empty());
    *res.status_mut() = StatusCode::MOVED_PERMANENTLY;
    // Built from a validated hostname + a URL-serialised path, so always a valid header.
    if let Ok(v) = HeaderValue::from_str(&location) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    Some(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::ffi::OsString;
    use std::path::Path;

    fn state(base: &str, sites: &Path) -> AppState {
        let vars = [
            ("SINGLEPAGE_APP_TOKEN", OsString::from("t")),
            ("BASE_DOMAIN", OsString::from(base)),
            ("SINGLEPAGE_SITES_DIR", sites.as_os_str().to_owned()),
        ];
        let cfg = Config::from_lookup(
            |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()),
            Path::new("/"),
        )
        .expect("config");
        AppState::new(cfg)
    }

    #[test]
    fn host_parsing() {
        let s = state("localhost", Path::new("/nonexistent"));
        let site = |h: &str| site_from_host(&s, Some(h));
        assert_eq!(site("demo.localhost"), Some("demo".into()));
        assert_eq!(site("demo.localhost:3000"), Some("demo".into()));
        assert_eq!(site("DEMO.LocalHost."), Some("demo".into()));
        assert_eq!(site("demo.localhost.:3000"), Some("demo".into()));
        assert_eq!(site("a.b.localhost"), None);
        assert_eq!(site("..localhost"), None);
        assert_eq!(site("%41.localhost"), None);
        assert_eq!(site("a_b.localhost"), None);
        assert_eq!(site("my-site-2.localhost"), Some("my-site-2".into()));
        assert_eq!(
            site("preview--demo.localhost"),
            Some("preview--demo".into())
        );
        assert_eq!(
            site("Preview--Demo.localhost:3000"),
            Some("preview--demo".into())
        );
        assert_eq!(site("a--b.localhost"), None);
        assert_eq!(site("preview--a--b.localhost"), None);
        assert_eq!(site("preview--.localhost"), None);
        assert_eq!(site("preview---x.localhost"), None);
        assert_eq!(site("preview--preview--x.localhost"), None);
        assert_eq!(site("-x.localhost"), None);
        assert_eq!(site("localhost"), None);
        assert_eq!(site("LOCALHOST:1"), None);
        assert_eq!(site("localhost."), None);
        assert_eq!(site(".localhost"), None);
        assert_eq!(site("x..y.localhost"), None);
        assert_eq!(site("demolocalhost"), None);
        assert_eq!(site("example.com"), None);
        assert_eq!(site("[::1]:3000"), None);
        assert_eq!(site_from_host(&s, None), None);
        assert_eq!(site_from_host(&s, Some("")), None);
    }

    #[test]
    fn site_keys() {
        assert_eq!(
            SiteKey::parse("preview--shop"),
            SiteKey {
                name: "shop",
                preview: true
            }
        );
        assert_eq!(
            SiteKey::parse("shop"),
            SiteKey {
                name: "shop",
                preview: false
            }
        );
        assert_eq!(preview_key("shop"), "preview--shop");
        assert!(is_preview("preview--shop") && !is_preview("shop"));
        let root = Path::new("/s");
        assert_eq!(site_dir(root, "shop"), Path::new("/s/shop"));
        assert_eq!(
            site_dir(root, "preview--shop"),
            Path::new("/s/shop/preview")
        );
        assert!(is_site_name("a-b-2") && is_site_name(&"a".repeat(70)));
        for bad in ["", "a--b", "-a", "a-", "preview--a", "A", "a_b", "a.b"] {
            assert!(!is_site_name(bad), "{bad:?}");
        }
        // A preview's label must fit in 63 characters.
        assert!(is_site_key(&preview_key(&"a".repeat(MAX_SITE_NAME_LEN))));
        assert!(!is_site_key(&preview_key(
            &"a".repeat(MAX_SITE_NAME_LEN + 1)
        )));
        assert_eq!(preview_key(&"a".repeat(MAX_SITE_NAME_LEN)).len(), 63);
    }

    #[test]
    fn custom_base() {
        let s = state("example.com", Path::new("/nonexistent"));
        assert_eq!(
            site_from_host(&s, Some("shop.example.com")),
            Some("shop".into())
        );
        assert_eq!(site_from_host(&s, Some("shop.localhost")), None);
    }

    #[test]
    fn listing_and_deleting_sites() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for d in [
            "b-site",
            "a",
            "a/preview",
            "Not_A_Slug",
            "x--y",
            ".deleting-old-1-0/data",
        ] {
            std::fs::create_dir_all(root.join(d)).expect("mkdir");
        }
        std::fs::write(root.join("stray"), "").expect("write");
        assert_eq!(list(root), ["a", "b-site"]);
        assert!(list(&root.join("missing")).is_empty());

        std::fs::write(root.join("a/kept.txt"), "x").expect("write");
        remove_site_dir(root, "a").expect("remove");
        remove_site_dir(root, "a").expect("already gone");
        assert!(!root.join("a").exists());
        assert_eq!(list(root), ["b-site"]);
        std::fs::create_dir_all(root.join("b-site/preview/public")).expect("mkdir");
        remove_preview_dir(root, "b-site").expect("remove preview");
        remove_preview_dir(root, "b-site").expect("already gone");
        assert!(!root.join("b-site/preview").exists() && root.join("b-site").is_dir());

        purge_deleted(root);
        assert!(!root.join(".deleting-old-1-0").exists());
        assert!(root.join("Not_A_Slug").exists());
        assert!(root.join("b-site").exists());
    }

    #[test]
    fn known_hosts() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("demo")).expect("mkdir");
        std::fs::write(dir.path().join("plainfile"), "").expect("write");
        let s = state("localhost", dir.path());
        let known = |h: &str| is_known_host(&s, Some(h));
        assert!(known("localhost"));
        assert!(known("LOCALHOST:3000"));
        assert!(!known("localhost."));
        assert!(known("demo.localhost"));
        assert!(known("Demo.localhost."));
        assert!(!known("plainfile.localhost")); // a stray file is not a site
        assert!(!known("..localhost"));
        assert!(!known("a.demo.localhost"));
        assert!(!known("missing.localhost"));
        assert!(!known("demo.example.com"));
        assert!(!known("preview--demo.localhost")); // no preview yet
        std::fs::create_dir(dir.path().join("demo/preview")).expect("mkdir");
        assert!(known("preview--demo.localhost"));
        assert!(!known("preview--missing.localhost"));
        assert!(!is_known_host(&s, None));
        assert!(!known(""));
    }
}
