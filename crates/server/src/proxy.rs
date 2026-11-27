//! Who the client is when the server sits behind reverse proxies.
//!
//! `X-Forwarded-For` and `X-Forwarded-Proto` are believed only when the TCP
//! peer is a trusted proxy (`SINGLEPAGE_TRUSTED_PROXIES`, by default the
//! loopback and private ranges, where the documented Caddy → kamal-proxy
//! chain connects from). A client connecting directly from a public address
//! can't choose its own rate-limit bucket or claim HTTPS.
//!
//! The client address is found by walking `X-Forwarded-For` from the right
//! (the entry the nearest proxy appended) past every trusted hop: the first
//! untrusted address is the client. If every hop is trusted, the leftmost
//! entry is used; an entry that isn't an IP address stops the walk at the hop
//! before it.

use std::net::{IpAddr, SocketAddr};

use axum::http::{HeaderMap, header::HeaderName};
use ipnet::IpNet;

/// The address ranges whose connections may set forwarded headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedProxies(Vec<IpNet>);

/// The default: loopback, RFC 1918 private IPv4 and IPv6 unique-local
/// addresses (Docker networks included).
pub const DEFAULT_TRUSTED_PROXIES: &str =
    "127.0.0.0/8,::1/128,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7";

impl TrustedProxies {
    /// Comma-separated CIDRs or bare addresses; empty (or only commas and
    /// spaces) trusts nothing.
    pub fn parse(raw: &str) -> Result<TrustedProxies, String> {
        let mut nets = Vec::new();
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let net = match item.parse::<IpNet>() {
                Ok(n) => n,
                Err(_) => item
                    .parse::<IpAddr>()
                    .map(IpNet::from)
                    .map_err(|_| format!("{item:?} is not an IP address or CIDR range"))?,
            };
            nets.push(net.trunc());
        }
        Ok(TrustedProxies(nets))
    }

    pub fn default_ranges() -> TrustedProxies {
        // The constant is valid by construction (see the unit test).
        TrustedProxies::parse(DEFAULT_TRUSTED_PROXIES).unwrap_or(TrustedProxies(Vec::new()))
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.iter().any(|n| n.contains(&ip))
    }
}

/// What the server believes about the client of one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Client {
    /// The client's address (`None` only without a peer address, in tests).
    pub ip: Option<IpAddr>,
    /// The client reached the proxy over HTTPS (`X-Forwarded-Proto: https`
    /// from a trusted peer). Without a proxy the server only speaks HTTP.
    pub https: bool,
}

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");

/// The client of a request from `peer` carrying `headers`.
pub fn client(headers: &HeaderMap, peer: Option<SocketAddr>, trusted: &TrustedProxies) -> Client {
    let Some(peer) = peer.map(|p| p.ip().to_canonical()) else {
        return Client {
            ip: None,
            https: false,
        };
    };
    if !trusted.contains(peer) {
        return Client {
            ip: Some(peer),
            https: false,
        };
    }
    let mut ip = peer;
    // Repeated headers are one list, in order.
    let hops: Vec<&str> = headers
        .get_all(X_FORWARDED_FOR)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    for hop in hops.into_iter().rev() {
        let Ok(addr) = hop.parse::<IpAddr>() else {
            break;
        };
        ip = addr.to_canonical();
        if !trusted.contains(ip) {
            break;
        }
    }
    // The proxy nearest the client records the scheme first.
    let https = headers
        .get(X_FORWARDED_PROTO)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"));
    Client {
        ip: Some(ip),
        https,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn default_ranges_parse() {
        let t = TrustedProxies::default_ranges();
        assert_eq!(t.0.len(), 6);
        for ip in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "10.0.0.5",
            "172.18.0.2",
            "192.168.1.1",
            "fd00::1",
        ] {
            assert!(t.contains(ip.parse().expect("ip")), "{ip}");
        }
        for ip in [
            "203.0.113.1",
            "172.32.0.1",
            "172.15.255.255",
            "::ffff:8.8.8.8",
            "fe80::1",
            "2001:db8::1",
        ] {
            assert!(!t.contains(ip.parse().expect("ip")), "{ip}");
        }
    }

    #[test]
    fn parsing() {
        assert_eq!(TrustedProxies::parse(""), Ok(TrustedProxies(vec![])));
        assert_eq!(TrustedProxies::parse(" , "), Ok(TrustedProxies(vec![])));
        let t = TrustedProxies::parse("10.1.2.3, 2001:db8::/32, 192.168.7.9/24").expect("parse");
        assert!(t.contains("10.1.2.3".parse().expect("ip")));
        assert!(!t.contains("10.1.2.4".parse().expect("ip")));
        assert!(t.contains("2001:db8:1::5".parse().expect("ip")));
        assert!(t.contains("192.168.7.200".parse().expect("ip")));
        for bad in ["10.0.0.0/33", "nope", "10.0.0", "::1/129"] {
            assert!(TrustedProxies::parse(bad).is_err(), "{bad}");
        }
    }

    fn headers(xff: &[&str], proto: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in xff {
            h.append("x-forwarded-for", HeaderValue::from_str(v).expect("hv"));
        }
        if let Some(p) = proto {
            h.insert("x-forwarded-proto", HeaderValue::from_str(p).expect("hv"));
        }
        h
    }

    #[test]
    fn client_address() {
        let trusted = TrustedProxies::default_ranges();
        let proxy: SocketAddr = "[::ffff:172.18.0.3]:5000".parse().expect("addr");
        let public: SocketAddr = "198.51.100.20:5000".parse().expect("addr");
        let ip = |xff: &[&str], peer: SocketAddr| {
            client(&headers(xff, None), Some(peer), &trusted)
                .ip
                .map(|i| i.to_string())
        };
        assert_eq!(ip(&[], proxy).as_deref(), Some("172.18.0.3"));
        assert_eq!(ip(&["203.0.113.5"], proxy).as_deref(), Some("203.0.113.5"));
        // A prepended (spoofed) entry is ignored: the rightmost untrusted one wins.
        assert_eq!(
            ip(&["198.51.100.7, 203.0.113.5"], proxy).as_deref(),
            Some("203.0.113.5")
        );
        // Trusted hops are skipped.
        assert_eq!(
            ip(&["203.0.113.5, 10.0.0.5, 127.0.0.1"], proxy).as_deref(),
            Some("203.0.113.5")
        );
        // All trusted: the leftmost.
        assert_eq!(
            ip(&["10.1.1.1, 192.168.0.9"], proxy).as_deref(),
            Some("10.1.1.1")
        );
        // Repeated headers form one list.
        assert_eq!(
            ip(&["203.0.113.1", "203.0.113.2"], proxy).as_deref(),
            Some("203.0.113.2")
        );
        // Canonical forms: case, IPv4-mapped.
        assert_eq!(
            ip(&[" 2001:DB8::1 "], proxy).as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            ip(&["::ffff:203.0.113.9"], proxy).as_deref(),
            Some("203.0.113.9")
        );
        // A non-address stops the walk at the hop before it.
        assert_eq!(
            ip(&["203.0.113.5, junk"], proxy).as_deref(),
            Some("172.18.0.3")
        );
        assert_eq!(ip(&["junk, 10.0.0.9"], proxy).as_deref(), Some("10.0.0.9"));
        // An untrusted peer's headers are ignored.
        assert_eq!(
            ip(&["203.0.113.5"], public).as_deref(),
            Some("198.51.100.20")
        );
        assert_eq!(client(&HeaderMap::new(), None, &trusted).ip, None);
        // Trusting nothing ignores the headers even from loopback.
        let none = TrustedProxies::parse("").expect("parse");
        let lo: SocketAddr = "127.0.0.1:1".parse().expect("addr");
        assert_eq!(
            client(&headers(&["203.0.113.5"], None), Some(lo), &none).ip,
            Some("127.0.0.1".parse().expect("ip"))
        );
    }

    #[test]
    fn https_only_from_a_trusted_peer() {
        let trusted = TrustedProxies::default_ranges();
        let proxy: SocketAddr = "10.0.0.2:1".parse().expect("addr");
        let public: SocketAddr = "198.51.100.20:1".parse().expect("addr");
        let https =
            |proto: Option<&str>, peer| client(&headers(&[], proto), Some(peer), &trusted).https;
        assert!(https(Some("https"), proxy));
        assert!(https(Some(" HTTPS , http"), proxy));
        assert!(!https(Some("http, https"), proxy));
        assert!(!https(None, proxy));
        assert!(!https(Some("https"), public));
    }
}
