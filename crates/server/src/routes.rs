//! Routes: the `routes` map in a site's `singlepage.json`, which answers
//! paths that no file in `public/` does.
//!
//! ```json
//! "routes": {
//!   "/posts/*": "public/posts/index.html",
//!   "/feed.xml": "server/feed.ts",
//!   "/latest": { "redirect": "/posts/", "status": 302 }
//! }
//! ```
//!
//! - A pattern is a path (`/latest`; a trailing slash on either side is
//!   ignored) or a prefix ending in `/*` (`/posts/*` matches `/posts` and
//!   everything below it; `/*` matches every path). An exact pattern wins
//!   over a prefix, and a longer prefix over a shorter one.
//! - A target is a file under `public/` (served as if it had been asked for),
//!   a server function (`server/<name>`, any source extension: it runs the
//!   deployed `server/<name>.js`), or a redirect (`status` 301, 302, 303, 307
//!   or 308; 302 when left out).
//!
//! Patterns the platform answers itself (`/__...`, `/api`, `/up`,
//! `/internal/allow_domain`) are refused when the file is uploaded.
//!
//! Each slot (live, preview) has its own file and so its own routes. They
//! are cached per site key and re-read when the file's size or modification
//! time changes, so every way the file can change (upload, promote,
//! rollback, preview reset) is picked up without a hook.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use axum::http::{HeaderValue, StatusCode};

use crate::http;

/// The most routes one site may declare (each miss scans the prefixes).
pub const MAX_ROUTES: usize = 200;

/// What a matched route answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A file, relative to `public/`.
    File(PathBuf),
    /// A site-relative script, e.g. `server/feed.js`.
    Function(String),
    Redirect {
        location: HeaderValue,
        status: StatusCode,
    },
}

/// A site's parsed routes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Routes {
    /// Exact patterns, without their trailing slash (`/` is `""`).
    exact: HashMap<String, Target>,
    /// Prefix patterns without their `/*` (`/*` is `""`), longest first.
    prefixes: Vec<(String, Target)>,
}

impl Routes {
    /// The routes of a `singlepage.json` body. A body that isn't a JSON
    /// object, or has no `routes`, has none; `Err` says what is wrong with
    /// the first invalid route.
    pub fn parse(bytes: &[u8]) -> Result<Routes, String> {
        let Ok(serde_json::Value::Object(config)) = serde_json::from_slice(bytes) else {
            return Ok(Routes::default());
        };
        let map = match config.get("routes") {
            None | Some(serde_json::Value::Null) => return Ok(Routes::default()),
            Some(serde_json::Value::Object(map)) => map,
            Some(_) => return Err("'routes' must be an object of path: target".into()),
        };
        if map.len() > MAX_ROUTES {
            return Err(format!("'routes' has more than {MAX_ROUTES} entries"));
        }
        let mut routes = Routes::default();
        for (pattern, target) in map {
            let target = parse_target(target).map_err(|why| format!("route {pattern:?}: {why}"))?;
            let duplicate =
                match parse_pattern(pattern).map_err(|why| format!("route {pattern:?}: {why}"))? {
                    Pattern::Exact(path) => routes.exact.insert(path, target).is_some(),
                    Pattern::Prefix(prefix) => {
                        let seen = routes.prefixes.iter().any(|(p, _)| *p == prefix);
                        routes.prefixes.push((prefix, target));
                        seen
                    }
                };
            if duplicate {
                return Err(format!(
                    "route {pattern:?}: the same path is declared twice (a trailing slash is ignored)"
                ));
            }
        }
        routes
            .prefixes
            .sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
        Ok(routes)
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.prefixes.is_empty()
    }

    /// The route for a URL pathname (still percent-encoded).
    pub fn find(&self, pathname: &str) -> Option<&Target> {
        if self.is_empty() {
            return None;
        }
        let decoded = http::percent_decode(pathname).ok()?;
        let path = decoded.trim_end_matches('/');
        self.exact.get(path).or_else(|| {
            self.prefixes
                .iter()
                .find(|(prefix, _)| {
                    path.strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
                .map(|(_, target)| target)
        })
    }
}

/// Upload check for a `singlepage.json` body: its `routes`, if any, must be
/// valid.
pub fn validate(bytes: &[u8]) -> Result<(), String> {
    Routes::parse(bytes).map(|_| ())
}

enum Pattern {
    Exact(String),
    Prefix(String),
}

fn parse_pattern(pattern: &str) -> Result<Pattern, String> {
    if !pattern.starts_with('/') {
        return Err("a route's path must start with '/'".into());
    }
    if pattern.contains(['?', '#']) {
        return Err("a route's path can't contain '?' or '#'".into());
    }
    let (path, prefix) = match pattern.strip_suffix("/*") {
        Some(prefix) => (prefix, true),
        None => (pattern, false),
    };
    if path.contains('*') {
        return Err("'*' is only allowed as a final '/*'".into());
    }
    let path = path.trim_end_matches('/');
    // What the server answers before a site's own paths (crate::app).
    let first = path.split('/').nth(1).unwrap_or("");
    if first.starts_with("__")
        || first == "api"
        || path == "/up"
        || path == "/internal/allow_domain"
    {
        return Err("this path is reserved by the platform".into());
    }
    Ok(if prefix {
        Pattern::Prefix(path.to_owned())
    } else {
        Pattern::Exact(path.to_owned())
    })
}

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// Source extensions the CLI bundles to `.js`.
const SCRIPT_EXTENSIONS: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

fn parse_target(target: &serde_json::Value) -> Result<Target, String> {
    const FORMS: &str = "a target is \"public/<file>\", \"server/<function>\" or { \"redirect\": \"<url>\", \"status\": 301 }";
    match target {
        serde_json::Value::String(s) => {
            if let Some(file) = s.strip_prefix("public/") {
                Ok(Target::File(plain_path(file)?.iter().collect()))
            } else if let Some(script) = s.strip_prefix("server/") {
                let mut segments = plain_path(script)?;
                let last = segments.pop().unwrap_or_default();
                let name = match last.rsplit_once('.') {
                    Some((stem, ext)) if !stem.is_empty() && SCRIPT_EXTENSIONS.contains(&ext) => {
                        stem
                    }
                    _ => last,
                };
                segments.push(name);
                Ok(Target::Function(format!(
                    "server/{}.js",
                    segments.join("/")
                )))
            } else {
                Err(FORMS.into())
            }
        }
        serde_json::Value::Object(map) => {
            if map.keys().any(|k| k != "redirect" && k != "status") {
                return Err(FORMS.into());
            }
            let Some(serde_json::Value::String(to)) = map.get("redirect") else {
                return Err(FORMS.into());
            };
            let absolute = to.starts_with("https://") || to.starts_with("http://");
            if !(to.starts_with('/') || absolute) {
                return Err("a redirect goes to a path ('/...') or an http(s) URL".into());
            }
            let location = HeaderValue::try_from(to.as_str())
                .map_err(|_| "the redirect URL contains characters a header can't".to_owned())?;
            let status = match map.get("status") {
                None | Some(serde_json::Value::Null) => StatusCode::FOUND,
                Some(v) => v
                    .as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| REDIRECT_STATUSES.contains(n))
                    .and_then(|n| StatusCode::from_u16(n).ok())
                    .ok_or("a redirect's status is 301, 302, 303, 307 or 308")?,
            };
            Ok(Target::Redirect { location, status })
        }
        _ => Err(FORMS.into()),
    }
}

/// The segments of a `/`-separated relative path that names a file: none of
/// them empty, `.` or `..`.
fn plain_path(path: &str) -> Result<Vec<&str>, String> {
    let segments: Vec<&str> = path.split('/').collect();
    let plain = segments
        .iter()
        .all(|s| !s.is_empty() && *s != "." && *s != ".." && !s.contains(['\0', '\\']));
    if plain {
        Ok(segments)
    } else {
        Err(format!("{path:?} is not a plain file path"))
    }
}

/// What a cached parse was made from: the file's modification time and size.
type Stamp = (Option<SystemTime>, u64);

/// Every site's routes, by site key.
#[derive(Default)]
pub struct RouteIndex {
    cache: RwLock<HashMap<String, (Stamp, Arc<Routes>)>>,
    none: Arc<Routes>,
}

impl RouteIndex {
    pub fn new() -> RouteIndex {
        RouteIndex::default()
    }

    /// The routes of the `singlepage.json` in `site_dir` (the slot's
    /// directory). A file that is missing has none; neither has one whose
    /// routes are invalid (uploads refuse those, so it was put there another
    /// way), which is reported on stderr once per version of the file.
    pub async fn get(&self, key: &str, site_dir: &Path) -> Arc<Routes> {
        let path = site_dir.join("singlepage.json");
        let Ok(meta) = tokio::fs::metadata(&path).await else {
            self.forget(key);
            return Arc::clone(&self.none);
        };
        let stamp: Stamp = (meta.modified().ok(), meta.len());
        if let Some((cached, routes)) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            && *cached == stamp
        {
            return Arc::clone(routes);
        }
        let routes = match tokio::fs::read(&path).await {
            Ok(bytes) => Routes::parse(&bytes).unwrap_or_else(|why| {
                eprintln!("routes: ignoring {key}'s routes: {why}");
                Routes::default()
            }),
            Err(_) => Routes::default(),
        };
        let routes = Arc::new(routes);
        self.cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), (stamp, Arc::clone(&routes)));
        routes
    }

    fn forget(&self, key: &str) {
        let cached = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key);
        if cached {
            self.cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes(json: &str) -> Routes {
        Routes::parse(json.as_bytes()).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    fn file(p: &str) -> Target {
        Target::File(PathBuf::from(p))
    }

    fn function(p: &str) -> Target {
        Target::Function(p.to_owned())
    }

    #[test]
    fn matching() {
        let r = routes(
            r#"{"routes":{
                "/posts/*": "public/posts/index.html",
                "/posts/new": "server/editor.ts",
                "/posts/drafts/*": "server/drafts",
                "/feed/": {"redirect": "/feed.xml", "status": 301},
                "/café": "public/cafe.html",
                "/*": "public/index.html"
            }}"#,
        );
        let post = file("posts/index.html");
        assert_eq!(r.find("/posts/hello"), Some(&post));
        assert_eq!(r.find("/posts/a/b/"), Some(&post));
        assert_eq!(r.find("/posts"), Some(&post));
        assert_eq!(r.find("/posts/"), Some(&post));
        // Exact beats prefix; the longer prefix beats the shorter.
        assert_eq!(r.find("/posts/new"), Some(&function("server/editor.js")));
        assert_eq!(r.find("/posts/new/"), Some(&function("server/editor.js")));
        assert_eq!(
            r.find("/posts/drafts/x"),
            Some(&function("server/drafts.js"))
        );
        assert_eq!(
            r.find("/feed"),
            Some(&Target::Redirect {
                location: HeaderValue::from_static("/feed.xml"),
                status: StatusCode::MOVED_PERMANENTLY,
            })
        );
        // A prefix ends at a segment boundary.
        assert_eq!(r.find("/postscript"), Some(&file("index.html")));
        assert_eq!(r.find("/"), Some(&file("index.html")));
        // The path is decoded before matching.
        assert_eq!(r.find("/caf%C3%A9"), Some(&file("cafe.html")));
        assert_eq!(r.find("/posts%2Fnew"), Some(&function("server/editor.js")));
        assert_eq!(r.find("/%zz"), None);

        let none = routes(r#"{"routes":{"/a/*":"public/a.html"}}"#);
        assert_eq!(none.find("/b"), None);
        assert_eq!(none.find("/ab"), None);
        assert_eq!(none.find("/"), None);
    }

    #[test]
    fn targets() {
        let r = routes(
            r#"{"routes":{
                "/a": "server/api/feed.xml",
                "/b": "server/x.d.ts",
                "/c": "server/.js",
                "/d": {"redirect": "https://example.com/x?y=1"},
                "/e": "public/data/a.json"
            }}"#,
        );
        assert_eq!(r.find("/a"), Some(&function("server/api/feed.xml.js")));
        assert_eq!(r.find("/b"), Some(&function("server/x.d.js")));
        assert_eq!(r.find("/c"), Some(&function("server/.js.js")));
        assert_eq!(
            r.find("/d"),
            Some(&Target::Redirect {
                location: HeaderValue::from_static("https://example.com/x?y=1"),
                status: StatusCode::FOUND,
            })
        );
        assert_eq!(r.find("/e"), Some(&file("data/a.json")));
    }

    #[test]
    fn files_without_routes_have_none() {
        for json in [
            "{}",
            r#"{"routes":null}"#,
            r#"{"routes":{}}"#,
            "[]",
            "not json",
            "",
        ] {
            assert!(routes(json).is_empty(), "{json}");
        }
    }

    #[test]
    fn invalid_routes_say_why() {
        let forms = "a target is \"public/<file>\", \"server/<function>\" or { \"redirect\": \"<url>\", \"status\": 301 }";
        let reserved = "this path is reserved by the platform";
        for (routes, why) in [
            (
                r#"[]"#,
                "'routes' must be an object of path: target".to_owned(),
            ),
            (
                r#"{"posts": "public/a.html"}"#,
                r#"route "posts": a route's path must start with '/'"#.to_owned(),
            ),
            (
                r#"{"/a?x": "public/a.html"}"#,
                r#"route "/a?x": a route's path can't contain '?' or '#'"#.to_owned(),
            ),
            (
                r#"{"/a/*/b": "public/a.html"}"#,
                r#"route "/a/*/b": '*' is only allowed as a final '/*'"#.to_owned(),
            ),
            (
                r#"{"/a*": "public/a.html"}"#,
                r#"route "/a*": '*' is only allowed as a final '/*'"#.to_owned(),
            ),
            (
                r#"{"/__fn/x": "public/a.html"}"#,
                format!(r#"route "/__fn/x": {reserved}"#),
            ),
            (
                r#"{"/api/*": "server/api"}"#,
                format!(r#"route "/api/*": {reserved}"#),
            ),
            (
                r#"{"/up": "server/up"}"#,
                format!(r#"route "/up": {reserved}"#),
            ),
            (
                r#"{"/a": "/index.html"}"#,
                format!(r#"route "/a": {forms}"#),
            ),
            (r#"{"/a": 5}"#, format!(r#"route "/a": {forms}"#)),
            (
                r#"{"/a": {"redirect": "/b", "permanent": true}}"#,
                format!(r#"route "/a": {forms}"#),
            ),
            (
                r#"{"/a": "public/../.env"}"#,
                r#"route "/a": "../.env" is not a plain file path"#.to_owned(),
            ),
            (
                r#"{"/a": "server/"}"#,
                r#"route "/a": "" is not a plain file path"#.to_owned(),
            ),
            (
                r#"{"/a": {"redirect": "b"}}"#,
                r#"route "/a": a redirect goes to a path ('/...') or an http(s) URL"#.to_owned(),
            ),
            (
                r#"{"/a": {"redirect": "/b", "status": 200}}"#,
                r#"route "/a": a redirect's status is 301, 302, 303, 307 or 308"#.to_owned(),
            ),
            (
                r#"{"/a": "public/a.html", "/a/": "public/b.html"}"#,
                r#"route "/a/": the same path is declared twice (a trailing slash is ignored)"#
                    .to_owned(),
            ),
        ] {
            let json = format!(r#"{{"routes":{routes}}}"#);
            assert_eq!(Routes::parse(json.as_bytes()).err(), Some(why), "{routes}");
        }
        // Reserved names are whole segments.
        assert!(!routes(r#"{"routes":{"/apis": "server/a", "/upload": "server/a"}}"#).is_empty());
    }

    #[tokio::test]
    async fn the_index_follows_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index = RouteIndex::new();
        assert!(index.get("s", dir.path()).await.is_empty());
        let config = dir.path().join("singlepage.json");
        std::fs::write(&config, r#"{"routes":{"/a":"public/a.html"}}"#).expect("write");
        let first = index.get("s", dir.path()).await;
        assert_eq!(first.find("/a"), Some(&file("a.html")));
        // Unchanged: the same parse.
        assert!(Arc::ptr_eq(&first, &index.get("s", dir.path()).await));
        std::fs::write(&config, r#"{"routes":{"/bb":"public/b.html"}}"#).expect("write");
        let second = index.get("s", dir.path()).await;
        assert_eq!(second.find("/bb"), Some(&file("b.html")));
        assert_eq!(second.find("/a"), None);
        std::fs::remove_file(&config).expect("remove");
        assert!(index.get("s", dir.path()).await.is_empty());
    }
}
