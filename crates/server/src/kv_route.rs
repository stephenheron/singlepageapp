//! The browser-facing KV store, `/__kv` (`handleKv` in `src/kv.ts`), and the
//! size-limited body reader it shares with `/__me/kv`.
//!
//! ```text
//! GET    /__kv          -> ["key", ...]   (private and user:* keys excluded)
//! GET    /__kv/<key>    -> stored value    (404 "null" if absent or private)
//! PUT    /__kv/<key>    -> store the body  (403 if read-only, 413 over 256 KB, 507 over quota)
//! DELETE /__kv/<key>    -> remove the key  (403 if read-only)
//! ```

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, header};
use http_body_util::BodyExt;

use crate::config::MAX_KV_VALUE_BYTES;
use crate::http::{self, Res};
use crate::js;
use crate::kv::{KvClass, KvError};
use crate::state::AppState;
use crate::static_files::decode_text;

/// Buffer `body` up to `keep` bytes. Past that it returns `Ok(None)`, after
/// reading (and discarding) the rest of the body up to `drain` bytes in total,
/// so the client is done sending when the error goes out: answering mid-upload
/// and closing makes the kernel reset the connection, and the client may never
/// see the response. A body still going at `drain` is abandoned.
pub async fn read_body_capped(
    mut body: Body,
    keep: u64,
    drain: u64,
) -> Result<Option<Bytes>, axum::Error> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut over = false;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame?.into_data() else {
            continue; // trailers
        };
        total += data.len() as u64;
        if total > keep {
            over = true;
            buf = Vec::new();
            if total > drain {
                break;
            }
        } else {
            buf.extend_from_slice(&data);
        }
    }
    Ok((!over).then(|| Bytes::from(buf)))
}

/// How long a rejected body may stall before draining gives up.
const DRAIN_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Discard up to `cap` bytes of `body`, stopping early at its end, on an
/// error, or after [`DRAIN_IDLE`] without data.
async fn drain_until_idle(mut body: Body, cap: u64) {
    let mut total: u64 = 0;
    while total <= cap {
        match tokio::time::timeout(DRAIN_IDLE, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                total += frame.data_ref().map_or(0, |d| d.len() as u64);
            }
            _ => break,
        }
    }
}

fn too_large() -> Res {
    http::json(
        StatusCode::PAYLOAD_TOO_LARGE,
        r#"{"error":"value too large"}"#.to_owned(),
    )
}

/// `readLimitedBody`: the body as text (`req.text()`: UTF-8, BOM dropped,
/// invalid sequences replaced), or a `413 {"error":"value too large"}` when the
/// declared Content-Length or the decoded text's UTF-8 length exceeds `limit`.
///
/// Only `limit + 3` raw bytes are ever buffered: decoding can shrink the input
/// by at most the 3-byte BOM (replacement never shrinks it), so anything
/// longer is over the limit whatever it decodes to. The rest of an oversized
/// body is drained up to `drain_cap` (the global body cap) before answering.
/// The error is boxed only to keep the `Result` small.
pub async fn read_limited_body(
    headers: &HeaderMap,
    body: Body,
    limit: u64,
    drain_cap: u64,
) -> Result<String, Box<Res>> {
    // `Number(req.headers.get("content-length"))`: absent is 0.
    let declared = headers.get(header::CONTENT_LENGTH).map_or(0.0, |v| {
        js::to_number(&String::from_utf8_lossy(v.as_bytes()))
    });
    if declared.is_finite() && declared > limit as f64 {
        // Read and discard the body first (bounded), so an honest client
        // finishes sending and gets the response rather than a reset. The
        // declared length may be a lie (the TS answers without reading), so
        // stop as soon as the client goes quiet.
        drain_until_idle(body, drain_cap).await;
        return Err(Box::new(too_large()));
    }
    let bytes = match read_body_capped(body, limit + 3, drain_cap.max(limit + 3)).await {
        Ok(Some(b)) => b,
        Ok(None) => return Err(Box::new(too_large())),
        Err(e) => {
            return Err(Box::new(http::internal_error(&format!(
                "reading request body: {e}"
            ))));
        }
    };
    let text = decode_text(&bytes);
    if text.len() as u64 > limit {
        return Err(Box::new(too_large()));
    }
    Ok(text)
}

/// Run a storage call on the blocking pool.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, KvError> + Send + 'static,
) -> Result<T, KvError> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(KvError::Io(std::io::Error::other(e))),
    }
}

fn absent() -> Res {
    http::typed(StatusCode::NOT_FOUND, "application/json", "null")
}

fn ok() -> Res {
    http::json(StatusCode::OK, r#"{"ok":true}"#.to_owned())
}

fn method_not_allowed() -> Res {
    http::json(
        StatusCode::METHOD_NOT_ALLOWED,
        r#"{"error":"method not allowed"}"#.to_owned(),
    )
}

fn read_only() -> Res {
    http::json(
        StatusCode::FORBIDDEN,
        r#"{"error":"read-only key"}"#.to_owned(),
    )
}

fn storage_error(e: &KvError) -> Res {
    http::internal_error(&format!("kv: {e}"))
}

/// `/__kv[/<key>]` on `site`. `raw_key` is the still-encoded path after
/// `/__kv/` (`None` for `/__kv`; `/__kv/` is the list too).
pub async fn handle_kv(
    state: &AppState,
    site: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    raw_key: Option<&str>,
) -> Res {
    // Decoded in the router in the TS, where a malformed escape throws (500).
    // Deliberate fix: it is the client's mistake, so 400.
    let key = match raw_key.filter(|k| !k.is_empty()) {
        None => None,
        Some(raw) => match js::decode_uri_component(raw) {
            Ok(k) => Some(k),
            Err(_) => {
                return http::json(
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"malformed key encoding"}"#.to_owned(),
                );
            }
        },
    };

    if !state.site_dir(site).exists() {
        return http::text(StatusCode::NOT_FOUND, "Unknown site");
    }
    let storage = state.storage().clone();
    let site = site.to_owned();

    let Some(key) = key else {
        if method != Method::GET {
            return method_not_allowed();
        }
        // Private and user:* keys are not enumerable by clients.
        return match blocking(move || storage.kv_visible_keys(&site)).await {
            Ok(keys) => match serde_json::to_string(&keys) {
                Ok(body) => http::json(StatusCode::OK, body),
                Err(e) => http::internal_error(&e),
            },
            Err(e) => storage_error(&e),
        };
    };

    // The user:* namespace belongs to /__me/kv: hidden here for every method,
    // exactly as if absent, so a mis-classified per-user key can't leak.
    if key.starts_with("user:") {
        return absent();
    }

    let class = {
        let (storage, site, key) = (storage.clone(), site.clone(), key.clone());
        match blocking(move || storage.kv_class(&site, &key)).await {
            Ok(c) => c,
            Err(e) => return storage_error(&e),
        }
    };
    // Private keys look absent for every method, leaking nothing.
    if class == KvClass::Private {
        return absent();
    }

    match *method {
        Method::GET => match blocking(move || storage.kv_get(&site, &key)).await {
            Ok(Some(value)) => http::typed(StatusCode::OK, "application/json", value),
            Ok(None) => absent(),
            Err(e) => storage_error(&e),
        },
        Method::PUT => {
            if class == KvClass::Readonly {
                return read_only();
            }
            let drain = state.config().max_body_bytes;
            let value = match read_limited_body(headers, body, MAX_KV_VALUE_BYTES, drain).await {
                Ok(v) => v,
                Err(res) => return *res,
            };
            match blocking(move || storage.kv_set(&site, &key, &value, None)).await {
                Ok(()) => ok(),
                Err(KvError::Quota(_)) => http::json(
                    StatusCode::INSUFFICIENT_STORAGE,
                    r#"{"error":"storage quota exceeded"}"#.to_owned(),
                ),
                Err(e) => storage_error(&e),
            }
        }
        Method::DELETE => {
            if class == KvClass::Readonly {
                return read_only();
            }
            match blocking(move || storage.kv_remove(&site, &key)).await {
                Ok(()) => ok(),
                Err(e) => storage_error(&e),
            }
        }
        _ => method_not_allowed(),
    }
}
