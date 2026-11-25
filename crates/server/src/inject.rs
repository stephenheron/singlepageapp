//! `/__inject.js`: the shared browser client, embedded at build time from
//! `src/client/inject.js` (`serveInjectScript` in `src/sites.ts`).

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, header};

use crate::http::Res;
use crate::static_files;

/// Reserved URL, served on every subdomain.
pub const INJECT_PATH: &str = "/__inject.js";

/// The client source. Bun serves the file from disk; embedding it means the
/// binary always ships with the matching client.
pub const INJECT_JS: &str = include_str!("../../../src/client/inject.js");

/// Same headers as Bun's `new Response(Bun.file(inject.js), {...})`, including
/// its single-range support.
pub fn serve_inject_script(method: &Method, headers: &HeaderMap) -> Res {
    static_files::bytes_response(
        Bytes::from_static(INJECT_JS.as_bytes()),
        "text/javascript; charset=utf-8",
        // Always pick up a new client after a deploy.
        vec![(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))],
        method,
        headers,
    )
}
