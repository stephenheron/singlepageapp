//! Static files from `sites/<site>/public/`, with the shared client injected
//! into HTML pages.
//!
//! - `/dir/` serves `dir/index.html`; `/dir` redirects to `/dir/` when that
//!   index exists; otherwise `/name` serves `name.html`.
//! - A path with no file is left to the site's routes ([`crate::routes`]),
//!   then to its `404.html` ([`not_found_page`]); see [`crate::app`].
//! - Every representation carries a strong `ETag` (files also `Last-Modified`)
//!   and `Cache-Control: no-cache`, so browsers keep a copy but revalidate
//!   each use; `If-None-Match` / `If-Modified-Since` answer 304.
//! - Single-range `Range` requests on GET (honouring `If-Range`), HTML
//!   included: an HTML page's length, ETag and ranges are those of the page
//!   as served, client tag included.
//! - A GET of an HTML page answered 200 or 304 counts as a page load
//!   ([`crate::stats`]), named by the file under `public/`.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use url::Url;

use crate::http::{self, Res};
use crate::mime;
use crate::state::AppState;
use crate::stats::Kind;

/// Tag inserted into every served HTML page (its `src` is [`crate::inject::INJECT_PATH`]).
pub const INJECT_TAG: &str = r#"<script type="module" src="/__inject.js"></script>"#;

/// Where a request path points inside the site's `public/` directory.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    /// Relative path under `public/`; `dir` when the URL path ended in `/`
    /// (the path then already names `index.html`).
    File { rel: PathBuf, dir: bool },
    /// A decoded `..` would climb out of `public/` (`403 Forbidden`).
    Escapes,
}

/// Why a request path can't name a file (`400 Bad Request`).
#[derive(Debug, PartialEq, Eq)]
pub enum BadPath {
    Encoding,
    NulByte,
}

/// Percent-decode the URL path (so `%2F` is a separator and an encoded `..`
/// climbs), map a trailing `/` to `index.html`, and resolve `.` / `..`
/// segments without leaving `public/`. Backslashes are ordinary characters.
pub fn resolve_file_path(pathname: &str) -> Result<Resolved, BadPath> {
    let decoded = http::percent_decode(pathname).map_err(|_| BadPath::Encoding)?;
    if decoded.contains('\0') {
        return Err(BadPath::NulByte);
    }
    let mut segments: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Ok(Resolved::Escapes);
                }
            }
            name => segments.push(name),
        }
    }
    let dir = decoded.ends_with('/');
    if dir {
        segments.push("index.html");
    }
    Ok(Resolved::File {
        rel: segments.iter().collect(),
        dir,
    })
}

/// Insert the client tag before the first `</body>` (ASCII case-insensitive),
/// or append it when there is none. Works on bytes, so pages that aren't
/// valid UTF-8 are passed through untouched apart from the tag.
pub fn inject_client(html: &[u8]) -> Vec<u8> {
    const CLOSE: &[u8] = b"</body>";
    let at = html
        .windows(CLOSE.len())
        .position(|w| w.eq_ignore_ascii_case(CLOSE));
    let mut out = Vec::with_capacity(html.len() + INJECT_TAG.len() + 1);
    match at {
        Some(at) => {
            out.extend_from_slice(&html[..at]);
            out.extend_from_slice(INJECT_TAG.as_bytes());
            out.push(b'\n');
            out.extend_from_slice(&html[at..]);
        }
        None => {
            out.extend_from_slice(html);
            out.extend_from_slice(INJECT_TAG.as_bytes());
        }
    }
    out
}

/// UTF-8 text with a leading BOM dropped and invalid sequences replaced by
/// U+FFFD (request bodies and site files read as text).
pub fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Serve `url`'s path from the site's `public/` directory for a GET or HEAD;
/// `None` when nothing there answers it.
pub async fn serve_static(
    state: &AppState,
    site: &str,
    method: &Method,
    headers: &HeaderMap,
    url: &Url,
) -> Option<Res> {
    let (rel, dir) = match resolve_file_path(url.path()) {
        Ok(Resolved::File { rel, dir }) => (rel, dir),
        Ok(Resolved::Escapes) => return Some(http::error(StatusCode::FORBIDDEN, "forbidden")),
        Err(BadPath::Encoding) => {
            return Some(http::error(
                StatusCode::BAD_REQUEST,
                "malformed percent-encoding in path",
            ));
        }
        Err(BadPath::NulByte) => {
            return Some(http::error(
                StatusCode::BAD_REQUEST,
                "path contains a NUL byte",
            ));
        }
    };
    let public = state.site_dir(site).join("public");
    let path = public.join(&rel);
    match tokio::fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => {
            return Some(serve_file(state, site, &rel, &path, &meta, method, headers).await);
        }
        // `/dir` names a directory with an index: send the browser to `/dir/`
        // so relative links in the page resolve inside it.
        Ok(meta) if meta.is_dir() && !dir => {
            let has_index = tokio::fs::metadata(path.join("index.html"))
                .await
                .is_ok_and(|m| m.is_file());
            if has_index {
                return Some(redirect_to_dir(url));
            }
        }
        _ => {}
    }
    // `/about` serves `about.html`.
    if !dir && rel.file_name().is_some() {
        let mut name = rel.into_os_string();
        name.push(".html");
        let rel = PathBuf::from(name);
        return serve_public_file(state, site, &rel, method, headers).await;
    }
    None
}

/// Serve the file `rel` under the site's `public/` for a GET or HEAD (a
/// route's target); `None` when there is no such file.
pub async fn serve_public_file(
    state: &AppState,
    site: &str,
    rel: &Path,
    method: &Method,
    headers: &HeaderMap,
) -> Option<Res> {
    let path = state.site_dir(site).join("public").join(rel);
    let meta = tokio::fs::metadata(&path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(serve_file(state, site, rel, &path, &meta, method, headers).await)
}

/// The site's own not-found page, `public/404.html`, with status 404 and the
/// client tag; `None` when the site has none. Never cached or counted as a
/// page load.
pub async fn not_found_page(state: &AppState, site: &str, method: &Method) -> Option<Res> {
    let path = state.site_dir(site).join("public").join("404.html");
    let bytes = tokio::fs::read(&path).await.ok()?;
    let page = inject_client(&bytes);
    let length = page.len();
    let mut res = http::typed(
        StatusCode::NOT_FOUND,
        "text/html; charset=utf-8",
        if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(page)
        },
    );
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    Some(res)
}

/// The response for the existing file `path` (`rel` under `public/`).
async fn serve_file(
    state: &AppState,
    site: &str,
    rel: &Path,
    path: &Path,
    meta: &std::fs::Metadata,
    method: &Method,
    headers: &HeaderMap,
) -> Res {
    let modified = meta.modified().ok();
    if mime::is_html(path) {
        return match tokio::fs::read(path).await {
            Ok(bytes) => {
                let page = Bytes::from(inject_client(&bytes));
                let rep = Representation {
                    content_type: HeaderValue::from_static("text/html; charset=utf-8"),
                    etag: content_etag(&page),
                    last_modified: modified,
                    cache_control: HeaderValue::from_static("no-cache"),
                };
                let res = rep.respond_bytes(page, method, headers);
                // A page load: a GET that showed the page (a 304 still did).
                if method == Method::GET
                    && matches!(res.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
                {
                    let name = rel.to_string_lossy();
                    state
                        .stats()
                        .record(site, Kind::Page, &name, Duration::ZERO, false);
                }
                res
            }
            Err(e) => http::internal_error(&format!("reading {}: {e}", path.display())),
        };
    }

    let rep = Representation {
        content_type: mime::content_type(path),
        etag: file_etag(meta.len(), modified),
        last_modified: modified,
        cache_control: HeaderValue::from_static("no-cache"),
    };
    match rep.respond_file(path, meta.len(), method, headers).await {
        Ok(res) => res,
        Err(e) => http::internal_error(&format!("reading {}: {e}", path.display())),
    }
}

/// 301 from `/dir` to `/dir/`, keeping the query.
fn redirect_to_dir(url: &Url) -> Res {
    let mut location = format!("{}/", url.path());
    if let Some(q) = url.query() {
        location.push('?');
        location.push_str(q);
    }
    let mut res = Res::new(Body::empty());
    *res.status_mut() = StatusCode::MOVED_PERMANENTLY;
    // A serialised URL path and query are always valid header text.
    if let Ok(v) = HeaderValue::try_from(location) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    res
}

/// A strong validator for a file served verbatim: its size and modification
/// time (a deploy rewrites the file, so both change with the content).
fn file_etag(size: u64, modified: Option<SystemTime>) -> String {
    let nanos = modified
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("\"{size:x}-{nanos:x}\"")
}

/// A strong validator from the bytes themselves (pages built in memory).
pub fn content_etag(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// What is known about one response body before sending it.
pub struct Representation {
    pub content_type: HeaderValue,
    /// Quoted strong entity tag.
    pub etag: String,
    pub last_modified: Option<SystemTime>,
    pub cache_control: HeaderValue,
}

impl Representation {
    /// `If-None-Match` (weak comparison, `*` matches) or, without it,
    /// `If-Modified-Since` at one-second resolution.
    fn not_modified(&self, headers: &HeaderMap) -> bool {
        if let Some(inm) = headers.get(header::IF_NONE_MATCH) {
            let Ok(inm) = inm.to_str() else {
                return false;
            };
            let ours = weak_tag(&self.etag);
            return inm
                .split(',')
                .map(str::trim)
                .any(|t| t == "*" || weak_tag(t) == ours);
        }
        let (Some(since), Some(modified)) = (
            headers
                .get(header::IF_MODIFIED_SINCE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| httpdate::parse_http_date(v).ok()),
            self.last_modified,
        ) else {
            return false;
        };
        truncate_to_secs(modified) <= since
    }

    /// RFC 9110 §13.2.2's first steps: `If-Match` (strong comparison; `*`
    /// matches any representation) or, without it, `If-Unmodified-Since`.
    /// `true` when the condition fails (412). Static files ignore these;
    /// stored objects (`crate::files_route`) check them.
    pub fn precondition_failed(&self, headers: &HeaderMap) -> bool {
        if let Some(im) = headers.get(header::IF_MATCH) {
            let Ok(im) = im.to_str() else {
                return true;
            };
            return !im
                .split(',')
                .map(str::trim)
                .any(|t| t == "*" || t == self.etag);
        }
        let (Some(since), Some(modified)) = (
            headers
                .get(header::IF_UNMODIFIED_SINCE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| httpdate::parse_http_date(v).ok()),
            self.last_modified,
        ) else {
            return false;
        };
        truncate_to_secs(modified) > since
    }

    /// Whether a `Range` may be honoured: no `If-Range`, or one that matches
    /// this representation exactly (strong ETag, or the `Last-Modified` date).
    fn range_allowed(&self, headers: &HeaderMap) -> bool {
        let Some(v) = headers.get(header::IF_RANGE) else {
            return true;
        };
        let Ok(v) = v.to_str().map(str::trim) else {
            return false;
        };
        if v.starts_with('"') {
            return v == self.etag;
        }
        match (httpdate::parse_http_date(v), self.last_modified) {
            (Ok(date), Some(modified)) => truncate_to_secs(modified) == date,
            _ => false,
        }
    }

    pub fn base(&self, status: StatusCode, body: Body) -> Res {
        let mut res = Res::new(body);
        *res.status_mut() = status;
        let h = res.headers_mut();
        if let Ok(v) = HeaderValue::try_from(self.etag.as_str()) {
            h.insert(header::ETAG, v);
        }
        if let Some(m) = self.last_modified
            && let Ok(v) = HeaderValue::try_from(httpdate::fmt_http_date(m))
        {
            h.insert(header::LAST_MODIFIED, v);
        }
        h.insert(header::CACHE_CONTROL, self.cache_control.clone());
        res
    }

    /// The range to send of a body of `size` bytes; `None` for a 304.
    fn plan(&self, method: &Method, headers: &HeaderMap, size: u64) -> Option<ByteRange> {
        if self.not_modified(headers) {
            return None;
        }
        let range = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            Some(v) if method == Method::GET && self.range_allowed(headers) => parse_range(v, size),
            _ => ByteRange::Full,
        };
        Some(range)
    }

    pub fn finish(&self, range: ByteRange, size: u64, body: Body) -> Res {
        let (status, length) = match range {
            ByteRange::Full => (StatusCode::OK, size),
            ByteRange::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, end - start + 1),
            ByteRange::Unsatisfiable => (StatusCode::RANGE_NOT_SATISFIABLE, 0),
        };
        let mut res = self.base(status, body);
        let h = res.headers_mut();
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        match range {
            ByteRange::Full => {
                h.insert(header::CONTENT_TYPE, self.content_type.clone());
            }
            ByteRange::Partial { start, end } => {
                h.insert(header::CONTENT_TYPE, self.content_type.clone());
                h.insert(
                    header::CONTENT_RANGE,
                    header_value(format!("bytes {start}-{end}/{size}")),
                );
            }
            ByteRange::Unsatisfiable => {
                h.insert(
                    header::CONTENT_RANGE,
                    header_value(format!("bytes */{size}")),
                );
            }
        }
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        res
    }

    /// Respond with in-memory bytes.
    pub fn respond_bytes(&self, bytes: Bytes, method: &Method, headers: &HeaderMap) -> Res {
        let size = bytes.len() as u64;
        let Some(range) = self.plan(method, headers, size) else {
            return self.base(StatusCode::NOT_MODIFIED, Body::empty());
        };
        let body = match range {
            _ if *method == Method::HEAD => Body::empty(),
            // Bounds were checked against `size` by parse_range.
            ByteRange::Partial { start, end } => {
                Body::from(bytes.slice(start as usize..=end as usize))
            }
            ByteRange::Full => Body::from(bytes),
            ByteRange::Unsatisfiable => Body::empty(),
        };
        self.finish(range, size, body)
    }

    /// Respond with (part of) the file at `path`, streamed.
    async fn respond_file(
        &self,
        path: &Path,
        size: u64,
        method: &Method,
        headers: &HeaderMap,
    ) -> io::Result<Res> {
        self.respond_with(size, method, headers, |start, len| async move {
            let mut file = tokio::fs::File::open(path).await?;
            if start > 0 {
                file.seek(SeekFrom::Start(start)).await?;
            }
            Ok(Body::from_stream(ReaderStream::new(file.take(len))))
        })
        .await
    }

    /// Respond with (part of) a body of `size` bytes that `open(start, len)`
    /// streams; it is called only when bytes are sent (not for a HEAD, a
    /// 304 or a 416).
    pub async fn respond_with<F, Fut>(
        &self,
        size: u64,
        method: &Method,
        headers: &HeaderMap,
        open: F,
    ) -> io::Result<Res>
    where
        F: FnOnce(u64, u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Body>>,
    {
        let Some(range) = self.plan(method, headers, size) else {
            return Ok(self.base(StatusCode::NOT_MODIFIED, Body::empty()));
        };
        let body = match range {
            _ if *method == Method::HEAD => Body::empty(),
            ByteRange::Partial { start, end } => open(start, end - start + 1).await?,
            ByteRange::Full => open(0, size).await?,
            ByteRange::Unsatisfiable => Body::empty(),
        };
        Ok(self.finish(range, size, body))
    }
}

/// An entity tag without its weakness prefix (for weak comparison).
fn weak_tag(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// HTTP dates have one-second resolution.
fn truncate_to_secs(t: SystemTime) -> SystemTime {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => UNIX_EPOCH + std::time::Duration::from_secs(d.as_secs()),
        Err(_) => t,
    }
}

fn header_value(s: String) -> HeaderValue {
    // Only ever digits, spaces and `bytes-*/`, which are always valid.
    HeaderValue::try_from(s).unwrap_or_else(|_| HeaderValue::from_static(""))
}

/// The outcome of a `Range` header against a body of known size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// No (usable) range: send everything with 200.
    Full,
    /// Inclusive byte offsets, `end < size`: 206.
    Partial { start: u64, end: u64 },
    /// 416 with `Content-Range: bytes */<size>`.
    Unsatisfiable,
}

/// A single `bytes=` range (RFC 9110 §14.1.2). Multiple ranges, other units
/// and malformed specs are ignored (the whole body is sent).
pub fn parse_range(value: &str, size: u64) -> ByteRange {
    let Some((unit, spec)) = value.trim().split_once('=') else {
        return ByteRange::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return ByteRange::Full;
    };
    let number = |s: &str| -> Option<Option<u64>> {
        let s = s.trim();
        if s.is_empty() {
            return Some(None);
        }
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse::<u64>().ok().map(Some)
    };
    let (Some(first), Some(last)) = (number(first), number(last)) else {
        return ByteRange::Full;
    };
    match (first, last) {
        (None, None) => ByteRange::Full,
        (None, Some(0)) => ByteRange::Unsatisfiable,
        (None, Some(_)) if size == 0 => ByteRange::Full,
        (None, Some(n)) => ByteRange::Partial {
            start: size.saturating_sub(n),
            end: size - 1,
        },
        (Some(start), _) if start >= size => ByteRange::Unsatisfiable,
        (Some(start), None) => ByteRange::Partial {
            start,
            end: size - 1,
        },
        (Some(start), Some(end)) if start > end => ByteRange::Full,
        (Some(start), Some(end)) => ByteRange::Partial {
            start,
            end: end.min(size - 1),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(p: &str, dir: bool) -> Result<Resolved, BadPath> {
        Ok(Resolved::File {
            rel: PathBuf::from(p),
            dir,
        })
    }

    #[test]
    fn path_resolution() {
        let r = resolve_file_path;
        assert_eq!(r("/"), file("index.html", true));
        assert_eq!(r("/a/b.css"), file("a/b.css", false));
        assert_eq!(r("/sub/"), file("sub/index.html", true));
        assert_eq!(r("/sub"), file("sub", false));
        assert_eq!(r("/space%20name.txt"), file("space name.txt", false));
        assert_eq!(r("/sub%2Ffile.txt"), file("sub/file.txt", false));
        assert_eq!(r("/sub%2F.."), file("", false));
        assert_eq!(r("/sub%2F..%2F"), file("index.html", true));
        assert_eq!(r("/a%5Cb"), file("a\\b", false));
        assert_eq!(r("/caf%C3%A9"), file("café", false));
        assert_eq!(r("/..%2F.env"), Ok(Resolved::Escapes));
        assert_eq!(r("/..%2f..%2foutside.txt"), Ok(Resolved::Escapes));
        assert_eq!(r("/%2E%2E%2Fpublic2/x"), Ok(Resolved::Escapes));
        assert_eq!(r("/%zz"), Err(BadPath::Encoding));
        assert_eq!(r("/%4"), Err(BadPath::Encoding));
        assert_eq!(r("/%FF"), Err(BadPath::Encoding));
        assert_eq!(r("/a%00b"), Err(BadPath::NulByte));
    }

    #[test]
    fn injection() {
        let tag = INJECT_TAG;
        let inject = |s: &str| String::from_utf8(inject_client(s.as_bytes())).expect("utf8");
        assert_eq!(inject("<body>x</body>"), format!("<body>x{tag}\n</body>"));
        assert_eq!(inject("<p>x</p>"), format!("<p>x</p>{tag}"));
        assert_eq!(inject("</body></body>"), format!("{tag}\n</body></body>"));
        assert_eq!(inject("<BODY>x</BODY>"), format!("<BODY>x{tag}\n</BODY>"));
        assert_eq!(inject("<body>x</Body >"), format!("<body>x</Body >{tag}"));
        assert_eq!(inject(""), tag);
        // Bytes that aren't UTF-8 pass through.
        assert_eq!(
            inject_client(b"\xFF</body>"),
            [b"\xFF".as_slice(), tag.as_bytes(), b"\n</body>"].concat()
        );
    }

    #[test]
    fn text_decoding() {
        assert_eq!(decode_text(b"\xEF\xBB\xBF<p>"), "<p>");
        assert_eq!(decode_text(b"a\xFF\xFEb"), "a\u{FFFD}\u{FFFD}b");
        assert_eq!(decode_text(b"\xEF\xBB\xBF\xEF\xBB\xBFx"), "\u{FEFF}x"); // only one BOM
    }

    #[test]
    fn ranges() {
        use ByteRange::*;
        let r = |v| parse_range(v, 20);
        assert_eq!(r("bytes=2-5"), Partial { start: 2, end: 5 });
        assert_eq!(r("bytes=-5"), Partial { start: 15, end: 19 });
        assert_eq!(r("bytes=15-"), Partial { start: 15, end: 19 });
        assert_eq!(r("bytes=19-100"), Partial { start: 19, end: 19 });
        assert_eq!(r("bytes=-50"), Partial { start: 0, end: 19 });
        assert_eq!(r("BYTES = 1 - 2"), Partial { start: 1, end: 2 });
        assert_eq!(
            r("bytes=0-18446744073709551615"),
            Partial { start: 0, end: 19 }
        );
        for unsat in [
            "bytes=20-",
            "bytes=25-30",
            "bytes=-0",
            "bytes=18446744073709551615-",
        ] {
            assert_eq!(r(unsat), Unsatisfiable, "{unsat}");
        }
        for full in [
            "bytes=5-2",
            "bytes=0-1,3-4",
            "bytes=abc",
            "items=0-1",
            "bytes=-",
            "bytes=--1",
            "bytes=1-2-3",
            "bytes=+1-2",
            "bytes=1.5-3",
            "bytes=",
            "bytes",
            "bytesx=1-2",
            "bytes=99999999999999999999-",
            "",
        ] {
            assert_eq!(r(full), Full, "{full}");
        }
        assert_eq!(parse_range("bytes=0-", 0), Unsatisfiable);
        assert_eq!(parse_range("bytes=-1", 0), Full);
    }

    #[test]
    fn conditional_requests() {
        let modified = UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_500);
        let rep = Representation {
            content_type: HeaderValue::from_static("text/plain; charset=utf-8"),
            etag: "\"abc\"".into(),
            last_modified: Some(modified),
            cache_control: HeaderValue::from_static("no-cache"),
        };
        let h = |pairs: &[(&'static str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.insert(*k, HeaderValue::from_str(v).expect("hv"));
            }
            m
        };
        let date = httpdate::fmt_http_date(modified);
        let earlier = httpdate::fmt_http_date(modified - std::time::Duration::from_secs(5));
        assert!(rep.not_modified(&h(&[("if-none-match", "\"abc\"")])));
        assert!(rep.not_modified(&h(&[("if-none-match", "\"x\", W/\"abc\"")])));
        assert!(rep.not_modified(&h(&[("if-none-match", "*")])));
        assert!(!rep.not_modified(&h(&[("if-none-match", "\"x\"")])));
        assert!(rep.not_modified(&h(&[("if-modified-since", &date)])));
        assert!(!rep.not_modified(&h(&[("if-modified-since", &earlier)])));
        // If-None-Match wins over If-Modified-Since.
        assert!(!rep.not_modified(&h(&[
            ("if-none-match", "\"x\""),
            ("if-modified-since", &date)
        ])));
        assert!(!rep.not_modified(&h(&[("if-modified-since", "yesterday")])));

        assert!(!rep.precondition_failed(&h(&[])));
        assert!(!rep.precondition_failed(&h(&[("if-match", "\"x\", \"abc\"")])));
        assert!(!rep.precondition_failed(&h(&[("if-match", "*")])));
        assert!(rep.precondition_failed(&h(&[("if-match", "W/\"abc\"")])));
        assert!(rep.precondition_failed(&h(&[("if-match", "\"x\"")])));
        assert!(!rep.precondition_failed(&h(&[("if-unmodified-since", &date)])));
        assert!(rep.precondition_failed(&h(&[("if-unmodified-since", &earlier)])));
        // If-Match wins over If-Unmodified-Since.
        assert!(!rep.precondition_failed(&h(&[
            ("if-match", "\"abc\""),
            ("if-unmodified-since", &earlier)
        ])));

        assert!(rep.range_allowed(&h(&[])));
        assert!(rep.range_allowed(&h(&[("if-range", "\"abc\"")])));
        assert!(!rep.range_allowed(&h(&[("if-range", "W/\"abc\"")])));
        assert!(rep.range_allowed(&h(&[("if-range", &date)])));
        assert!(!rep.range_allowed(&h(&[("if-range", &earlier)])));
    }
}
