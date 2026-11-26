//! Server configuration from the environment (mirrors `src/config.ts` plus the
//! admin-token check from `src/api.ts`).
//!
//! Numbers are parsed with JavaScript `Number()` semantics so a given env file
//! means the same thing to both servers. The Bun server re-reads the quota and
//! rate-limit vars on every request (so its unit tests can tweak them); a
//! deployed server's env never changes, so here they are read once at startup.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use axum::http::HeaderMap;

use crate::js;
use crate::memory::{self, ContextCap};
use crate::node_path;

/// Default global request-body cap: 25 MiB (`MAX_REQUEST_BODY_BYTES`).
pub const DEFAULT_MAX_BODY_BYTES: u64 = 25 * 1024 * 1024;
/// Fixed per-value cap for browser-writable KV (`MAX_KV_VALUE_BYTES`); not env-tunable.
pub const MAX_KV_VALUE_BYTES: u64 = 256 * 1024;

/// Per-site KV storage quota (`kvQuota()`), consumed by the KV store (phase 3).
/// Kept as `f64` because the Bun server compares against `Number(env)`, which
/// can be fractional or NaN (NaN disables a check); phase 3 must preserve that.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KvQuota {
    pub bytes: f64,
    pub rows: f64,
    pub user_keys: f64,
}

/// A token bucket's refill rate and size (`rateLimits()`), consumed in phase 4.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    pub rps: f64,
    pub burst: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimits {
    /// `/__fn/*`: every request drives a sandbox run.
    pub r#fn: RateLimit,
    /// `/__kv` and `/__me/kv` mutations.
    pub write: RateLimit,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// `PORT` (default 3000). 0 binds an ephemeral port.
    pub port: u16,
    /// `BASE_DOMAIN` (default `localhost`); sites are `<site>.<BASE_DOMAIN>`.
    pub base_domain: String,
    /// `SINGLEPAGE_APP_TOKEN`: the admin token. Required.
    pub app_token: String,
    /// Absolute, lexically normalised sites directory.
    pub sites_dir: PathBuf,
    /// `SINGLEPAGE_MAX_BODY_BYTES`: host-memory backstop for every request body.
    pub max_body_bytes: u64,
    pub kv_quota: KvQuota,
    pub rate_limits: RateLimits,
    /// HMAC key for the `sp_uid` identity cookie (`authSecret()`):
    /// `SINGLEPAGE_AUTH_SECRET` when set and non-empty, otherwise the hex
    /// SHA-256 of `sp-identity:<admin token>`.
    pub auth_secret: String,
    /// `SINGLEPAGE_PUBLIC_IPS`: this server's addresses for custom-domain DNS
    /// checks (trimmed, lowercased, empty entries dropped). Empty means
    /// "whatever `BASE_DOMAIN` resolves to".
    pub public_ips: Vec<String>,
    /// TEST SUPPORT, never set in production: `SINGLEPAGE_UNSAFE_TEST_DNS`,
    /// `host=ip,ip;host=ip`. Hosts listed here resolve to exactly these
    /// addresses (`host=` to none) without touching real DNS.
    pub unsafe_test_dns: HashMap<String, Vec<String>>,
    /// How often pending custom domains are re-checked: 10 minutes, or
    /// `SINGLEPAGE_DOMAIN_SWEEP_MS` (test support, never set in production).
    pub domain_sweep: Duration,
    /// TEST SUPPORT, never set in production: `SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS`,
    /// comma-separated `host:port` entries the sandbox fetch SSRF guard lets
    /// through (so a test can fetch from a local server).
    pub unsafe_test_fetch_hosts: Vec<String>,
    /// The sandbox's global context cap (`SandboxConfig::max_contexts_total`):
    /// `SINGLEPAGE_MAX_CONTEXTS` if set, otherwise sized from the memory
    /// detected at startup (see [`memory`]).
    pub max_contexts: ContextCap,
}

/// Default pending-domain sweep interval (`SWEEP_MS` in `domains.ts`).
pub const DEFAULT_DOMAIN_SWEEP: Duration = Duration::from_secs(10 * 60);

/// `authSecret()`: an explicit secret wins (so it can rotate independently of
/// the admin token); otherwise one derived from the admin token, hashed so the
/// raw token is never the signing key.
pub fn auth_secret(explicit: Option<&str>, app_token: &str) -> String {
    match explicit.filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None => Sha256::digest(format!("sp-identity:{app_token}").as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    }
}

/// Parse `SINGLEPAGE_UNSAFE_TEST_DNS` (`host=ip,ip;host=ip`). Hosts are
/// lowercased without a trailing dot; addresses must parse as IPs.
pub fn parse_test_dns(raw: &str) -> Result<HashMap<String, Vec<String>>, String> {
    let mut map = HashMap::new();
    for entry in raw.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let (host, ips) = entry
            .split_once('=')
            .ok_or_else(|| format!("entry {entry:?} has no '='"))?;
        let host = host.trim().to_ascii_lowercase();
        let host = host.strip_suffix('.').unwrap_or(&host).to_owned();
        if host.is_empty() {
            return Err(format!("entry {entry:?} has no host"));
        }
        let mut list = Vec::new();
        for ip in ips.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let parsed: IpAddr = ip
                .parse()
                .map_err(|_| format!("{ip:?} (for {host}) is not an IP address"))?;
            list.push(parsed.to_string());
        }
        map.insert(host, list);
    }
    Ok(map)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// Same wording as the Bun server, which exits 1 with this on stderr.
    MissingAppToken,
    Invalid {
        var: &'static str,
        value: String,
        expected: &'static str,
    },
    NotUnicode(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::MissingAppToken => f.write_str(
                "SINGLEPAGE_APP_TOKEN is required. Set it to a shared secret and restart.",
            ),
            ConfigError::Invalid {
                var,
                value,
                expected,
            } => {
                write!(f, "{var}={value:?} is invalid: expected {expected}")
            }
            ConfigError::NotUnicode(var) => write!(f, "{var} is not valid UTF-8"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Read the process environment; relative paths resolve against the
    /// current working directory.
    pub fn from_env() -> Result<Config, ConfigError> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Config::from_lookup(|k| std::env::var_os(k), &cwd)
    }

    /// Build a config from an arbitrary variable source (tests use a map, so
    /// they never mutate the process environment).
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<OsString>,
        cwd: &Path,
    ) -> Result<Config, ConfigError> {
        let get = |var: &'static str| -> Result<Option<String>, ConfigError> {
            lookup(var)
                .map(|v| v.into_string().map_err(|_| ConfigError::NotUnicode(var)))
                .transpose()
        };
        // `Number(process.env.X ?? default)`: an unset var takes the default,
        // a set one (even "") goes through Number().
        let number = |var: &'static str, default: f64| -> Result<f64, ConfigError> {
            Ok(get(var)?.map_or(default, |v| js::to_number(&v)))
        };

        let port_raw = get("PORT")?;
        let port = match port_raw.as_deref().map(js::to_number) {
            None => 3000,
            Some(n) if n.fract() == 0.0 && (0.0..=65535.0).contains(&n) => n as u16,
            Some(_) => {
                return Err(ConfigError::Invalid {
                    var: "PORT",
                    value: port_raw.unwrap_or_default(),
                    expected: "an integer port in 0..=65535",
                });
            }
        };

        let base_domain = get("BASE_DOMAIN")?.unwrap_or_else(|| "localhost".to_owned());

        let app_token = get("SINGLEPAGE_APP_TOKEN")?.unwrap_or_default();
        if app_token.is_empty() {
            return Err(ConfigError::MissingAppToken);
        }

        // An empty override counts as unset (the TS checks truthiness). The
        // Bun default is `<repo>/sites`; the binary has no repo, so it is
        // `./sites` under the working directory (`/app/sites` in the image).
        let sites_dir = match lookup("SINGLEPAGE_SITES_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => node_path::resolve_path(cwd, Path::new(&dir)),
            None => node_path::resolve_path(cwd, Path::new("sites")),
        };

        let max_raw = get("SINGLEPAGE_MAX_BODY_BYTES")?;
        let max_body_bytes = match max_raw.as_deref().map(js::to_number) {
            None => DEFAULT_MAX_BODY_BYTES,
            Some(n) if n.is_finite() && n >= 0.0 => n.floor() as u64,
            Some(_) => {
                return Err(ConfigError::Invalid {
                    var: "SINGLEPAGE_MAX_BODY_BYTES",
                    value: max_raw.unwrap_or_default(),
                    expected: "a non-negative number of bytes",
                });
            }
        };

        let auth_secret = auth_secret(get("SINGLEPAGE_AUTH_SECRET")?.as_deref(), &app_token);
        let public_ips = get("SINGLEPAGE_PUBLIC_IPS")?
            .unwrap_or_default()
            .split(',')
            .map(|s| js::trim(s).to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let test_dns_raw = get("SINGLEPAGE_UNSAFE_TEST_DNS")?.unwrap_or_default();
        let unsafe_test_dns = parse_test_dns(&test_dns_raw).map_err(|_| ConfigError::Invalid {
            var: "SINGLEPAGE_UNSAFE_TEST_DNS",
            value: test_dns_raw.clone(),
            expected: "host=ip,ip;host=ip",
        })?;
        let sweep_raw = get("SINGLEPAGE_DOMAIN_SWEEP_MS")?;
        let domain_sweep = match sweep_raw.as_deref().map(js::to_number) {
            None => DEFAULT_DOMAIN_SWEEP,
            Some(n) if n.is_finite() && n >= 1.0 => Duration::from_millis(n as u64),
            Some(_) => {
                return Err(ConfigError::Invalid {
                    var: "SINGLEPAGE_DOMAIN_SWEEP_MS",
                    value: sweep_raw.unwrap_or_default(),
                    expected: "a positive number of milliseconds",
                });
            }
        };

        let unsafe_test_fetch_hosts = singlepage_sandbox::SandboxConfig::parse_test_fetch_hosts(
            &get("SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS")?.unwrap_or_default(),
        );

        let max_contexts_raw = get("SINGLEPAGE_MAX_CONTEXTS")?;
        let max_contexts_override = match max_contexts_raw.as_deref() {
            None => None,
            Some(raw) => {
                Some(
                    memory::parse_max_contexts(raw).ok_or_else(|| ConfigError::Invalid {
                        var: "SINGLEPAGE_MAX_CONTEXTS",
                        value: raw.to_owned(),
                        expected: "a positive integer",
                    })?,
                )
            }
        };
        let max_contexts = match max_contexts_override {
            Some(n) => ContextCap::resolve(Some(n), None),
            None => ContextCap::resolve(None, memory::detect_memory_bytes()),
        };

        Ok(Config {
            port,
            base_domain,
            app_token,
            sites_dir,
            max_body_bytes,
            kv_quota: KvQuota {
                bytes: number("SINGLEPAGE_MAX_SITE_KV_BYTES", 5.0 * 1024.0 * 1024.0)?,
                rows: number("SINGLEPAGE_MAX_SITE_KV_ROWS", 10_000.0)?,
                user_keys: number("SINGLEPAGE_MAX_USER_KV_KEYS", 100.0)?,
            },
            rate_limits: RateLimits {
                r#fn: RateLimit {
                    rps: number("SINGLEPAGE_RL_FN_RPS", 10.0)?,
                    burst: number("SINGLEPAGE_RL_FN_BURST", 30.0)?,
                },
                write: RateLimit {
                    rps: number("SINGLEPAGE_RL_WRITE_RPS", 20.0)?,
                    burst: number("SINGLEPAGE_RL_WRITE_BURST", 60.0)?,
                },
            },
            auth_secret,
            public_ips,
            unsafe_test_dns,
            domain_sweep,
            unsafe_test_fetch_hosts,
            max_contexts,
        })
    }

    /// The scheme + authority the client reached us on (`requestOrigin`), for
    /// building absolute URLs. Behind the proxy, `x-forwarded-proto` carries the
    /// real scheme and `Host` the public authority; the listen port never leaks.
    pub fn request_origin(&self, headers: &HeaderMap) -> (String, String) {
        let forwarded = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|v| js::trim(v.split(',').next().unwrap_or("")))
            .filter(|s| !s.is_empty());
        // `new URL(req.url).protocol`: always plain http (TLS ends at the proxy).
        let scheme = forwarded.unwrap_or("http").to_owned();
        let authority = match headers.get("host") {
            Some(h) => String::from_utf8_lossy(h.as_bytes()).into_owned(),
            None => format!("{}:{}", self.base_domain, self.port),
        };
        (scheme, authority)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned(), Path::new("/work"))
    }

    #[test]
    fn defaults() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        assert_eq!(c.port, 3000);
        assert_eq!(c.base_domain, "localhost");
        assert_eq!(c.sites_dir, PathBuf::from("/work/sites"));
        assert_eq!(c.max_body_bytes, 25 * 1024 * 1024);
        assert_eq!(
            c.kv_quota,
            KvQuota {
                bytes: 5242880.0,
                rows: 10000.0,
                user_keys: 100.0
            }
        );
        assert_eq!(
            c.rate_limits.r#fn,
            RateLimit {
                rps: 10.0,
                burst: 30.0
            }
        );
        assert_eq!(
            c.rate_limits.write,
            RateLimit {
                rps: 20.0,
                burst: 60.0
            }
        );
    }

    #[test]
    fn token_required() {
        assert_eq!(
            cfg(&[]).expect_err("missing token"),
            ConfigError::MissingAppToken
        );
        assert_eq!(
            cfg(&[("SINGLEPAGE_APP_TOKEN", "")]).expect_err("missing token"),
            ConfigError::MissingAppToken
        );
        assert_eq!(
            ConfigError::MissingAppToken.to_string(),
            "SINGLEPAGE_APP_TOKEN is required. Set it to a shared secret and restart."
        );
    }

    #[test]
    fn overrides() {
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("PORT", " 0x10 "),
            ("BASE_DOMAIN", "example.com"),
            ("SINGLEPAGE_SITES_DIR", "data/../tmp/./s/"),
            ("SINGLEPAGE_MAX_BODY_BYTES", "1e3"),
            ("SINGLEPAGE_RL_FN_RPS", "abc"),
        ])
        .expect("config");
        assert_eq!(c.port, 16);
        assert_eq!(c.base_domain, "example.com");
        assert_eq!(c.sites_dir, PathBuf::from("/work/tmp/s"));
        assert_eq!(c.max_body_bytes, 1000);
        assert!(c.rate_limits.r#fn.rps.is_nan());
    }

    #[test]
    fn empty_sites_dir_is_default_and_absolute_kept() {
        let c =
            cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), ("SINGLEPAGE_SITES_DIR", "")]).expect("config");
        assert_eq!(c.sites_dir, PathBuf::from("/work/sites"));
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_SITES_DIR", "/srv//x/"),
        ])
        .expect("config");
        assert_eq!(c.sites_dir, PathBuf::from("/srv/x"));
    }

    #[test]
    fn bad_numbers_refuse_to_start() {
        assert!(cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), ("PORT", "http")]).is_err());
        assert!(cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), ("PORT", "70000")]).is_err());
        assert!(
            cfg(&[
                ("SINGLEPAGE_APP_TOKEN", "t"),
                ("SINGLEPAGE_MAX_BODY_BYTES", "-1")
            ])
            .is_err()
        );
    }

    #[test]
    fn identity_secret() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "fixture-admin-token")]).expect("config");
        // hex SHA-256 of "sp-identity:fixture-admin-token"
        assert_eq!(c.auth_secret.len(), 64);
        assert_eq!(c.auth_secret, auth_secret(None, "fixture-admin-token"));
        assert_eq!(c.auth_secret, auth_secret(Some(""), "fixture-admin-token"));
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_AUTH_SECRET", "explicit"),
        ])
        .expect("config");
        assert_eq!(c.auth_secret, "explicit");
    }

    #[test]
    fn domain_settings() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        assert!(c.public_ips.is_empty());
        assert!(c.unsafe_test_dns.is_empty());
        assert_eq!(c.domain_sweep, DEFAULT_DOMAIN_SWEEP);
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_PUBLIC_IPS", " 203.0.113.10 , ,2001:DB8::1"),
            (
                "SINGLEPAGE_UNSAFE_TEST_DNS",
                "A.Example.=203.0.113.10, 2001:DB8::1 ; none.example= ;",
            ),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "250"),
        ])
        .expect("config");
        assert_eq!(c.public_ips, vec!["203.0.113.10", "2001:db8::1"]);
        assert_eq!(
            c.unsafe_test_dns.get("a.example"),
            Some(&vec!["203.0.113.10".to_owned(), "2001:db8::1".to_owned()])
        );
        assert_eq!(c.unsafe_test_dns.get("none.example"), Some(&vec![]));
        assert_eq!(c.domain_sweep, Duration::from_millis(250));
        for (var, bad) in [
            ("SINGLEPAGE_UNSAFE_TEST_DNS", "a.example"),
            ("SINGLEPAGE_UNSAFE_TEST_DNS", "a.example=nope"),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "0"),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "soon"),
        ] {
            assert!(
                cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), (var, bad)]).is_err(),
                "{var}={bad}"
            );
        }
    }

    #[test]
    fn test_fetch_hosts() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        assert!(c.unsafe_test_fetch_hosts.is_empty());
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            (
                "SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS",
                " 127.0.0.1:8080, ,[::1]:9 ",
            ),
        ])
        .expect("config");
        assert_eq!(c.unsafe_test_fetch_hosts, vec!["127.0.0.1:8080", "[::1]:9"]);
    }

    #[test]
    fn max_contexts_override() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        assert_ne!(c.max_contexts.source, memory::ContextCapSource::Env);
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_MAX_CONTEXTS", "1000"),
        ])
        .expect("config");
        assert_eq!(
            c.max_contexts,
            ContextCap {
                value: 1000,
                source: memory::ContextCapSource::Env
            }
        );
        for bad in ["", "0", "-4", "1.5", "1e2", " 8", "eight"] {
            let err = cfg(&[
                ("SINGLEPAGE_APP_TOKEN", "t"),
                ("SINGLEPAGE_MAX_CONTEXTS", bad),
            ])
            .expect_err(bad);
            assert_eq!(
                err.to_string(),
                format!("SINGLEPAGE_MAX_CONTEXTS={bad:?} is invalid: expected a positive integer")
            );
        }
    }

    #[test]
    fn origin() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        let mut h = HeaderMap::new();
        assert_eq!(
            c.request_origin(&h),
            ("http".into(), "localhost:3000".into())
        );
        h.insert("host", "a.example:8080".parse().expect("hv"));
        h.insert("x-forwarded-proto", " https , http".parse().expect("hv"));
        assert_eq!(
            c.request_origin(&h),
            ("https".into(), "a.example:8080".into())
        );
        h.insert("x-forwarded-proto", ",https".parse().expect("hv"));
        assert_eq!(c.request_origin(&h).0, "http");
    }
}
