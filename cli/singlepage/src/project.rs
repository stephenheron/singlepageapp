//! Project files in the working directory: `singlepage.json`, the local
//! credentials file, `.gitignore` edits, and token resolution.

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use url::Url;

pub const CONFIG: &str = "singlepage.json";
pub const CREDS: &str = ".singlepage.credentials.json";
pub const ENV_FILE: &str = ".env";
pub const SCAFFOLD_DIRS: [&str; 3] = ["public", "server", "cron"];

/// Read a text file; `None` if it doesn't exist. A UTF-8 BOM is dropped.
pub fn read_text(path: impl AsRef<Path>) -> anyhow::Result<Option<String>> {
    let path = path.as_ref();
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(match text.strip_prefix('\u{feff}') {
            Some(t) => t.to_string(),
            None => text,
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn write_file(path: impl AsRef<Path>, text: &str) -> anyhow::Result<()> {
    write_with_mode(path.as_ref(), text, None)
}

fn write_with_mode(path: &Path, text: &str, mode: Option<u32>) -> anyhow::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))
}

fn to_pretty_json(value: &impl Serialize) -> String {
    // Serializing plain structs and maps cannot fail.
    serde_json::to_string_pretty(value).unwrap_or_default() + "\n"
}

/// The server's API endpoint: an http(s) origin. Trailing slashes are dropped.
pub fn parse_endpoint(text: &str) -> anyhow::Result<Url> {
    let url = Url::parse(text.trim()).with_context(|| format!("invalid endpoint {text:?}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("invalid endpoint {text:?}: use an http:// or https:// URL");
    }
    if url.host().is_none() {
        bail!("invalid endpoint {text:?}: no host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("invalid endpoint {text:?}: credentials don't belong in the URL");
    }
    if !url.path().trim_matches('/').is_empty() || url.query().is_some() || url.fragment().is_some()
    {
        bail!("invalid endpoint {text:?}: give just the origin, like https://example.com");
    }
    Ok(url)
}

/// Sites live on subdomains of the endpoint's host (`<site>.<host>`), so a new
/// site's endpoint must be a host name, not an IP address.
pub fn require_host_name(url: &Url) -> anyhow::Result<()> {
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => std::net::IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => std::net::IpAddr::V6(ip),
        _ => return Ok(()),
    };
    let hint = if ip.is_loopback() {
        let mut local = url.clone();
        let _ = local.set_host(Some("localhost"));
        format!(
            "; for a server on this machine use {}",
            endpoint_str(&local)
        )
    } else {
        "; use a host name that resolves to the server, with a wildcard DNS record for its sites"
            .to_string()
    };
    bail!(
        "the endpoint must be a host name, not an IP address ({ip}): sites are served on subdomains of it{hint}"
    )
}

/// The endpoint as written to files and shown to the user (no trailing `/`).
pub fn endpoint_str(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// The fields of `singlepage.json` the CLI reads. Other keys (`cron`, ...)
/// belong to the server and are left alone.
#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    endpoint: Option<String>,
    site: Option<String>,
    url: Option<String>,
}

/// An initialised project's config.
#[derive(Debug, Clone)]
pub struct Config {
    pub endpoint: Url,
    pub site: String,
    /// The site's public URL, as the server reported it at `init`.
    pub url: Option<String>,
}

impl Config {
    pub fn endpoint_str(&self) -> String {
        endpoint_str(&self.endpoint)
    }

    /// The site's public URL: the one the server reported at `init`, else
    /// `<site>.<endpoint host>`, which is how the server names sites.
    pub fn site_url(&self) -> anyhow::Result<Url> {
        if let Some(u) = &self.url {
            return Url::parse(u).with_context(|| format!("invalid site URL in {CONFIG}: {u}"));
        }
        let mut url = self.endpoint.clone();
        let host = format!("{}.{}", self.site, url.host_str().unwrap_or_default());
        url.set_host(Some(&host))
            .with_context(|| format!("cannot make a site URL from {host:?}"))?;
        Ok(url)
    }
}

/// Read `singlepage.json`; an error if it is missing or incomplete.
pub fn load_config() -> anyhow::Result<Config> {
    let Some(text) = read_text(CONFIG)? else {
        bail!("no {CONFIG} here; run `singlepage init` first");
    };
    let file: ConfigFile =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {CONFIG}"))?;
    let Some(site) = file.site.filter(|s| !s.is_empty()) else {
        bail!(
            "{CONFIG} names no site (none created yet, or it was deleted); run `singlepage init` to create one"
        );
    };
    let Some(endpoint) = file.endpoint.filter(|s| !s.is_empty()) else {
        bail!(
            "{CONFIG} has no \"endpoint\"; add it, or run `singlepage init` in a fresh directory"
        );
    };
    Ok(Config {
        endpoint: parse_endpoint(&endpoint).with_context(|| format!("in {CONFIG}"))?,
        site,
        url: file.url.filter(|s| !s.is_empty()),
    })
}

/// What `singlepage.json` says about this directory, for `init`.
pub enum ExistingConfig {
    /// No config: a new project.
    None,
    /// A config naming a site: an initialised project.
    Project(Config),
    /// A config without a site yet (written by hand, e.g. with a `cron`
    /// map): `init` creates the site and adds to it.
    Partial(serde_json::Map<String, serde_json::Value>),
}

pub fn existing_config() -> anyhow::Result<ExistingConfig> {
    let Some(text) = read_text(CONFIG)? else {
        return Ok(ExistingConfig::None);
    };
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {CONFIG}"))?;
    match map.get("site") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => {
            Ok(ExistingConfig::Project(load_config()?))
        }
        None | Some(serde_json::Value::Null | serde_json::Value::String(_)) => {
            Ok(ExistingConfig::Partial(map))
        }
        Some(other) => bail!("{CONFIG}: \"site\" must be a string, not {other}"),
    }
}

/// Write `singlepage.json` for a newly created site, keeping every other key
/// of `existing`.
pub fn write_config(
    mut existing: serde_json::Map<String, serde_json::Value>,
    endpoint: &Url,
    site: &str,
    url: &str,
) -> anyhow::Result<()> {
    existing.insert("endpoint".into(), endpoint_str(endpoint).into());
    existing.insert("site".into(), site.into());
    existing.insert("url".into(), url.into());
    existing
        .entry("cron")
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    write_file(CONFIG, &to_pretty_json(&existing))
}

/// Unlink the project from its site after the site is deleted: drop `site`
/// and `url` from `singlepage.json`, keeping `endpoint`, `cron` and every
/// other key, so `init` creates a new site for it.
pub fn forget_site() -> anyhow::Result<()> {
    let Some(text) = read_text(CONFIG)? else {
        return Ok(());
    };
    let mut map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {CONFIG}"))?;
    map.remove("site");
    map.remove("url");
    write_file(CONFIG, &to_pretty_json(&map))
}

/// `.singlepage.credentials.json`. Unknown keys are kept.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(rename = "adminToken", skip_serializing_if = "Option::is_none")]
    pub admin_token: Option<String>,
    #[serde(rename = "deployKey", skip_serializing_if = "Option::is_none")]
    pub deploy_key: Option<String>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

/// The credentials file (empty when absent).
pub fn load_creds() -> anyhow::Result<Credentials> {
    match read_text(CREDS)? {
        None => Ok(Credentials::default()),
        Some(text) => serde_json::from_str(&text).with_context(|| format!("cannot parse {CREDS}")),
    }
}

/// Write the credentials file and make sure it is gitignored. A newly
/// created file is owner-only (0600).
pub fn save_creds(creds: &Credentials) -> anyhow::Result<()> {
    write_with_mode(Path::new(CREDS), &to_pretty_json(creds), Some(0o600))?;
    ensure_gitignored(CREDS)
}

/// Append `entry` to ./.gitignore unless a line already matches it.
pub fn ensure_gitignored(entry: &str) -> anyhow::Result<()> {
    let contents = read_text(".gitignore")?.unwrap_or_default();
    if contents.lines().any(|l| l.trim() == entry) {
        return Ok(());
    }
    let sep = if contents.is_empty() || contents.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    write_file(".gitignore", &format!("{contents}{sep}{entry}\n"))
}

/// The credentials file's value, else the environment variable; empty
/// values count as unset. `.env` is never read for these: it holds the
/// site's own secrets.
fn resolve(file: Option<&String>, var: &str) -> Option<String> {
    file.cloned()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var(var).ok().filter(|v| !v.is_empty()))
}

pub const ADMIN_TOKEN_VAR: &str = "SINGLEPAGE_APP_TOKEN";
pub const DEPLOY_KEY_VAR: &str = "SINGLEPAGE_DEPLOY_KEY";

pub fn admin_token(creds: &Credentials) -> Option<String> {
    resolve(creds.admin_token.as_ref(), ADMIN_TOKEN_VAR)
}

/// The admin token for `action` (e.g. "creating a site"): from the
/// credentials file or the environment, else asked for on the terminal
/// (not echoed), else an error saying how to provide it.
pub fn require_admin(creds: &Credentials, action: &str) -> anyhow::Result<String> {
    if let Some(t) = admin_token(creds) {
        return Ok(t);
    }
    if let Some(t) = crate::ui::prompt_secret(&format!(
        "{action} needs the admin token ({ADMIN_TOKEN_VAR}):"
    )) {
        return Ok(t);
    }
    anyhow::bail!(
        "{action} needs the admin token: set {ADMIN_TOKEN_VAR} in the environment and retry"
    )
}

pub fn deploy_key(creds: &Credentials) -> Option<String> {
    resolve(creds.deploy_key.as_ref(), DEPLOY_KEY_VAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_origins() {
        let ok = |s: &str| endpoint_str(&parse_endpoint(s).expect(s));
        assert_eq!(ok("http://localhost:3000"), "http://localhost:3000");
        assert_eq!(ok(" https://Example.COM// "), "https://example.com");
        assert_eq!(ok("https://example.com:443/"), "https://example.com");
        for bad in [
            "localhost:3000",
            "ftp://example.com",
            "https://example.com/api",
            "https://example.com/?x=1",
            "https://user:pw@example.com",
            "",
        ] {
            assert!(parse_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn site_endpoints_need_a_host_name() {
        let check = |s: &str| require_host_name(&parse_endpoint(s).expect(s));
        assert!(check("http://localhost:3000").is_ok());
        assert!(check("https://example.com").is_ok());
        let e = check("http://127.0.0.1:3000").expect_err("ip").to_string();
        assert!(e.ends_with("use http://localhost:3000"), "{e}");
        assert!(check("http://[::1]:8080").is_err());
        let e = check("https://203.0.113.5").expect_err("ip").to_string();
        assert!(e.contains("not an IP address (203.0.113.5)"), "{e}");
    }

    #[test]
    fn credentials_keep_unknown_keys() {
        let mut c: Credentials =
            serde_json::from_str(r#"{"deployKey":"k","extra":{"a":1},"adminToken":null}"#)
                .expect("parse");
        assert_eq!(c.deploy_key.as_deref(), Some("k"));
        assert_eq!(c.admin_token, None);
        c.deploy_key = Some("new".into());
        assert_eq!(
            to_pretty_json(&c),
            "{\n  \"deployKey\": \"new\",\n  \"extra\": {\n    \"a\": 1\n  }\n}\n"
        );
    }
}
