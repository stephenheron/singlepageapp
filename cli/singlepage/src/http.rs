//! The management API client. One shared reqwest client; env proxies
//! (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`) apply as with Bun's fetch.

use std::sync::OnceLock;

use reqwest::Method;

use crate::js::Js;

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    /// `res.ok`
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `await res.text()`
    pub fn text(&self) -> String {
        let b = self
            .body
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(&self.body);
        String::from_utf8_lossy(b).into_owned()
    }

    /// `await res.json()` (`None` when the body isn't JSON).
    pub fn json(&self) -> Option<Js> {
        Js::parse(&self.text())
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

pub enum Body {
    None,
    /// `JSON.stringify(v)` with `content-type: application/json`.
    Json(String),
    /// Raw upload bytes. No content-type: the Bun CLI sent a MIME type from
    /// the file extension, but neither server reads it.
    Bytes(Vec<u8>),
}

/// One request with `authorization: Bearer <token>`. `Err` is the transport
/// error message (what the Bun CLI prints after "Could not reach ...").
pub async fn send(method: Method, url: &str, token: &str, body: Body) -> Result<Response, String> {
    let mut req = client()
        .request(method, url)
        .header("authorization", format!("Bearer {token}"));
    req = match body {
        Body::None => req,
        Body::Json(s) => req.header("content-type", "application/json").body(s),
        Body::Bytes(b) => req.body(b),
    };
    let res = req.send().await.map_err(|e| error_message(&e))?;
    let status = res.status().as_u16();
    let body = res.bytes().await.map_err(|e| error_message(&e))?.to_vec();
    Ok(Response { status, body })
}

/// The most specific cause in the error chain ("Connection refused (os error 61)").
fn error_message(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        msg = s.to_string();
        src = s.source();
    }
    msg
}
