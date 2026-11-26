//! Response constructors.
//!
//! Every error the server itself produces has one shape: a JSON object
//! `{"error":"<message>"}` with `content-type: application/json` ([`error`]).

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};

pub type Res = Response<Body>;

pub const TEXT_PLAIN: &str = "text/plain; charset=utf-8";

/// A plain-text response (`/up`, the TLS ask gate).
pub fn text(status: StatusCode, body: impl Into<Body>) -> Res {
    typed(status, TEXT_PLAIN, body)
}

/// A response with the given Content-Type.
pub fn typed(status: StatusCode, content_type: &'static str, body: impl Into<Body>) -> Res {
    let mut res = Response::new(body.into());
    *res.status_mut() = status;
    res.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    res
}

/// `content-type: application/json`.
pub fn json(status: StatusCode, body: String) -> Res {
    typed(status, "application/json", body)
}

/// The server's error shape: `{"error":"<message>"}` as JSON.
pub fn error(status: StatusCode, message: &str) -> Res {
    #[derive(serde::Serialize)]
    struct Error<'a> {
        error: &'a str,
    }
    let body = serde_json::to_string(&Error { error: message })
        .unwrap_or_else(|_| r#"{"error":"internal error"}"#.to_owned());
    json(status, body)
}

/// 405 for a resource that answers only GET and HEAD.
pub fn get_or_head_only() -> Res {
    let mut res = error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    res.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    res
}

/// A `%` not followed by two hex digits, or bytes that aren't UTF-8 once
/// decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadEncoding;

/// Strict percent-decoding of a URL path segment or query value: every `%`
/// must start a `%XX` escape and the result must be UTF-8.
pub fn percent_decode(s: &str) -> Result<String, BadEncoding> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3).ok_or(BadEncoding)?;
            let hex = std::str::from_utf8(hex).map_err(|_| BadEncoding)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(BadEncoding);
            }
            out.push(u8::from_str_radix(hex, 16).map_err(|_| BadEncoding)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| BadEncoding)
}

/// A 500 for a failure inside the server: `context` is logged, the client
/// gets the generic error.
pub fn internal_error(context: &dyn std::fmt::Display) -> Res {
    eprintln!("error: {context}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// An error answered before the request is read (malformed request, body
/// over the cap): the connection is closed after it.
pub fn reject_and_close(status: StatusCode, message: &str) -> Res {
    let mut res = error(status, message);
    res.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b%2Fc").as_deref(), Ok("a b/c"));
        assert_eq!(percent_decode("caf%C3%A9").as_deref(), Ok("café"));
        assert_eq!(percent_decode("plain+text").as_deref(), Ok("plain+text"));
        for bad in ["%", "%4", "%zz", "%+1", "%FF", "%E0%A4%A"] {
            assert_eq!(percent_decode(bad), Err(BadEncoding), "{bad}");
        }
    }
}
