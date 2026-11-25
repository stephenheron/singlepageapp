//! Host side of the VM's `fetch` (sandbox-runtime/fetch.js): JSON in, JSON out,
//! the same contract as src/sandbox.ts's `hostFetch`.
//!
//! SSRF: every hop's destination is checked (redirects are followed here, never
//! by the client). A hostname is resolved once per hop, every address is
//! validated, and the validated addresses are *pinned*: the client's resolver
//! only ever returns pinned addresses, so the connection goes to exactly what
//! was checked (no second lookup that a rebinding DNS server could answer
//! differently). IP-literal URLs never reach a resolver.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::config::{DnsResolver, SandboxConfig};
use crate::crypto::lenient_b64_decode;
use crate::ssrf;

#[derive(Deserialize)]
struct FetchRequest {
    url: Option<serde_json::Value>,
    method: Option<String>,
    headers: Option<Vec<(String, String)>>,
    body: Option<String>,
    #[serde(rename = "bodyB64")]
    body_b64: Option<String>,
    redirect: Option<String>,
}

#[derive(Serialize)]
struct FetchResponse {
    status: u16,
    #[serde(rename = "statusText")]
    status_text: String,
    url: String,
    redirected: bool,
    headers: Vec<(String, String)>,
    #[serde(flatten)]
    body: Body,
}

#[derive(Serialize)]
enum Body {
    #[serde(rename = "body")]
    Text(Option<String>),
    #[serde(rename = "bodyB64")]
    B64(String),
}

/// Validated addresses per hostname, for requests in flight.
#[derive(Default)]
struct Pins {
    map: Mutex<HashMap<String, (Vec<IpAddr>, usize)>>,
}

impl Pins {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Vec<IpAddr>, usize)>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Holds a pin for the duration of one hop.
struct PinGuard {
    pins: Arc<Pins>,
    host: String,
}

impl PinGuard {
    fn new(pins: &Arc<Pins>, host: &str, addrs: Vec<IpAddr>) -> Self {
        let mut map = pins.lock();
        let e = map
            .entry(host.to_owned())
            .or_insert_with(|| (Vec::new(), 0));
        // Concurrent hops to one name each validated their own answer; the latest wins.
        e.0 = addrs;
        e.1 += 1;
        Self {
            pins: pins.clone(),
            host: host.to_owned(),
        }
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut map = self.pins.lock();
        if let Some(e) = map.get_mut(&self.host) {
            e.1 -= 1;
            if e.1 == 0 {
                map.remove(&self.host);
            }
        }
    }
}

/// The client's only resolver: pinned addresses or nothing.
struct PinnedResolver(Arc<Pins>);

#[derive(Debug)]
struct Unpinned(String);
impl std::fmt::Display for Unpinned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "host {} was not validated", self.0)
    }
}
impl std::error::Error for Unpinned {}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let addrs = self.0.lock().get(name.as_str()).map(|(a, _)| a.clone());
        Box::pin(async move {
            match addrs {
                Some(a) => {
                    let it: Addrs = Box::new(a.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                    Ok(it)
                }
                None => Err(Box::new(Unpinned(name.as_str().to_owned()))
                    as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

pub(crate) struct Fetcher {
    client: Result<reqwest::Client, String>,
    pins: Arc<Pins>,
    dns: Arc<dyn DnsResolver>,
    allow: HashSet<String>,
    timeout: Duration,
    max_body: usize,
    max_redirects: usize,
}

const NULL_BODY_STATUSES: [u16; 3] = [204, 205, 304];

impl Fetcher {
    pub(crate) fn new(cfg: &SandboxConfig) -> Self {
        let pins = Arc::new(Pins::default());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(PinnedResolver(pins.clone())))
            .user_agent(concat!("singlepage-sandbox/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string());
        Self {
            client,
            pins,
            dns: cfg.dns.clone(),
            allow: cfg.unsafe_test_fetch_hosts.iter().cloned().collect(),
            timeout: cfg.fetch_timeout,
            max_body: cfg.fetch_max_body,
            max_redirects: cfg.fetch_max_redirects,
        }
    }

    /// `__host_fetch(json)`. Never fails: errors come back as `{"error": ...}`.
    pub(crate) async fn fetch(&self, args_json: String) -> String {
        let fail = |error: String| serde_json::json!({ "error": error }).to_string();
        let req: FetchRequest = match serde_json::from_str(&args_json) {
            Ok(r) => r,
            Err(e) => return fail(e.to_string()),
        };
        match tokio::time::timeout(self.timeout, self.fetch_inner(req)).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => fail(e),
            Err(_) => fail("The operation was aborted.".to_owned()),
        }
    }

    async fn fetch_inner(&self, req: FetchRequest) -> Result<String, String> {
        let client = self.client.as_ref().map_err(Clone::clone)?;
        let mut current = match req.url {
            Some(serde_json::Value::String(s)) => s,
            Some(other) => other.to_string(),
            None => "undefined".to_owned(),
        };
        let mut method = req.method.unwrap_or_else(|| "GET".to_owned());
        let mut body: Option<Vec<u8>> = match (req.body_b64, req.body) {
            (Some(b64), _) => Some(lenient_b64_decode(&b64)),
            (None, Some(s)) => Some(s.into_bytes()),
            (None, None) => None,
        };
        let mut headers = build_headers(req.headers.unwrap_or_default())?;
        let mode = req.redirect.unwrap_or_else(|| "follow".to_owned());

        for hop in 0.. {
            let u = Url::parse(&current).map_err(|_| format!("invalid url: {current}"))?;
            if u.scheme() != "http" && u.scheme() != "https" {
                return Err("protocol not allowed".to_owned());
            }
            let hostname = u.host_str().unwrap_or("").to_owned();
            let host_port = match u.port() {
                Some(p) => format!("{hostname}:{p}"),
                None => hostname.clone(),
            };
            let allowed = self.allow.contains(&host_port);
            let _pin = match u.host() {
                Some(Host::Domain(d)) => Some(
                    self.check_and_pin(d, u.port_or_known_default().unwrap_or(80), allowed)
                        .await?,
                ),
                Some(Host::Ipv4(ip)) if !allowed && ssrf::is_blocked_ip(IpAddr::V4(ip)) => {
                    return Err(format!("host not allowed ({hostname})"));
                }
                Some(Host::Ipv6(ip)) if !allowed && ssrf::is_blocked_ip(IpAddr::V6(ip)) => {
                    return Err(format!("host not allowed ({hostname})"));
                }
                Some(_) => None,
                None => return Err(format!("host not allowed ({hostname})")),
            };

            let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
            let mut rb = client.request(m, u.clone()).headers(headers.clone());
            if let Some(b) = &body {
                rb = rb.body(b.clone());
            }
            let mut res = rb.send().await.map_err(error_chain)?;
            let status = res.status().as_u16();

            let is_redirect =
                (300..400).contains(&status) && res.headers().contains_key("location");
            if is_redirect && mode == "error" {
                return Err("redirect not allowed (redirect: \"error\")".to_owned());
            }
            if is_redirect && mode == "follow" {
                if hop >= self.max_redirects {
                    return Err("too many redirects".to_owned());
                }
                let loc = res
                    .headers()
                    .get("location")
                    .map(|v| latin1(v.as_bytes()))
                    .unwrap_or_default();
                current = u
                    .join(&loc)
                    .map_err(|_| "invalid redirect location".to_owned())?
                    .to_string();
                // 307/308 keep method and body; 301/302/303 drop to GET without a
                // body so a sensitive request body is never replayed elsewhere.
                if status != 307 && status != 308 {
                    method = "GET".to_owned();
                    body = None;
                    headers.remove("content-type");
                    headers.remove("content-length");
                }
                continue;
            }

            let declared = res
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            if declared.is_some_and(|n| n > self.max_body as u64) {
                return Err("response too large".to_owned());
            }
            let mut buf: Vec<u8> = Vec::new();
            while let Some(chunk) = res.chunk().await.map_err(error_chain)? {
                if buf.len() + chunk.len() > self.max_body {
                    return Err("response too large".to_owned());
                }
                buf.extend_from_slice(&chunk);
            }

            let status_text = res
                .extensions()
                .get::<hyper::ext::ReasonPhrase>()
                .map(|r| latin1(r.as_bytes()))
                .or_else(|| res.status().canonical_reason().map(str::to_owned))
                .unwrap_or_default();
            let out_headers = response_headers(res.headers());
            let null_body = NULL_BODY_STATUSES.contains(&status) || method == "HEAD";
            let body = if null_body {
                Body::Text(None)
            } else {
                // TextDecoder("utf-8", { fatal: true }): strict, and drops a BOM.
                let bytes = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf);
                match std::str::from_utf8(bytes) {
                    Ok(s) => Body::Text(Some(s.to_owned())),
                    Err(_) => Body::B64(STANDARD.encode(&buf)),
                }
            };
            let out = FetchResponse {
                status,
                status_text,
                url: u.to_string(),
                redirected: hop > 0,
                headers: out_headers,
                body,
            };
            return serde_json::to_string(&out).map_err(|e| e.to_string());
        }
        unreachable!("the hop loop only exits by returning")
    }

    /// Resolve `host` once, validate every address (unless allow-listed), and pin
    /// the result for this hop.
    async fn check_and_pin(
        &self,
        host: &str,
        port: u16,
        allowed: bool,
    ) -> Result<PinGuard, String> {
        if !allowed && ssrf::is_blocked_host(host) {
            return Err(format!("host not allowed ({host})"));
        }
        let addrs = self.dns.lookup(host, port).await.unwrap_or_default();
        if !allowed {
            if let Some(reason) = ssrf::blocked_host_reason(host, || Ok::<_, ()>(addrs.clone())) {
                return Err(format!("{reason} ({host})"));
            }
        } else if addrs.is_empty() {
            return Err(format!("host did not resolve ({host})"));
        }
        Ok(PinGuard::new(&self.pins, host, addrs))
    }
}

/// `new Headers(list)`: names lower-cased, values trimmed, repeats joined with
/// ", ". `content-length` is recomputed by the client.
fn build_headers(list: Vec<(String, String)>) -> Result<HeaderMap, String> {
    let mut combined: Vec<(HeaderName, String)> = Vec::new();
    for (k, v) in list {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|_| format!("invalid header name: {k}"))?;
        if name == reqwest::header::CONTENT_LENGTH {
            continue;
        }
        let v = v.trim_matches([' ', '\t', '\n', '\r']).to_owned();
        match combined.iter_mut().find(|(n, _)| *n == name) {
            Some((_, existing)) => {
                existing.push_str(", ");
                existing.push_str(&v);
            }
            None => combined.push((name, v)),
        }
    }
    let mut map = HeaderMap::new();
    for (name, v) in combined {
        let value =
            HeaderValue::from_str(&v).map_err(|_| format!("invalid header value for {name}"))?;
        map.insert(name, value);
    }
    Ok(map)
}

/// Response headers the way `res.headers.forEach` + `getSetCookie()` produced
/// them: sorted names, repeats joined with ", ", the decoded body's
/// content-encoding/content-length dropped, then one entry per set-cookie.
fn response_headers(h: &HeaderMap) -> Vec<(String, String)> {
    let mut sorted: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut cookies = Vec::new();
    for (k, v) in h {
        let v = latin1(v.as_bytes());
        match k.as_str() {
            "content-encoding" | "content-length" => {}
            "set-cookie" => cookies.push(v),
            name => sorted.entry(name).or_default().push(v),
        }
    }
    let mut out: Vec<(String, String)> = sorted
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.join(", ")))
        .collect();
    out.extend(cookies.into_iter().map(|c| ("set-cookie".to_owned(), c)));
    out
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

/// A reqwest error with its causes ("error sending request: connection refused").
fn error_chain(e: reqwest::Error) -> String {
    if e.is_timeout() {
        return "The operation was aborted.".to_owned();
    }
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        let part = s.to_string();
        if !msg.contains(&part) {
            msg.push_str(": ");
            msg.push_str(&part);
        }
        src = s.source();
    }
    msg
}
