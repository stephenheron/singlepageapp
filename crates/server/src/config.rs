//! Server configuration from the environment, read once at startup.
//!
//! Every value is parsed into its Rust type up front; a malformed value stops
//! the server with a message naming the variable, so a typo never silently
//! disables a limit.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sha2::{Digest, Sha256};

use axum::http::HeaderMap;

use crate::events::EventLimits;
use crate::memory::{self, ContextCap};
use crate::proxy::{DEFAULT_TRUSTED_PROXIES, TrustedProxies};

/// Default global request-body cap: 25 MiB (`MAX_REQUEST_BODY_BYTES`).
pub const DEFAULT_MAX_BODY_BYTES: u64 = 25 * 1024 * 1024;
/// Fixed per-value cap for browser-writable KV (`MAX_KV_VALUE_BYTES`); not env-tunable.
pub const MAX_KV_VALUE_BYTES: u64 = 256 * 1024;

/// Per-site KV storage quota. Sizes are UTF-8 bytes of keys plus values.
///
/// A site's own keys and its visitors' keys (`user:*`) are separate pools,
/// so visitors' saved data can't crowd out the site's shared data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvQuota {
    /// Bytes of the site's own keys (everything outside `user:*`).
    pub bytes: u64,
    /// Number of the site's own keys.
    pub rows: u64,
    /// Bytes of all visitors' keys (`user:*`) together.
    pub user_pool_bytes: u64,
    /// Number of all visitors' keys together.
    pub user_pool_rows: u64,
    /// Keys per anonymous user (`user:<id>:*`).
    pub user_keys: u64,
    /// Bytes per anonymous user.
    pub user_bytes: u64,
}

impl KvQuota {
    /// No effective limit (for tests).
    pub const UNLIMITED: KvQuota = KvQuota {
        bytes: u64::MAX,
        rows: u64::MAX,
        user_pool_bytes: u64::MAX,
        user_pool_rows: u64::MAX,
        user_keys: u64::MAX,
        user_bytes: u64::MAX,
    };
}

/// Per-slot file storage caps (`ctx.files`, `docs/file-storage.md`) and the
/// disk floor below which no file is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileLimits {
    /// `SINGLEPAGE_MAX_SITE_FILES_BYTES`: object bytes per slot.
    pub bytes: u64,
    /// `SINGLEPAGE_MAX_SITE_FILES_OBJECTS`: objects per slot.
    pub objects: u64,
    /// `SINGLEPAGE_MAX_FILE_OBJECT_BYTES`: one object.
    pub object_bytes: u64,
    /// `SINGLEPAGE_MIN_FREE_DISK_BYTES`: writes are refused when they would
    /// leave the sites volume with less free space than this.
    pub min_free_disk: u64,
}

impl FileLimits {
    /// The defaults: 1 GiB and 100 000 objects per slot, 256 MiB per object,
    /// 2 GiB kept free.
    pub const DEFAULT: FileLimits = FileLimits {
        bytes: 1024 * 1024 * 1024,
        objects: 100_000,
        object_bytes: 256 * 1024 * 1024,
        min_free_disk: 2 * 1024 * 1024 * 1024,
    };

    /// No effective limit (for tests).
    pub const UNLIMITED: FileLimits = FileLimits {
        bytes: u64::MAX,
        objects: u64::MAX,
        object_bytes: u64::MAX,
        min_free_disk: 0,
    };
}

/// A token bucket's refill rate (tokens per second) and size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    pub rps: f64,
    pub burst: u32,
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
    /// `SINGLEPAGE_MAX_SITE_SQL_BYTES` (default 100 MiB): the most a site's
    /// `ctx.sql` database (`data/app.sqlite`) may hold.
    pub sql_bytes: u64,
    /// `SINGLEPAGE_RELEASE_STORAGE_BYTES` (default 200 MiB): the most a site's
    /// release archive (`.releases/objects/`) may hold.
    pub release_storage_bytes: u64,
    /// Stored files: per-slot caps and the disk floor.
    pub files: FileLimits,
    pub rate_limits: RateLimits,
    /// HMAC key for the `sp_uid` identity cookie (`authSecret()`):
    /// `SINGLEPAGE_AUTH_SECRET` when set and non-empty, otherwise the hex
    /// SHA-256 of `sp-identity:<admin token>`.
    pub auth_secret: String,
    /// `SINGLEPAGE_PUBLIC_IPS`: this server's addresses for custom-domain DNS
    /// checks (comma-separated; empty entries dropped). Empty means "whatever
    /// `BASE_DOMAIN` resolves to".
    pub public_ips: Vec<IpAddr>,
    /// `SINGLEPAGE_EVENTS_MAX_PER_SITE` / `SINGLEPAGE_EVENTS_MAX_PER_IP`:
    /// `/__events` socket caps.
    pub event_limits: EventLimits,
    /// `SINGLEPAGE_TRUSTED_PROXIES`: peers whose `X-Forwarded-*` headers are
    /// believed (see [`crate::proxy`]).
    pub trusted_proxies: TrustedProxies,
    /// TEST SUPPORT, never set in production: `SINGLEPAGE_UNSAFE_TEST_DNS`,
    /// `host=ip,ip;host=ip`. Hosts listed here resolve to exactly these
    /// addresses (`host=` to none) without touching real DNS.
    pub unsafe_test_dns: HashMap<String, Vec<IpAddr>>,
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

/// Default pending-domain sweep interval.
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
pub fn parse_test_dns(raw: &str) -> Result<HashMap<String, Vec<IpAddr>>, String> {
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
            list.push(parsed);
        }
        map.insert(host, list);
    }
    Ok(map)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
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
        let env = Env(&lookup);

        let port = env.parse("PORT", 3000u16, "an integer port in 0..=65535", |_| true)?;
        let base_domain = env
            .get("BASE_DOMAIN")?
            .unwrap_or_else(|| "localhost".to_owned());

        let app_token = env.get("SINGLEPAGE_APP_TOKEN")?.unwrap_or_default();
        if app_token.is_empty() {
            return Err(ConfigError::MissingAppToken);
        }

        // Relative to the working directory (`/app/sites` in the image); an
        // empty value counts as unset.
        let sites_dir = match lookup("SINGLEPAGE_SITES_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => cwd.join(dir),
            None => cwd.join("sites"),
        };

        let max_body_bytes = env.parse(
            "SINGLEPAGE_MAX_BODY_BYTES",
            DEFAULT_MAX_BODY_BYTES,
            "a non-negative integer number of bytes",
            |_| true,
        )?;
        let kv_quota = KvQuota {
            bytes: env.count("SINGLEPAGE_MAX_SITE_KV_BYTES", 100 * 1024 * 1024)?,
            rows: env.count("SINGLEPAGE_MAX_SITE_KV_ROWS", 100_000)?,
            user_pool_bytes: env.count("SINGLEPAGE_MAX_USER_POOL_KV_BYTES", 100 * 1024 * 1024)?,
            user_pool_rows: env.count("SINGLEPAGE_MAX_USER_POOL_KV_ROWS", 100_000)?,
            user_keys: env.count("SINGLEPAGE_MAX_USER_KV_KEYS", 100)?,
            user_bytes: env.count("SINGLEPAGE_MAX_USER_KV_BYTES", 1024 * 1024)?,
        };
        let sql_bytes = env.count("SINGLEPAGE_MAX_SITE_SQL_BYTES", 100 * 1024 * 1024)?;
        let release_storage_bytes =
            env.count("SINGLEPAGE_RELEASE_STORAGE_BYTES", 200 * 1024 * 1024)?;
        let d = FileLimits::DEFAULT;
        let files = FileLimits {
            bytes: env.count("SINGLEPAGE_MAX_SITE_FILES_BYTES", d.bytes)?,
            objects: env.count("SINGLEPAGE_MAX_SITE_FILES_OBJECTS", d.objects)?,
            object_bytes: env.count("SINGLEPAGE_MAX_FILE_OBJECT_BYTES", d.object_bytes)?,
            min_free_disk: env.count("SINGLEPAGE_MIN_FREE_DISK_BYTES", d.min_free_disk)?,
        };
        let rate_limits = RateLimits {
            r#fn: RateLimit {
                rps: env.rate("SINGLEPAGE_RL_FN_RPS", 20.0)?,
                burst: env.burst("SINGLEPAGE_RL_FN_BURST", 100)?,
            },
            write: RateLimit {
                rps: env.rate("SINGLEPAGE_RL_WRITE_RPS", 20.0)?,
                burst: env.burst("SINGLEPAGE_RL_WRITE_BURST", 60)?,
            },
        };

        let default_events = EventLimits::default();
        let event_limits = EventLimits {
            per_site: env.parse(
                "SINGLEPAGE_EVENTS_MAX_PER_SITE",
                default_events.per_site,
                "a positive integer",
                |&n| n >= 1,
            )?,
            per_ip: env.parse(
                "SINGLEPAGE_EVENTS_MAX_PER_IP",
                default_events.per_ip,
                "a positive integer",
                |&n| n >= 1,
            )?,
        };

        let auth_secret = auth_secret(env.get("SINGLEPAGE_AUTH_SECRET")?.as_deref(), &app_token);
        let public_ips_raw = env.get("SINGLEPAGE_PUBLIC_IPS")?.unwrap_or_default();
        let public_ips = public_ips_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<IpAddr>().map(|ip| ip.to_canonical()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ConfigError::Invalid {
                var: "SINGLEPAGE_PUBLIC_IPS",
                value: public_ips_raw.clone(),
                expected: "comma-separated IP addresses",
            })?;
        let proxies_raw = env
            .get("SINGLEPAGE_TRUSTED_PROXIES")?
            .unwrap_or_else(|| DEFAULT_TRUSTED_PROXIES.to_owned());
        let trusted_proxies =
            TrustedProxies::parse(&proxies_raw).map_err(|_| ConfigError::Invalid {
                var: "SINGLEPAGE_TRUSTED_PROXIES",
                value: proxies_raw.clone(),
                expected: "comma-separated IP addresses or CIDR ranges",
            })?;
        let test_dns_raw = env.get("SINGLEPAGE_UNSAFE_TEST_DNS")?.unwrap_or_default();
        let unsafe_test_dns = parse_test_dns(&test_dns_raw).map_err(|_| ConfigError::Invalid {
            var: "SINGLEPAGE_UNSAFE_TEST_DNS",
            value: test_dns_raw.clone(),
            expected: "host=ip,ip;host=ip",
        })?;
        let domain_sweep = Duration::from_millis(env.parse(
            "SINGLEPAGE_DOMAIN_SWEEP_MS",
            DEFAULT_DOMAIN_SWEEP.as_millis() as u64,
            "a positive integer number of milliseconds",
            |&ms| ms >= 1,
        )?);

        let unsafe_test_fetch_hosts = singlepage_sandbox::SandboxConfig::parse_test_fetch_hosts(
            &env.get("SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS")?
                .unwrap_or_default(),
        );

        let max_contexts = match env.get("SINGLEPAGE_MAX_CONTEXTS")? {
            Some(raw) => {
                let n = memory::parse_max_contexts(&raw).ok_or_else(|| ConfigError::Invalid {
                    var: "SINGLEPAGE_MAX_CONTEXTS",
                    value: raw.clone(),
                    expected: "a positive integer",
                })?;
                ContextCap::resolve(Some(n), None)
            }
            None => ContextCap::resolve(None, memory::detect_memory_bytes()),
        };

        Ok(Config {
            port,
            base_domain,
            app_token,
            sites_dir,
            max_body_bytes,
            kv_quota,
            sql_bytes,
            release_storage_bytes,
            files,
            rate_limits,
            auth_secret,
            public_ips,
            event_limits,
            trusted_proxies,
            unsafe_test_dns,
            domain_sweep,
            unsafe_test_fetch_hosts,
            max_contexts,
        })
    }

    /// The scheme and authority for absolute site URLs (`<site>.<authority>`):
    /// `https` when a trusted proxy says so ([`crate::proxy::Client`]), and
    /// `BASE_DOMAIN` with the port of the `Host` the client used, if it gave
    /// one. The host name always comes from the config, since that is where
    /// sites are routed, so a client that reached the server by IP address
    /// still gets a working `http://<site>.localhost:3000/`-style URL.
    pub fn request_origin(&self, headers: &HeaderMap, https: bool) -> (String, String) {
        let scheme = if https { "https" } else { "http" }.to_owned();
        let port = headers
            .get(axum::http::header::HOST)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.parse::<axum::http::uri::Authority>().ok())
            .and_then(|a| a.port_u16());
        let authority = match port {
            Some(p) => format!("{}:{p}", self.base_domain),
            None => self.base_domain.clone(),
        };
        (scheme, authority)
    }
}

/// Typed access to the variable source.
struct Env<'a, F: Fn(&str) -> Option<OsString>>(&'a F);

impl<F: Fn(&str) -> Option<OsString>> Env<'_, F> {
    fn get(&self, var: &'static str) -> Result<Option<String>, ConfigError> {
        (self.0)(var)
            .map(|v| v.into_string().map_err(|_| ConfigError::NotUnicode(var)))
            .transpose()
    }

    /// `var` parsed with [`FromStr`] (no surrounding whitespace), `default`
    /// when unset; an unparseable value or one failing `valid` is an error.
    fn parse<T: FromStr>(
        &self,
        var: &'static str,
        default: T,
        expected: &'static str,
        valid: impl Fn(&T) -> bool,
    ) -> Result<T, ConfigError> {
        let Some(raw) = self.get(var)? else {
            return Ok(default);
        };
        match raw.parse::<T>() {
            Ok(v) if valid(&v) => Ok(v),
            _ => Err(ConfigError::Invalid {
                var,
                value: raw,
                expected,
            }),
        }
    }

    fn count(&self, var: &'static str, default: u64) -> Result<u64, ConfigError> {
        self.parse(var, default, "a non-negative integer", |_| true)
    }

    fn rate(&self, var: &'static str, default: f64) -> Result<f64, ConfigError> {
        self.parse(
            var,
            default,
            "a positive number of requests per second",
            |r: &f64| r.is_finite() && *r > 0.0,
        )
    }

    fn burst(&self, var: &'static str, default: u32) -> Result<u32, ConfigError> {
        self.parse(var, default, "a positive integer", |&b| b >= 1)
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
                bytes: 104857600,
                rows: 100000,
                user_pool_bytes: 104857600,
                user_pool_rows: 100000,
                user_keys: 100,
                user_bytes: 1048576,
            }
        );
        assert_eq!(c.sql_bytes, 104857600);
        assert_eq!(
            c.files,
            FileLimits {
                bytes: 1 << 30,
                objects: 100_000,
                object_bytes: 256 << 20,
                min_free_disk: 2 << 30,
            }
        );
        assert_eq!(
            c.rate_limits.r#fn,
            RateLimit {
                rps: 20.0,
                burst: 100
            }
        );
        assert_eq!(
            c.rate_limits.write,
            RateLimit {
                rps: 20.0,
                burst: 60
            }
        );
        assert_eq!(
            c.event_limits,
            EventLimits {
                per_site: 1000,
                per_ip: 256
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
            ("PORT", "16"),
            ("BASE_DOMAIN", "example.com"),
            ("SINGLEPAGE_SITES_DIR", "data/s"),
            ("SINGLEPAGE_MAX_BODY_BYTES", "1000"),
            ("SINGLEPAGE_MAX_SITE_KV_BYTES", "0"),
            ("SINGLEPAGE_MAX_SITE_KV_ROWS", "7"),
            ("SINGLEPAGE_MAX_USER_POOL_KV_BYTES", "11"),
            ("SINGLEPAGE_MAX_USER_POOL_KV_ROWS", "12"),
            ("SINGLEPAGE_MAX_USER_KV_KEYS", "3"),
            ("SINGLEPAGE_MAX_USER_KV_BYTES", "13"),
            ("SINGLEPAGE_MAX_SITE_SQL_BYTES", "4096"),
            ("SINGLEPAGE_RL_FN_RPS", "0.5"),
            ("SINGLEPAGE_RL_FN_BURST", "1"),
            ("SINGLEPAGE_MAX_SITE_FILES_BYTES", "100"),
            ("SINGLEPAGE_MAX_SITE_FILES_OBJECTS", "3"),
            ("SINGLEPAGE_MAX_FILE_OBJECT_BYTES", "50"),
            ("SINGLEPAGE_MIN_FREE_DISK_BYTES", "0"),
        ])
        .expect("config");
        assert_eq!(
            c.files,
            FileLimits {
                bytes: 100,
                objects: 3,
                object_bytes: 50,
                min_free_disk: 0,
            }
        );
        assert_eq!(c.port, 16);
        assert_eq!(c.base_domain, "example.com");
        assert_eq!(c.sites_dir, PathBuf::from("/work/data/s"));
        assert_eq!(c.max_body_bytes, 1000);
        assert_eq!(
            c.kv_quota,
            KvQuota {
                bytes: 0,
                rows: 7,
                user_pool_bytes: 11,
                user_pool_rows: 12,
                user_keys: 3,
                user_bytes: 13,
            }
        );
        assert_eq!(c.sql_bytes, 4096);
        assert_eq!(c.rate_limits.r#fn, RateLimit { rps: 0.5, burst: 1 });
    }

    #[test]
    fn empty_sites_dir_is_default_and_absolute_kept() {
        let c =
            cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), ("SINGLEPAGE_SITES_DIR", "")]).expect("config");
        assert_eq!(c.sites_dir, PathBuf::from("/work/sites"));
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_SITES_DIR", "/srv/x"),
        ])
        .expect("config");
        assert_eq!(c.sites_dir, PathBuf::from("/srv/x"));
    }

    #[test]
    fn invalid_values_refuse_to_start() {
        for (var, bad) in [
            ("PORT", "http"),
            ("PORT", "70000"),
            ("PORT", " 80"),
            ("PORT", "0x10"),
            ("PORT", ""),
            ("SINGLEPAGE_MAX_BODY_BYTES", "-1"),
            ("SINGLEPAGE_MAX_BODY_BYTES", "1e3"),
            ("SINGLEPAGE_MAX_BODY_BYTES", "1.5"),
            ("SINGLEPAGE_MAX_SITE_KV_BYTES", "lots"),
            ("SINGLEPAGE_MAX_SITE_KV_ROWS", "-5"),
            ("SINGLEPAGE_MAX_USER_KV_KEYS", "NaN"),
            ("SINGLEPAGE_RL_FN_RPS", "abc"),
            ("SINGLEPAGE_RL_FN_RPS", "0"),
            ("SINGLEPAGE_RL_FN_RPS", "NaN"),
            ("SINGLEPAGE_RL_FN_RPS", "inf"),
            ("SINGLEPAGE_RL_WRITE_RPS", "-1"),
            ("SINGLEPAGE_RL_FN_BURST", "0"),
            ("SINGLEPAGE_RL_WRITE_BURST", "2.5"),
            ("SINGLEPAGE_EVENTS_MAX_PER_SITE", "0"),
            ("SINGLEPAGE_EVENTS_MAX_PER_IP", "-3"),
        ] {
            let err = cfg(&[("SINGLEPAGE_APP_TOKEN", "t"), (var, bad)])
                .expect_err(&format!("{var}={bad:?}"));
            let msg = err.to_string();
            assert!(
                msg.starts_with(&format!("{var}={bad:?} is invalid: expected ")),
                "{msg}"
            );
        }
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
        let ip = |s: &str| s.parse::<IpAddr>().expect("ip");
        assert_eq!(c.public_ips, vec![ip("203.0.113.10"), ip("2001:db8::1")]);
        let mapped = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_PUBLIC_IPS", "::ffff:203.0.113.10"),
        ])
        .expect("config");
        assert_eq!(mapped.public_ips, vec![ip("203.0.113.10")]);
        assert_eq!(
            c.unsafe_test_dns.get("a.example"),
            Some(&vec![ip("203.0.113.10"), ip("2001:db8::1")])
        );
        assert_eq!(c.unsafe_test_dns.get("none.example"), Some(&vec![]));
        assert_eq!(c.domain_sweep, Duration::from_millis(250));
        for (var, bad) in [
            ("SINGLEPAGE_UNSAFE_TEST_DNS", "a.example"),
            ("SINGLEPAGE_UNSAFE_TEST_DNS", "a.example=nope"),
            ("SINGLEPAGE_PUBLIC_IPS", "203.0.113.10, example.com"),
            ("SINGLEPAGE_PUBLIC_IPS", "300.1.1.1"),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "0"),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "soon"),
            ("SINGLEPAGE_DOMAIN_SWEEP_MS", "1.5"),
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
        let origin = |host: Option<&str>, https: bool| {
            let mut h = HeaderMap::new();
            if let Some(host) = host {
                h.insert("host", host.parse().expect("hv"));
            }
            c.request_origin(&h, https)
        };
        // BASE_DOMAIN (localhost here), with the port the client used.
        assert_eq!(origin(None, false), ("http".into(), "localhost".into()));
        assert_eq!(
            origin(Some("localhost:3000"), false),
            ("http".into(), "localhost:3000".into())
        );
        assert_eq!(
            origin(Some("127.0.0.1:8080"), true),
            ("https".into(), "localhost:8080".into())
        );
        assert_eq!(
            origin(Some("[::1]:9"), false),
            ("http".into(), "localhost:9".into())
        );
        assert_eq!(
            origin(Some("other.example"), true),
            ("https".into(), "localhost".into())
        );
    }

    #[test]
    fn trusted_proxies() {
        let c = cfg(&[("SINGLEPAGE_APP_TOKEN", "t")]).expect("config");
        assert_eq!(c.trusted_proxies, TrustedProxies::default_ranges());
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_TRUSTED_PROXIES", ""),
        ])
        .expect("config");
        assert!(!c.trusted_proxies.contains("127.0.0.1".parse().expect("ip")));
        let c = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_TRUSTED_PROXIES", "203.0.113.0/24, 2001:db8::1"),
        ])
        .expect("config");
        assert!(
            c.trusted_proxies
                .contains("203.0.113.7".parse().expect("ip"))
        );
        assert!(!c.trusted_proxies.contains("10.0.0.1".parse().expect("ip")));
        let err = cfg(&[
            ("SINGLEPAGE_APP_TOKEN", "t"),
            ("SINGLEPAGE_TRUSTED_PROXIES", "10.0.0.0/40"),
        ])
        .expect_err("bad cidr");
        assert_eq!(
            err.to_string(),
            r#"SINGLEPAGE_TRUSTED_PROXIES="10.0.0.0/40" is invalid: expected comma-separated IP addresses or CIDR ranges"#
        );
    }
}
