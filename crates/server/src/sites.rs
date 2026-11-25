//! Host → site resolution (`siteFromHost`, `isKnownHost`, `canonicalRedirect`
//! in `src/sites.ts`). These operate on the raw `Host` header string as the TS
//! does, with one deliberate difference: the TS accepts any label without `/`
//! or `..` (so `a.b.<base>` is site `a.b` and `..<base>` is site `.`, the
//! sites directory itself); here a subdomain label must be slug-shaped
//! ([`is_slug`]), the only names site creation ever produces.

use std::path::{Path, PathBuf};

use axum::http::{HeaderValue, Method, StatusCode, header};
use url::Url;

use crate::http::Res;
use crate::node_path;
use crate::state::AppState;

/// `[a-z0-9-]+`: the character set `slugify` produces, which is every real site
/// name. Anything else is never a site.
pub fn is_slug(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The directory backing a site key: `path.join(SITES_DIR, key)`. Every path
/// into a site goes through here (see [`AppState::site_dir`]).
pub fn site_dir(sites_dir: &Path, key: &str) -> PathBuf {
    node_path::join(sites_dir, key)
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
    // A single slug-shaped label (deliberately stricter than the TS, see the
    // module docs): dotted labels, `.`, `%41` etc. are no site at all.
    is_slug(label).then(|| label.to_owned())
}

/// True if `site` has anything (directory or file) on disk under the sites dir.
pub fn site_exists(state: &AppState, site: &str) -> bool {
    state.site_dir(site).exists()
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
/// Inert until phase 5 populates the domain index.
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
        // Deliberate fix: the TS gives sites "a.b", "." and "%41" here.
        assert_eq!(site("a.b.localhost"), None);
        assert_eq!(site("..localhost"), None);
        assert_eq!(site("%41.localhost"), None);
        assert_eq!(site("a_b.localhost"), None);
        assert_eq!(site("my-site-2.localhost"), Some("my-site-2".into()));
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
    fn custom_base() {
        let s = state("example.com", Path::new("/nonexistent"));
        assert_eq!(
            site_from_host(&s, Some("shop.example.com")),
            Some("shop".into())
        );
        assert_eq!(site_from_host(&s, Some("shop.localhost")), None);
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
        assert!(known("plainfile.localhost"));
        // Deliberate fix: the TS treats this as site ".", the sites dir itself.
        assert!(!known("..localhost"));
        assert!(!known("a.demo.localhost"));
        assert!(!known("missing.localhost"));
        assert!(!known("demo.example.com"));
        assert!(!is_known_host(&s, None));
        assert!(!known(""));
    }
}
