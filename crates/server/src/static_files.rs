//! Static files from `sites/<site>/public/` (`serveStatic` / `resolveFilePath`
//! in `src/sites.ts`), with the shared client injected into `.html` pages.
//!
//! Non-HTML files reproduce what Bun does for `new Response(Bun.file(path))`:
//! Content-Type from Bun's table, Content-Disposition for non-inline types, and
//! single-range `Range` support on GET. Bun sends no ETag/Last-Modified and
//! ignores conditional headers, and so do we.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::http::{self, Res};
use crate::js::{self, UriError};
use crate::mime;
use crate::node_path;
use crate::state::AppState;

/// Tag appended to every served HTML page (its `src` is [`crate::inject::INJECT_PATH`]).
pub const INJECT_TAG: &str = r#"<script type="module" src="/__inject.js"></script>"#;

/// Where a request path points inside `root`.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    File(PathBuf),
    /// The decoded path escapes `root` (`403 Forbidden`).
    Escapes,
}

/// `resolveFilePath`: percent-decode the URL path (so `%2F` becomes a separator
/// and `..%2F` can climb), map a trailing `/` to `index.html`, resolve it
/// lexically under `root`, and refuse anything outside it. `root` must be
/// absolute and normalised. A malformed escape is an error (the TS throws).
pub fn resolve_file_path(root: &Path, pathname: &str) -> Result<Resolved, UriError> {
    let mut rel = js::decode_uri_component(pathname)?;
    if rel.ends_with('/') {
        rel.push_str("index.html");
    }
    let dotted = if rel.starts_with('/') {
        format!(".{rel}")
    } else {
        format!("./{rel}")
    };
    let file = node_path::resolve_str(root, &dotted);
    if file == root || file.starts_with(root) {
        Ok(Resolved::File(file))
    } else {
        Ok(Resolved::Escapes)
    }
}

/// Insert the client tag before the first `</body>` (exact, case-sensitive
/// match), or append it when there is none.
pub fn inject_client(html: &str) -> String {
    match html.find("</body>") {
        Some(at) => {
            let mut out = String::with_capacity(html.len() + INJECT_TAG.len() + 1);
            out.push_str(&html[..at]);
            out.push_str(INJECT_TAG);
            out.push('\n');
            out.push_str(&html[at..]);
            out
        }
        None => format!("{html}{INJECT_TAG}"),
    }
}

/// `Bun.file(p).text()`: UTF-8 with a leading BOM dropped and invalid
/// sequences replaced by U+FFFD.
pub fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Serve `pathname` from the site's `public/` directory.
pub async fn serve_static(
    state: &AppState,
    site: &str,
    method: &Method,
    headers: &HeaderMap,
    pathname: &str,
) -> Res {
    let root = node_path::join(&state.site_dir(site), "public");
    let path = match resolve_file_path(&root, pathname) {
        Ok(Resolved::File(path)) => path,
        Ok(Resolved::Escapes) => return http::text(StatusCode::FORBIDDEN, "Forbidden"),
        Err(UriError) => {
            return http::internal_error(&format!("URIError: URI malformed ({pathname})"));
        }
    };
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        // Bun.file() throws on a NUL byte (reachable via %00).
        return http::internal_error(&"path contains a null byte");
    }

    // `Bun.file(p).exists()`: false for directories and anything unstat-able.
    match tokio::fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => {}
        _ => return http::text(StatusCode::NOT_FOUND, "Not found"),
    }

    if path.as_os_str().as_encoded_bytes().ends_with(b".html") {
        return match tokio::fs::read(&path).await {
            Ok(bytes) => {
                let html = inject_client(&decode_text(&bytes));
                http::typed(StatusCode::OK, "text/html; charset=utf-8", html)
            }
            Err(e) => http::internal_error(&format!("reading {}: {e}", path.display())),
        };
    }

    match file_response(&path, method, headers).await {
        Ok(res) => res,
        Err(e) => http::internal_error(&format!("reading {}: {e}", path.display())),
    }
}

async fn file_response(path: &Path, method: &Method, headers: &HeaderMap) -> io::Result<Res> {
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    let content_type = mime::content_type(path);
    let range = range_for(method, headers, size);
    let mut extra = Vec::new();
    // Bun leaves the disposition off its (bodiless) 416.
    if range != ByteRange::Unsatisfiable
        && let Some(cd) = mime::content_disposition(content_type, path)
        && let Ok(v) = HeaderValue::from_bytes(&cd)
    {
        extra.push((header::CONTENT_DISPOSITION, v));
    }
    let body = match range {
        ByteRange::Partial { start, end } if *method != Method::HEAD => {
            file.seek(SeekFrom::Start(start)).await?;
            Body::from_stream(ReaderStream::new(file.take(end - start + 1)))
        }
        ByteRange::Full if *method != Method::HEAD => {
            Body::from_stream(ReaderStream::new(file.take(size)))
        }
        _ => Body::empty(),
    };
    Ok(ranged(
        range,
        size,
        HeaderValue::from_static(content_type),
        extra,
        body,
    ))
}

/// A `Bun.file()`-style response for in-memory bytes (the embedded inject script).
pub fn bytes_response(
    bytes: Bytes,
    content_type: &'static str,
    extra: Vec<(HeaderName, HeaderValue)>,
    method: &Method,
    headers: &HeaderMap,
) -> Res {
    let size = bytes.len() as u64;
    let range = range_for(method, headers, size);
    let body = match range {
        _ if *method == Method::HEAD => Body::empty(),
        // Bounds were checked against `size` by parse_range.
        ByteRange::Partial { start, end } => Body::from(bytes.slice(start as usize..=end as usize)),
        ByteRange::Full => Body::from(bytes),
        ByteRange::Unsatisfiable => Body::empty(),
    };
    ranged(
        range,
        size,
        HeaderValue::from_static(content_type),
        extra,
        body,
    )
}

fn range_for(method: &Method, headers: &HeaderMap, size: u64) -> ByteRange {
    // Bun only honours Range on GET (HEAD and other methods get the whole file).
    if method != Method::GET {
        return ByteRange::Full;
    }
    let value = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    value.map_or(ByteRange::Full, |v| parse_range(v, size))
}

fn ranged(
    range: ByteRange,
    size: u64,
    content_type: HeaderValue,
    extra: Vec<(HeaderName, HeaderValue)>,
    body: Body,
) -> Res {
    let mut res = Res::new(body);
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, content_type);
    for (k, v) in extra {
        h.insert(k, v);
    }
    let (status, length) = match range {
        ByteRange::Full => (StatusCode::OK, size),
        ByteRange::Partial { start, end } => {
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            h.insert(
                header::CONTENT_RANGE,
                header_value(format!("bytes {start}-{end}/{size}")),
            );
            (StatusCode::PARTIAL_CONTENT, end - start + 1)
        }
        ByteRange::Unsatisfiable => {
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            h.insert(
                header::CONTENT_RANGE,
                header_value(format!("bytes */{size}")),
            );
            (StatusCode::RANGE_NOT_SATISFIABLE, 0)
        }
    };
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    *res.status_mut() = status;
    res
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

/// Bun's single-range parser, reconstructed from its observed behaviour:
/// `bytes` (any case), optional whitespace around `=`, `-` and the numbers;
/// plain decimal digits only (no sign, no overflow); any `,` (multiple ranges)
/// or other junk means "ignore the header".
pub fn parse_range(value: &str, size: u64) -> ByteRange {
    let ws = |s: &str| s.trim_matches([' ', '\t']).to_owned();
    let value = ws(value);
    let Some(unit) = value.get(..5) else {
        return ByteRange::Full;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return ByteRange::Full;
    }
    let Some(spec) = ws(&value[5..]).strip_prefix('=').map(ws) else {
        return ByteRange::Full;
    };
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let number = |s: &str| -> Option<Option<u64>> {
        let s = ws(s);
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

    const ROOT: &str = "/srv/sites/demo/public";

    fn resolve(p: &str) -> Result<Resolved, UriError> {
        resolve_file_path(Path::new(ROOT), p)
    }
    fn file(p: &str) -> Result<Resolved, UriError> {
        Ok(Resolved::File(PathBuf::from(p)))
    }

    #[test]
    fn path_resolution() {
        assert_eq!(resolve("/"), file("/srv/sites/demo/public/index.html"));
        assert_eq!(resolve("/a/b.css"), file("/srv/sites/demo/public/a/b.css"));
        assert_eq!(
            resolve("/sub/"),
            file("/srv/sites/demo/public/sub/index.html")
        );
        assert_eq!(
            resolve("/space%20name.txt"),
            file("/srv/sites/demo/public/space name.txt")
        );
        assert_eq!(
            resolve("/sub%2Ffile.txt"),
            file("/srv/sites/demo/public/sub/file.txt")
        );
        assert_eq!(resolve("/sub%2F.."), file(ROOT)); // root itself passes the guard
        assert_eq!(
            resolve("/sub%2F..%2F"),
            file("/srv/sites/demo/public/index.html")
        );
        assert_eq!(resolve("/a%5Cb"), file("/srv/sites/demo/public/a\\b"));
        assert_eq!(resolve("/..%2F.env"), Ok(Resolved::Escapes));
        assert_eq!(resolve("/..%2f..%2foutside.txt"), Ok(Resolved::Escapes));
        assert_eq!(resolve("/%2E%2E%2Fpublic2/x"), Ok(Resolved::Escapes)); // sibling prefix
        assert_eq!(resolve("/%zz"), Err(UriError));
        assert_eq!(resolve("/%FF"), Err(UriError));
    }

    #[test]
    fn sibling_with_root_prefix_is_rejected() {
        // `/srv/sites/demo/public2` starts with the root *string* but not root + "/".
        assert_eq!(resolve("/..%2Fpublic2%2Fx"), Ok(Resolved::Escapes));
    }

    #[test]
    fn injection() {
        let tag = INJECT_TAG;
        assert_eq!(
            inject_client("<body>x</body>"),
            format!("<body>x{tag}\n</body>")
        );
        assert_eq!(inject_client("<p>x</p>"), format!("<p>x</p>{tag}"));
        assert_eq!(
            inject_client("</body></body>"),
            format!("{tag}\n</body></body>")
        );
        assert_eq!(
            inject_client("<BODY>x</BODY>"),
            format!("<BODY>x</BODY>{tag}")
        );
        assert_eq!(inject_client(""), tag);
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
        assert_eq!(r("bytes=\t01-02 "), Partial { start: 1, end: 2 });
        assert_eq!(
            r("bytes=0-18446744073709551615"),
            Partial { start: 0, end: 19 }
        );
        for unsat in [
            "bytes=20-",
            "bytes=25-30",
            "bytes=30-25",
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
            "bytes=1-2;",
            "bytes=",
            "bytes",
            "bytesx=1-2",
            "bytes=99999999999999999999-",
            "bytes=-5,",
            "",
        ] {
            assert_eq!(r(full), Full, "{full}");
        }
        assert_eq!(parse_range("bytes=0-", 0), Unsatisfiable);
        assert_eq!(parse_range("bytes=-1", 0), Full);
        assert_eq!(parse_range("bytes=-0", 0), Unsatisfiable);
    }
}
