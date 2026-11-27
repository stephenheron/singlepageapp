//! Who may see a live site: everyone, or only holders of its link.
//!
//! The mode is `"access"` in live's `singlepage.json` (`"public"`, the
//! default, or `"link"`), so it ships with the site's code through promote,
//! rollback and `watch --live`. A preview's own `singlepage.json` never
//! counts: previews have their own gate ([`crate::preview`]).
//!
//! A private site is behind a [`LinkGate`]: a link from
//! `POST /api/sites/<name>/access/link` sets the `sp_access` cookie, and
//! `Authorization: Bearer <token>` also gets in (scripts, `curl`). Everyone
//! else gets a 401. The token generation lives in the site's meta, not in the
//! file, so rolling back never brings back a link that was rotated away; it
//! is also bumped whenever live goes from public to private, so a link from
//! an earlier private spell doesn't come back to life.
//!
//! Every response of a private site carries `X-Robots-Tag: noindex` and a
//! `Cache-Control` that includes `private`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use url::Url;

use crate::http::{self, Res};
use crate::link_gate::{self, LinkGate, Verdict};
use crate::state::AppState;
use crate::storage::Storage;

/// A private site's link gate.
pub static GATE: LinkGate = LinkGate {
    tag: "access",
    param: "__access",
    cookie: "sp_access",
    secure_cookie: "__Host-sp_access",
    generation_meta: "access_generation",
    accepts_bearer: true,
};

/// Who may see a live site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Public,
    Link,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Public => "public",
            Mode::Link => "link",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "public" => Some(Mode::Public),
            "link" => Some(Mode::Link),
            _ => None,
        }
    }
}

impl serde::Serialize for Mode {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// The error for an `access` value that isn't one of the modes.
pub const INVALID: &str = "'access' must be \"public\" or \"link\"";

/// Upload check for a `singlepage.json` body: an `access` key, when the body
/// is a JSON object that has one, must name a mode. Anything else passes (a
/// file that isn't a JSON object is accepted as before, and makes the site
/// private while it is live: see [`mode_of`]).
pub fn validate(bytes: &[u8]) -> Result<(), &'static str> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice(bytes) else {
        return Ok(());
    };
    match map.get("access") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::String(s)) if Mode::parse(s).is_some() => Ok(()),
        Some(_) => Err(INVALID),
    }
}

/// The mode a `singlepage.json` body asks for; `None` is no file. Fails
/// closed: a file that isn't a JSON object, or an unknown value, is private.
pub fn mode_of(bytes: Option<&[u8]>) -> Mode {
    let Some(bytes) = bytes else {
        return Mode::Public;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice(bytes) else {
        return Mode::Link;
    };
    match map.get("access") {
        None | Some(serde_json::Value::Null) => Mode::Public,
        Some(serde_json::Value::String(s)) => Mode::parse(s).unwrap_or(Mode::Link),
        Some(_) => Mode::Link,
    }
}

/// The mode of the `singlepage.json` in `slot_dir` (fails closed when it
/// exists but can't be read).
pub fn read_mode(slot_dir: &Path) -> Mode {
    match std::fs::read(slot_dir.join("singlepage.json")) {
        Ok(bytes) => mode_of(Some(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Mode::Public,
        Err(_) => Mode::Link,
    }
}

/// Each live site's mode, so the request path never reads the file.
/// Reloaded wherever live's `singlepage.json` changes.
pub struct AccessIndex {
    sites_dir: PathBuf,
    modes: RwLock<HashMap<String, Mode>>,
}

impl AccessIndex {
    pub fn new(sites_dir: PathBuf) -> AccessIndex {
        AccessIndex {
            sites_dir,
            modes: RwLock::new(HashMap::new()),
        }
    }

    /// Read every site's mode (server boot).
    pub fn load_all(&self) {
        let loaded: HashMap<String, Mode> = crate::sites::list(&self.sites_dir)
            .into_iter()
            .map(|site| {
                let mode = read_mode(&self.sites_dir.join(&site));
                (site, mode)
            })
            .collect();
        *self.modes.write().unwrap_or_else(|e| e.into_inner()) = loaded;
    }

    /// A live site's mode (read from disk the first time it is asked for).
    pub fn mode(&self, site: &str) -> Mode {
        if let Some(m) = self
            .modes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(site)
        {
            return *m;
        }
        let mode = read_mode(&self.sites_dir.join(site));
        self.modes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(site.to_owned(), mode);
        mode
    }

    /// Live's `singlepage.json` changed: re-read it. Going from public to
    /// private rotates the link. Blocking (it may write the site's meta).
    pub fn reload(&self, storage: &Storage, site: &str) -> Mode {
        let mode = read_mode(&self.sites_dir.join(site));
        let before = self
            .modes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(site.to_owned(), mode);
        if before == Some(Mode::Public)
            && mode == Mode::Link
            && let Err(e) = GATE.rotate(storage, site)
        {
            eprintln!("access: rotating {site}'s link failed: {e}");
        }
        mode
    }

    /// The site is gone.
    pub fn forget(&self, site: &str) {
        self.modes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(site);
    }
}

/// The 401: a short page for a browser, the usual JSON error otherwise.
/// It says nothing about the site (not even its title).
fn denied(headers: &HeaderMap) -> Res {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    let mut res = if wants_html {
        http::typed(
            StatusCode::UNAUTHORIZED,
            "text/html; charset=utf-8",
            PRIVATE_PAGE,
        )
    } else {
        http::error(
            StatusCode::UNAUTHORIZED,
            "this site is private: open it with a link from its owner",
        )
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

const PRIVATE_PAGE: &str = "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>Private site</title><style>body{font:16px/1.5 system-ui,sans-serif;\
max-width:32rem;margin:20vh auto;padding:0 1.5rem;color:#222}\
@media (prefers-color-scheme:dark){body{background:#111;color:#ddd}}</style></head>\
<body><h1>This site is private</h1><p>Ask its owner for a link.</p></body></html>\n";

/// Gate a request to a private live site: `None` lets it through, `Some` is
/// the response to send instead (the redirect that sets the cookie, or a 401).
pub async fn gate(
    state: &AppState,
    name: &str,
    url: &Url,
    headers: &HeaderMap,
    https: bool,
) -> Option<Res> {
    match GATE.check(state, name, url, headers, https).await {
        Verdict::Allow => None,
        Verdict::Respond(res) => Some(res),
        Verdict::Deny => Some(denied(headers)),
    }
}

/// What every response of a private site carries: `noindex`, and a
/// `Cache-Control` no shared cache may store (`private` added unless it is
/// already `private` or `no-store`; `public` dropped).
pub fn mark_private(res: Res) -> Res {
    let mut res = link_gate::noindex(res);
    let current = res
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let value = private_cache_control(current.as_deref());
    if let Ok(v) = HeaderValue::from_str(&value) {
        res.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    res
}

fn private_cache_control(current: Option<&str>) -> String {
    let directives: Vec<&str> = current
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("public"))
        .collect();
    let already = directives.iter().any(|d| {
        let name = d.split('=').next().unwrap_or("").trim();
        name.eq_ignore_ascii_case("private") || name.eq_ignore_ascii_case("no-store")
    });
    if already {
        directives.join(", ")
    } else {
        std::iter::once("private")
            .chain(directives)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_fail_closed() {
        assert_eq!(mode_of(None), Mode::Public);
        assert_eq!(mode_of(Some(b"{}")), Mode::Public);
        assert_eq!(mode_of(Some(br#"{"access":null}"#)), Mode::Public);
        assert_eq!(mode_of(Some(br#"{"access":"public"}"#)), Mode::Public);
        assert_eq!(mode_of(Some(br#"{"access":"link"}"#)), Mode::Link);
        assert_eq!(mode_of(Some(br#"{"access":"secret"}"#)), Mode::Link);
        assert_eq!(mode_of(Some(br#"{"access":true}"#)), Mode::Link);
        assert_eq!(mode_of(Some(b"{ not json")), Mode::Link);
        assert_eq!(mode_of(Some(b"[]")), Mode::Link);
    }

    #[test]
    fn uploads_reject_only_bad_access_values() {
        assert!(validate(b"{}").is_ok());
        assert!(validate(b"{ not json").is_ok());
        assert!(validate(br#"{"access":"link","cron":{}}"#).is_ok());
        assert!(validate(br#"{"access":"public"}"#).is_ok());
        assert_eq!(validate(br#"{"access":"Link"}"#), Err(INVALID));
        assert_eq!(validate(br#"{"access":{"mode":"link"}}"#), Err(INVALID));
    }

    #[test]
    fn cache_control_becomes_private() {
        assert_eq!(private_cache_control(None), "private");
        assert_eq!(private_cache_control(Some("no-cache")), "private, no-cache");
        assert_eq!(
            private_cache_control(Some("public, max-age=60")),
            "private, max-age=60"
        );
        assert_eq!(private_cache_control(Some("no-store")), "no-store");
        assert_eq!(
            private_cache_control(Some("private, max-age=5")),
            "private, max-age=5"
        );
    }
}
