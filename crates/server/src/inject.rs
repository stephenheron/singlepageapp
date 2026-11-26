//! `/__inject.js`: the shared browser client, embedded at build time from
//! `src/client/inject.js`.

use std::sync::OnceLock;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};

use crate::http::{self, Res};
use crate::static_files::{self, Representation};

/// Reserved URL, served on every subdomain.
pub const INJECT_PATH: &str = "/__inject.js";

/// The client source, embedded so the binary always ships with the matching
/// client.
pub const INJECT_JS: &str = include_str!("../../../src/client/inject.js");

/// GET / HEAD the client: revalidated on every use (`no-cache` plus an ETag),
/// so a deploy of a new server version is picked up at once.
pub fn serve_inject_script(method: &Method, headers: &HeaderMap) -> Res {
    if method != Method::GET && method != Method::HEAD {
        let mut res = http::error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        res.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return res;
    }
    static ETAG: OnceLock<String> = OnceLock::new();
    let rep = Representation {
        content_type: HeaderValue::from_static("text/javascript; charset=utf-8"),
        etag: ETAG
            .get_or_init(|| static_files::content_etag(INJECT_JS.as_bytes()))
            .clone(),
        last_modified: None,
        cache_control: HeaderValue::from_static("no-cache"),
    };
    rep.respond_bytes(Bytes::from_static(INJECT_JS.as_bytes()), method, headers)
}
