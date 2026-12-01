//! The management API client: `Authorization: Bearer <token>` requests to
//! `<endpoint>/api/sites/...`, with server errors turned into messages.
//!
//! Every request says which API version this CLI speaks (`Singlepage-Api`).
//! A server that no longer serves it refuses with `this CLI is too old for
//! this server`; a server older than the CLI is warned about once.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, anyhow};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use url::Url;

/// The management API version this CLI is built for. Keep it equal to
/// `API_VERSION` in `crates/server/src/api.rs` (a test checks).
pub const API_VERSION: u32 = 2;

const API_VERSION_HEADER: &str = "singlepage-api";

/// The warning for a server whose API version (absent: 1) is older than
/// this CLI's, else `None`.
fn older_server_warning(server: Option<&reqwest::header::HeaderValue>) -> Option<String> {
    let server = match server {
        None => 1,
        Some(v) => v.to_str().ok()?.trim().parse::<u32>().ok()?,
    };
    (server < API_VERSION).then(|| {
        format!(
            "warning: the server is older than this CLI (API {server}, CLI {API_VERSION}); some commands may fail"
        )
    })
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

pub enum Body {
    None,
    Json(serde_json::Value),
    Bytes(Vec<u8>),
}

pub struct Response {
    pub status: StatusCode,
    pub body: Vec<u8>,
    /// What the token was, for the 401 message.
    token: Token,
}

/// Which credential a client sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    /// The operator's admin token (SINGLEPAGE_APP_TOKEN).
    Admin,
    /// The site's deploy key.
    Deploy,
}

impl Response {
    /// The server's explanation of a failed request: the `error` field of a
    /// JSON body, else the body text.
    pub fn error_message(&self) -> String {
        #[derive(serde::Deserialize)]
        struct ErrorBody {
            error: String,
        }
        match serde_json::from_slice::<ErrorBody>(&self.body) {
            Ok(e) => e.error,
            Err(_) => String::from_utf8_lossy(&self.body).trim().to_string(),
        }
    }

    /// `status: message`, for log lines and errors.
    pub fn describe(&self) -> String {
        let msg = self.error_message();
        if msg.is_empty() {
            self.status.to_string()
        } else {
            format!("{}: {msg}", self.status.as_u16())
        }
    }

    /// Fail unless the status is 2xx.
    pub fn check(self) -> anyhow::Result<Response> {
        if self.status == StatusCode::UNAUTHORIZED {
            return Err(match self.token {
                Token::Admin => anyhow!(
                    "unauthorized: the admin token doesn't match the server's SINGLEPAGE_APP_TOKEN"
                ),
                Token::Deploy => anyhow!(
                    "unauthorized: the server rejected the deploy key; run `singlepage rotate-key` for a new one"
                ),
            });
        }
        if !self.status.is_success() {
            return Err(anyhow!("server error {}", self.describe()));
        }
        Ok(self)
    }

    /// Check the status and parse the JSON body.
    pub fn json<T: DeserializeOwned>(self) -> anyhow::Result<T> {
        let res = self.check()?;
        serde_json::from_slice(&res.body).context("unexpected response from the server")
    }
}

/// A token-authenticated client for one endpoint.
pub struct Api {
    endpoint: Url,
    token: String,
    kind: Token,
}

impl Api {
    pub fn new(endpoint: &Url, kind: Token, token: String) -> Api {
        Api {
            endpoint: endpoint.clone(),
            token,
            kind,
        }
    }

    /// `<endpoint>/api/sites/<segments...>`, each segment percent-encoded.
    pub fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.endpoint.clone();
        url.set_query(None);
        if let Ok(mut path) = url.path_segments_mut() {
            path.clear().extend(["api", "sites"]).extend(segments);
        }
        url
    }

    /// A request with this client's token and API version, for a caller
    /// that sets its own body or reads the response as a stream (`files`).
    pub fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        client()
            .request(method, url)
            .bearer_auth(&self.token)
            .header(API_VERSION_HEADER, API_VERSION)
    }

    fn unreachable(&self) -> String {
        format!(
            "cannot reach {}",
            crate::project::endpoint_str(&self.endpoint)
        )
    }

    /// Send a request from [`Api::request`] and return the response before
    /// its body is read. `Err` only when the server could not be reached.
    pub async fn start(&self, req: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        let res = req
            .send()
            .await
            .map_err(root_cause)
            .with_context(|| self.unreachable())?;
        static WARNED: AtomicBool = AtomicBool::new(false);
        if let Some(w) = older_server_warning(res.headers().get(API_VERSION_HEADER))
            && !WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!("{w}");
        }
        Ok(res)
    }

    /// A [`Response`] from a status and body this client received.
    pub fn response(&self, status: StatusCode, body: Vec<u8>) -> Response {
        Response {
            status,
            body,
            token: self.kind,
        }
    }

    /// Send a request from [`Api::request`] and read the whole response.
    pub async fn finish(&self, req: reqwest::RequestBuilder) -> anyhow::Result<Response> {
        let res = self.start(req).await?;
        let status = res.status();
        let body = res
            .bytes()
            .await
            .map_err(root_cause)
            .with_context(|| self.unreachable())?;
        Ok(self.response(status, body.to_vec()))
    }

    /// Send one request. `Err` only when the server could not be reached.
    pub async fn send(&self, method: Method, url: Url, body: Body) -> anyhow::Result<Response> {
        let req = self.request(method, url);
        let req = match body {
            Body::None => req,
            Body::Json(v) => req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(v.to_string()),
            Body::Bytes(b) => req.body(b),
        };
        self.finish(req).await
    }

    pub async fn call(
        &self,
        method: Method,
        segments: &[&str],
        body: Body,
    ) -> anyhow::Result<Response> {
        self.send(method, self.url(segments), body).await
    }
}

/// The most specific cause in reqwest's error chain ("Connection refused (os error 61)").
fn root_cause(e: reqwest::Error) -> anyhow::Error {
    let mut msg = e.to_string();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(&e);
    while let Some(s) = src {
        msg = s.to_string();
        src = s.source();
    }
    anyhow!(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_version_matches_the_server() {
        let server = include_str!("../../../crates/server/src/api.rs");
        assert!(
            server.contains(&format!("pub const API_VERSION: u32 = {API_VERSION};")),
            "API_VERSION differs from crates/server/src/api.rs"
        );
    }

    #[test]
    fn warns_only_about_an_older_server() {
        use reqwest::header::HeaderValue;
        let warn = |v: Option<&str>| {
            older_server_warning(
                v.map(HeaderValue::from_str)
                    .transpose()
                    .expect("value")
                    .as_ref(),
            )
        };
        assert_eq!(warn(Some(&API_VERSION.to_string())), None);
        assert_eq!(warn(Some(&(API_VERSION + 1).to_string())), None);
        assert_eq!(warn(Some("junk")), None);
        if API_VERSION > 1 {
            assert!(warn(None).is_some());
            assert!(warn(Some("1")).is_some());
        }
    }

    #[test]
    fn urls_encode_each_segment() {
        let api = Api::new(
            &Url::parse("http://localhost:3000").expect("url"),
            Token::Admin,
            "t".into(),
        );
        assert_eq!(
            api.url(&["my site", "domains", "a/b?c"]).as_str(),
            "http://localhost:3000/api/sites/my%20site/domains/a%2Fb%3Fc"
        );
        let mut files = api.url(&["s", "files"]);
        files
            .query_pairs_mut()
            .append_pair("path", "public/a b.css");
        assert_eq!(
            files.as_str(),
            "http://localhost:3000/api/sites/s/files?path=public%2Fa+b.css"
        );
    }

    #[test]
    fn error_messages_prefer_the_json_error_field() {
        let res = |status: u16, body: &str| Response {
            status: StatusCode::from_u16(status).expect("status"),
            body: body.as_bytes().to_vec(),
            token: Token::Admin,
        };
        assert_eq!(res(409, r#"{"error":"taken"}"#).describe(), "409: taken");
        assert_eq!(res(502, "bad gateway\n").describe(), "502: bad gateway");
        assert_eq!(res(500, "").describe(), "500 Internal Server Error");
    }
}
