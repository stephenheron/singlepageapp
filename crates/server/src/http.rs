//! Response constructors that reproduce what Bun puts on the wire.
//!
//! Bun distinguishes a Content-Type it inferred (`new Response("text")` gets
//! `text/plain;charset=utf-8`) from one the handler set: on a HEAD response it
//! drops the inferred one but keeps an explicit one. Responses built with
//! [`text`] carry an [`InferredContentType`] marker so [`finish_head`] can do
//! the same.

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};

pub type Res = Response<Body>;

/// What Bun infers for a string body.
pub const TEXT_PLAIN: &str = "text/plain;charset=utf-8";

/// Response extension: the Content-Type was inferred, not set by the handler.
#[derive(Debug, Clone, Copy)]
pub struct InferredContentType;

/// `new Response(body, { status })` with a string body and no headers.
pub fn text(status: StatusCode, body: impl Into<Body>) -> Res {
    let mut res = typed(status, TEXT_PLAIN, body);
    res.extensions_mut().insert(InferredContentType);
    res
}

/// A response with an explicitly set Content-Type.
pub fn typed(status: StatusCode, content_type: &'static str, body: impl Into<Body>) -> Res {
    let mut res = Response::new(body.into());
    *res.status_mut() = status;
    res.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    res
}

/// `json(data, status)` from `config.ts`: `content-type: application/json`.
pub fn json(status: StatusCode, body: String) -> Res {
    typed(status, "application/json", body)
}

/// Response extension: this stands for an exception thrown out of Bun's fetch
/// handler, so nothing the handler would have added afterwards (the identity
/// cookie) is on it.
#[derive(Debug, Clone, Copy)]
pub struct Thrown;

/// What Bun (NODE_ENV=production) sends when the fetch handler throws.
/// In development Bun serves a large HTML error page instead.
pub fn internal_error(context: &dyn std::fmt::Display) -> Res {
    eprintln!("error: {context}");
    let mut res = typed(
        StatusCode::INTERNAL_SERVER_ERROR,
        "text/plain",
        "Something went wrong!",
    );
    res.extensions_mut().insert(Thrown);
    res
}

/// Bun's response to a body over `maxRequestBodySize` (and to unparseable
/// requests): bare status, no body, connection closed.
pub fn reject_and_close(status: StatusCode) -> Res {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = status;
    res.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

/// Apply Bun's HEAD rule: an inferred Content-Type is not sent. (hyper drops
/// the body itself and keeps Content-Length.)
pub fn finish_head(mut res: Res) -> Res {
    if res.extensions().get::<InferredContentType>().is_some() {
        res.headers_mut().remove(header::CONTENT_TYPE);
    }
    res
}
