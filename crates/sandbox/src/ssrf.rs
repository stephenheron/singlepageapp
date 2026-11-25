//! The SSRF guard for sandbox `fetch`: which destinations are off limits.
//!
//! Same rules as src/sandbox.ts's `isBlockedHost` / `blockedHostReason`
//! (loopback, "this network", RFC 1918, link-local incl. cloud metadata, IPv6
//! loopback / unspecified / link-local / ULA, `localhost` names), but checked
//! on parsed [`IpAddr`]s rather than strings, so every spelling of an address is
//! caught: IPv4-mapped IPv6 in hex form (`::ffff:7f00:1`, which is what URL
//! parsing produces from `[::ffff:127.0.0.1]`) and the deprecated
//! IPv4-compatible form (`::7f00:1`) both evaluate the embedded IPv4 address.
//!
//! One deliberate change: Bun's string check also blocked any *hostname*
//! starting with `fc` or `fd` (meant for IPv6 ULA literals), so e.g.
//! `fdic.gov` was refused. Here the ULA rule only applies to IPv6 addresses.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether connecting to `ip` is refused.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 127 // loopback
        || a == 10
        || a == 0 // "this network", incl. 0.0.0.0
        || (a == 192 && b == 168)
        || (a == 169 && b == 254) // link-local, incl. cloud metadata 169.254.169.254
        || (a == 172 && (16..=31).contains(&b))
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    // ::ffff:a.b.c.d (mapped) and ::a.b.c.d (compatible) -> the embedded IPv4.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(v4);
    }
    let seg = ip.segments();
    if seg[..6] == [0; 6] {
        return is_blocked_v4(Ipv4Addr::from_bits(ip.to_bits() as u32));
    }
    (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (seg[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
}

/// The literal check on a URL hostname (`isBlockedHost`): blocked IP literals
/// (with or without IPv6 brackets) and `localhost` / `*.localhost`. Names are
/// not resolved here; see [`blocked_host_reason`].
pub fn is_blocked_host(hostname: &str) -> bool {
    let h = hostname.to_ascii_lowercase();
    let h = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&h);
    if h.is_empty() || h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    // An IPv6 zone id ("fe80::1%eth0") doesn't change the address.
    let addr = h.split_once('%').map_or(h, |(a, _)| a);
    if let Ok(ip) = addr.parse::<IpAddr>() {
        return is_blocked_ip(ip);
    }
    // Dotted quads std rejects but Bun's regex accepted ("127.000.0.1", "10.0.0.999"):
    // judged on the first two numbers, as before.
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let n = |i: usize| parts[i].parse::<u16>().unwrap_or(u16::MAX);
        let (a, b) = (n(0), n(1));
        return a == 127
            || a == 10
            || a == 0
            || (a == 192 && b == 168)
            || (a == 169 && b == 254)
            || (a == 172 && (16..=31).contains(&b));
    }
    false
}

/// `blockedHostReason`: rejects blocked literals up front, then rejects the name
/// if it did not resolve or if ANY resolved address is blocked (a public name
/// with a private A record, i.e. DNS rebinding). `resolved` is the outcome of
/// resolving `hostname`; it is only consulted for names that pass the literal
/// check. Returns `None` when the host is allowed.
pub fn blocked_host_reason<E>(
    hostname: &str,
    resolved: impl FnOnce() -> Result<Vec<IpAddr>, E>,
) -> Option<&'static str> {
    if is_blocked_host(hostname) {
        return Some("host not allowed");
    }
    let addrs = match resolved() {
        Ok(a) if !a.is_empty() => a,
        _ => return Some("host did not resolve"),
    };
    if addrs.into_iter().any(is_blocked_ip) {
        return Some("host resolves to a blocked address");
    }
    None
}
