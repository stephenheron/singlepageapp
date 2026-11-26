//! Host side of the VM's `fetch` (runtime/fetch.js). The engine turns the
//! JS request object into a [`FetchRequest`] and the [`FetchResponse`] back
//! into a JS object; bodies are bytes both ways.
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

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use url::{Host, Url};

use crate::config::{DnsResolver, SandboxConfig};
use crate::ssrf;

/// What `fetch` asks the host for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchRequest {
    pub url: String,
    pub method: String,
    /// In order; repeated names are joined with ", ".
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// `follow`, `manual` or `error`.
    pub redirect: String,
}

/// What the host answers. `body` is `None` for a null-body status (204,
/// 205, 304) or a HEAD request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchResponse {
    pub status: u16,
    pub status_text: String,
    pub url: String,
    pub redirected: bool,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Redirect {
    Follow,
    Manual,
    Error,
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

    /// `__host_fetch(request)`. `Err` is the reason the request failed.
    pub(crate) async fn fetch(&self, req: FetchRequest) -> Result<FetchResponse, String> {
        match tokio::time::timeout(self.timeout, self.fetch_inner(req)).await {
            Ok(out) => out,
            Err(_) => Err("The operation was aborted.".to_owned()),
        }
    }

    async fn fetch_inner(&self, req: FetchRequest) -> Result<FetchResponse, String> {
        let client = self.client.as_ref().map_err(Clone::clone)?;
        let mode = match req.redirect.as_str() {
            "follow" => Redirect::Follow,
            "manual" => Redirect::Manual,
            "error" => Redirect::Error,
            other => return Err(format!("invalid redirect mode {other:?}")),
        };
        let mut current = req.url;
        let mut method = req.method;
        let mut body = req.body;
        let mut headers = build_headers(req.headers)?;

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
            if is_redirect && mode == Redirect::Error {
                return Err("redirect not allowed (redirect: \"error\")".to_owned());
            }
            if is_redirect && mode == Redirect::Follow {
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
            let null_body = NULL_BODY_STATUSES.contains(&status) || method == "HEAD";
            return Ok(FetchResponse {
                status,
                status_text,
                url: u.to_string(),
                redirected: hop > 0,
                headers: response_headers(res.headers()),
                body: (!null_body).then_some(buf),
            });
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
