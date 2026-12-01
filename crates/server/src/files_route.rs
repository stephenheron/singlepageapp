//! Serving stored objects (`docs/file-storage.md`): `GET`/`HEAD
//! /__files/<key>` for public objects on a site's hosts, the replies of
//! `ctx.files.response(...)`, and the management API's object downloads.
//!
//! Every object may hold bytes a visitor sent to a server function, so each
//! is served as if it might be hostile:
//!
//! - `Content-Type` as stored, never sniffed (`X-Content-Type-Options:
//!   nosniff`);
//! - `Content-Security-Policy: sandbox; default-src 'none'`: a document
//!   opened from here runs no script and has an opaque origin (an `<img>` or
//!   `<video>` loading it is unaffected);
//! - `Content-Disposition: attachment` unless the type is a raster image,
//!   audio, video, PDF or plain text, so HTML, SVG, XML and scripts are
//!   never shown inline;
//! - `Cache-Control: no-cache` with a strong `ETag` (the SHA-256) and
//!   `Last-Modified`; one `Range`, `If-Range`, `If-None-Match`,
//!   `If-Modified-Since`, `If-Match` and `If-Unmodified-Since`.
//!
//! `/__files/<key>` runs after the preview and access gates, so a private
//! site's files are as private as its pages. A private object looks absent
//! (404), as a private KV key does. The key is the percent-decoded path
//! after the prefix; the URL is normalised first, so keys with `.` or `..`
//! segments can't be reached here (`ctx.files.response` can serve them).

use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use singlepage_sandbox::ObjectInfo;
use tokio_util::io::ReaderStream;
use url::Url;

use crate::files::{BlobId, FileError};
use crate::http::{self, Res};
use crate::state::AppState;
use crate::static_files::{ByteRange, Representation};
use crate::storage::files_db::etag;

/// `/__files` (`FILES_PREFIX`).
pub const FILES_PREFIX: &str = "/__files";

/// The response header saying whether an object is public (management API).
pub const PUBLIC_HEADER: &str = "singlepage-public";

/// Raster image types shown inline (SVG, which can hold script, is not).
const INLINE_IMAGES: [&str; 12] = [
    "image/apng",
    "image/avif",
    "image/bmp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/jpeg",
    "image/png",
    "image/tiff",
    "image/vnd.microsoft.icon",
    "image/webp",
    "image/x-icon",
];

/// Whether a stored type may be shown inline: raster images, audio, video,
/// PDF and plain text. Everything else is an attachment.
pub fn inline(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    INLINE_IMAGES.contains(&essence.as_str())
        || essence.starts_with("audio/")
        || essence.starts_with("video/")
        || essence == "application/pdf"
        || essence == "text/plain"
}

/// `attachment; filename="<ascii>"; filename*=UTF-8''<encoded>` (RFC 6266).
fn attachment(name: &str) -> HeaderValue {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    HeaderValue::try_from(format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// Headers the serving rules own: a `ctx.files.response` can't replace them.
fn protected(name: &HeaderName) -> bool {
    [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::CONTENT_DISPOSITION,
        header::CONTENT_SECURITY_POLICY,
        header::X_CONTENT_TYPE_OPTIONS,
        header::ETAG,
        header::LAST_MODIFIED,
        header::ACCEPT_RANGES,
        header::TRANSFER_ENCODING,
    ]
    .contains(name)
}

/// How one object is served.
#[derive(Debug, Default)]
pub struct Serve {
    /// `ctx.files.response`'s status. Anything but 200 sends the whole
    /// object without conditional or range handling.
    pub status: Option<StatusCode>,
    /// `ctx.files.response`'s extra headers (protected ones are dropped).
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// `ctx.files.response`'s `download`: an attachment with this file name.
    pub download: Option<String>,
    /// The management API: also says whether the object is public.
    pub api: bool,
}

/// The response for an object whose row is `info` and blob `blob` in `slot`.
pub async fn respond(
    state: &AppState,
    slot: &str,
    info: &ObjectInfo,
    blob: &BlobId,
    method: &Method,
    headers: &HeaderMap,
    serve: Serve,
) -> Res {
    let ct = HeaderValue::try_from(info.content_type.as_str())
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let modified = u64::try_from(info.modified)
        .ok()
        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
    let rep = Representation {
        content_type: ct,
        etag: etag(&info.sha256),
        last_modified: modified,
        cache_control: HeaderValue::from_static("no-cache"),
    };
    let reads = *method == Method::GET || *method == Method::HEAD;
    let conditional = reads && serve.status.is_none_or(|s| s == StatusCode::OK);
    let files = state.files();
    let open = |start: u64, len: u64| async move {
        match files.open(slot, blob, Some((start, len))).await {
            Ok(Some(r)) => Ok(Body::from_stream(ReaderStream::new(r.reader))),
            Ok(None) => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    };
    // The only response that skips the headers below: our own 412, which
    // carries no stored bytes. (A handler may choose 412 for its reply too;
    // that one sends the object and gets them.)
    if conditional && rep.precondition_failed(headers) {
        return http::error(StatusCode::PRECONDITION_FAILED, "precondition failed");
    }
    let served = if conditional {
        rep.respond_with(info.size, method, headers, open).await
    } else {
        let body = if *method == Method::HEAD {
            Ok(Body::empty())
        } else {
            open(0, info.size).await
        };
        body.map(|b| {
            let mut res = rep.finish(ByteRange::Full, info.size, b);
            if let Some(s) = serve.status {
                *res.status_mut() = s;
            }
            res
        })
    };
    let mut res = match served {
        Ok(res) => res,
        // A row whose blob is missing: a store inconsistency, worth a line
        // in the server log. The object is absent; on the API that is
        // `no such object` (`not found` there means no such route).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "[files] {slot}: {:?} names blob {} which is missing",
                info.key,
                blob.as_str()
            );
            return if serve.api {
                http::error(StatusCode::NOT_FOUND, "no such object")
            } else {
                not_found()
            };
        }
        Err(e) => return http::internal_error(&format!("files: {e}")),
    };
    let h = res.headers_mut();
    // The handler's headers replace defaults like Cache-Control (repeated
    // names are all kept), except the ones the serving rules own.
    let mut replaced: Vec<HeaderName> = Vec::new();
    for (name, value) in serve.headers {
        if protected(&name) {
            continue;
        }
        if !replaced.contains(&name) {
            h.remove(&name);
            replaced.push(name.clone());
        }
        h.append(name, value);
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    match &serve.download {
        Some(name) => {
            h.insert(header::CONTENT_DISPOSITION, attachment(name));
        }
        None if !inline(&info.content_type) => {
            h.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment"),
            );
        }
        None => {}
    }
    if serve.api {
        h.insert(
            PUBLIC_HEADER,
            HeaderValue::from_static(if info.public { "true" } else { "false" }),
        );
    }
    res
}

fn not_found() -> Res {
    http::error(StatusCode::NOT_FOUND, "not found")
}

/// `GET`/`HEAD /__files/<key>`: a public object of the site (`site` is the
/// slot's key).
pub async fn handle_files(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
) -> Res {
    if method != Method::GET && method != Method::HEAD {
        return http::get_or_head_only();
    }
    let raw = url
        .path()
        .strip_prefix(FILES_PREFIX)
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or("");
    let Ok(key) = http::percent_decode(raw) else {
        return http::error(
            StatusCode::BAD_REQUEST,
            "malformed percent-encoding in path",
        );
    };
    if crate::files::key_problem(&key).is_some() {
        return not_found();
    }
    match state.files().row(site, &key).await {
        Ok(Some((info, blob))) if info.public => {
            respond(state, site, &info, &blob, method, headers, Serve::default()).await
        }
        Ok(_) => not_found(),
        Err(e) => http::internal_error(&e),
    }
}

/// `ctx.files.response(key, { status, headers, download })`, as the driver
/// handed it over (`json`), for a request to `site`. `Err` says what was
/// invalid about it (a 500 the caller logs).
pub async fn file_reply(
    state: &AppState,
    site: &str,
    method: &Method,
    headers: &HeaderMap,
    json: &str,
) -> Result<Res, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        key: String,
        status: Option<serde_json::Value>,
        headers: Option<serde_json::Value>,
        download: Option<String>,
    }
    let reply: Reply =
        serde_json::from_str(json).map_err(|e| format!("invalid ctx.files.response: {e}"))?;
    let status = match &reply.status {
        None | Some(serde_json::Value::Null) => None,
        Some(s) => Some(crate::functions::response_status(s)?),
    };
    let mut extra = Vec::new();
    for (name, value) in crate::functions::header_pairs(reply.headers.as_ref())? {
        extra.push(crate::functions::header_pair(&name, &value)?);
    }
    let serve = Serve {
        status,
        headers: extra,
        download: reply.download,
        api: false,
    };
    Ok(match state.files().row(site, &reply.key).await {
        Ok(Some((info, blob))) => respond(state, site, &info, &blob, method, headers, serve).await,
        Ok(None) => not_found(),
        Err(FileError::BadKey(_)) => not_found(),
        Err(e) => http::internal_error(&e),
    })
}
