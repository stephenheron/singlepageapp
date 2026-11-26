//! `singlepage domain ...`: attach, verify, list and detach custom domains.

use std::fmt;
use std::time::Duration;

use anyhow::Context as _;
use reqwest::Method;
use serde::Deserialize;

use crate::DomainCommand;
use crate::dotenv::DotEnv;
use crate::http::{Api, Body, Token};
use crate::project::{ADMIN_TOKEN_VAR, CONFIG, Config, admin_token, load_config, load_creds};

const VERIFY_POLL: Duration = Duration::from_secs(5);
/// About a minute of waiting for DNS after `add`.
const VERIFY_POLL_TRIES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    Active,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Pending => "pending",
            Status::Active => "active",
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LastCheck {
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Domain {
    pub domain: String,
    pub status: Status,
    #[serde(default)]
    pub primary: bool,
    #[serde(rename = "lastCheck")]
    pub last_check: Option<LastCheck>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Check {
    pub ok: bool,
    #[serde(default)]
    pub ips: Vec<String>,
    #[serde(default)]
    pub expected: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Checked {
    domain: Domain,
    check: Check,
}

#[derive(Debug, Deserialize)]
struct DomainList {
    domains: Vec<Domain>,
}

/// The admin-authorized domains API of one site.
struct Domains {
    api: Api,
    cfg: Config,
}

impl Domains {
    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        domain: Option<&str>,
        suffix: Option<&str>,
        body: Body,
    ) -> anyhow::Result<T> {
        let mut segments = vec![self.cfg.site.as_str(), "domains"];
        segments.extend(domain);
        segments.extend(suffix);
        self.api.call(method, &segments, body).await?.json()
    }

    async fn list(&self) -> anyhow::Result<Vec<Domain>> {
        let list: DomainList = self.call(Method::GET, None, None, Body::None).await?;
        Ok(list.domains)
    }

    async fn verify(&self, domain: &str) -> anyhow::Result<Checked> {
        self.call(Method::POST, Some(domain), Some("verify"), Body::None)
            .await
    }

    async fn set_primary(&self, domain: &str, primary: bool) -> anyhow::Result<Vec<Domain>> {
        let body = Body::Json(serde_json::json!({ "primary": primary }));
        let list: DomainList = self.call(Method::PATCH, Some(domain), None, body).await?;
        Ok(list.domains)
    }
}

/// The DNS records to create, phrased for the user. A CNAME to the site's
/// own host survives a server IP change, but a bare domain can't hold a
/// CNAME, so offer A/AAAA too.
pub fn dns_instructions(domain: &str, target: &str, server_ips: &[String]) -> String {
    let (v6, v4): (Vec<&String>, Vec<&String>) = server_ips.iter().partition(|ip| ip.contains(':'));
    let mut lines = vec![
        format!("  Point {domain} at the server with one of:"),
        format!(
            "    {domain}  CNAME  {target}     (for subdomains like shop.example.com; preferred)"
        ),
        "  or, for a bare domain (which can't have a CNAME):".to_string(),
    ];
    if v4.is_empty() {
        lines.push(format!("    {domain}  A      <server IP>"));
    }
    lines.extend(v4.iter().map(|ip| format!("    {domain}  A      {ip}")));
    lines.extend(v6.iter().map(|ip| format!("    {domain}  AAAA   {ip}")));
    lines.push(
        "  Behind Cloudflare? Set the record to \"DNS only\" (grey cloud), or it won't verify."
            .to_string(),
    );
    lines.join("\n")
}

/// The site's own host name: the CNAME target for custom domains.
fn site_host(cfg: &Config) -> anyhow::Result<String> {
    match &cfg.url {
        Some(u) => url::Url::parse(u)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .with_context(|| format!("invalid site URL in {CONFIG}: {u}")),
        None => Ok(format!(
            "{}.{}",
            cfg.site,
            cfg.endpoint.host_str().unwrap_or("<BASE_DOMAIN>")
        )),
    }
}

pub fn describe_check(check: &Check) -> String {
    if check.ok {
        return format!("resolves to {} ✓", check.ips.join(", "));
    }
    let reason = check
        .error
        .clone()
        .unwrap_or_else(|| format!("resolves to {}", check.ips.join(", ")));
    if check.expected.is_empty() {
        reason
    } else {
        format!("{reason} (expected {})", check.expected.join(", "))
    }
}

fn print_domain(d: &Domain) {
    let flags = if d.primary {
        format!("{}, primary", d.status)
    } else {
        d.status.to_string()
    };
    println!("  {}  [{flags}]", d.domain);
    if d.status == Status::Pending
        && let Some(err) = d.last_check.as_ref().and_then(|c| c.error.as_deref())
    {
        println!("      last check: {err}");
    }
}

pub async fn run(cmd: DomainCommand, env: &DotEnv) -> anyhow::Result<()> {
    let cfg = load_config()?;
    let Some(admin) = admin_token(&load_creds()?, env) else {
        anyhow::bail!(
            "managing domains needs the admin token: set {ADMIN_TOKEN_VAR} in the environment and retry"
        );
    };
    let api = Api::new(&cfg.endpoint, Token::Admin, admin);
    let d = Domains { api, cfg };
    let site = &d.cfg.site;

    match cmd {
        DomainCommand::List => {
            let domains = d.list().await?;
            if domains.is_empty() {
                println!(
                    "No custom domains for \"{site}\". Add one with `singlepage domain add <domain>`."
                );
            } else {
                println!("Custom domains for \"{site}\":");
                domains.iter().for_each(print_domain);
            }
        }
        DomainCommand::Add {
            domain,
            primary,
            no_primary,
        } => {
            let mut body = serde_json::json!({ "domain": domain });
            if primary || no_primary {
                body["primary"] = primary.into();
            }
            let Checked {
                domain: mut rec,
                check: mut chk,
            } = d.call(Method::POST, None, None, Body::Json(body)).await?;
            let primary = if rec.primary { " (primary)" } else { "" };
            println!("✓ Attached {} to \"{site}\"{primary}.", rec.domain);
            if rec.status != Status::Active {
                let target = site_host(&d.cfg)?;
                println!(
                    "\n{}\n",
                    dns_instructions(&rec.domain, &target, &chk.expected)
                );
                println!("Waiting for DNS: {}", describe_check(&chk));
                for _ in 0..VERIFY_POLL_TRIES {
                    tokio::time::sleep(VERIFY_POLL).await;
                    Checked {
                        domain: rec,
                        check: chk,
                    } = d.verify(&rec.domain).await?;
                    if rec.status == Status::Active {
                        break;
                    }
                }
            }
            let dom = &rec.domain;
            if rec.status == Status::Active {
                println!("✓ {dom} is active: https://{dom}/");
                println!("  (The first visit takes a moment while the TLS certificate is issued.)");
            } else {
                println!("… Still pending: {}", describe_check(&chk));
                println!(
                    "  DNS changes can take a while. The server re-checks pending domains every 10 minutes,\n  or run `singlepage domain verify {dom}` to check now."
                );
            }
        }
        DomainCommand::Verify { domain } => {
            let Checked {
                domain: rec,
                check: chk,
            } = d.verify(&domain).await?;
            let dom = &rec.domain;
            if rec.status == Status::Active {
                println!("✓ {dom} is active ({})", describe_check(&chk));
            } else {
                println!("… {dom} is pending: {}", describe_check(&chk));
                let target = site_host(&d.cfg)?;
                println!("\n{}", dns_instructions(dom, &target, &chk.expected));
            }
        }
        DomainCommand::Primary { domain: None, .. } => {
            let Some(current) = d.list().await?.into_iter().find(|x| x.primary) else {
                println!("\"{site}\" has no primary domain.");
                return Ok(());
            };
            d.set_primary(&current.domain, false).await?;
            println!(
                "✓ Cleared the primary domain (was {}). No host redirects now.",
                current.domain
            );
        }
        DomainCommand::Primary {
            domain: Some(domain),
            ..
        } => {
            let list = d.set_primary(&domain, true).await?;
            let rec = list
                .into_iter()
                .find(|x| x.primary)
                .context("the server's response names no primary domain")?;
            println!("✓ {} is now the primary domain for \"{site}\".", rec.domain);
            if rec.status != Status::Active {
                println!("  It takes effect (redirects) once the domain is active.");
            }
        }
        DomainCommand::Remove { domain } => {
            let _: serde_json::Value = d
                .call(Method::DELETE, Some(&domain), None, Body::None)
                .await?;
            println!("✓ Removed {domain} from \"{site}\". Remember to delete its DNS record.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_instructions_list_cname_and_addresses() {
        let ips = ["203.0.113.7".to_string(), "2001:db8::1".to_string()];
        assert_eq!(
            dns_instructions("shop.example.com", "s.example.net", &ips),
            "  Point shop.example.com at the server with one of:
    shop.example.com  CNAME  s.example.net     (for subdomains like shop.example.com; preferred)
  or, for a bare domain (which can't have a CNAME):
    shop.example.com  A      203.0.113.7
    shop.example.com  AAAA   2001:db8::1
  Behind Cloudflare? Set the record to \"DNS only\" (grey cloud), or it won't verify."
        );
        let none = dns_instructions("a.test", "s.example.net", &[]);
        assert!(none.contains("a.test  A      <server IP>"));
    }

    #[test]
    fn check_descriptions() {
        let check = |ok, ips: &[&str], expected: &[&str], error: Option<&str>| Check {
            ok,
            ips: ips.iter().map(|s| s.to_string()).collect(),
            expected: expected.iter().map(|s| s.to_string()).collect(),
            error: error.map(str::to_string),
        };
        assert_eq!(
            describe_check(&check(true, &["1.2.3.4", "::1"], &[], None)),
            "resolves to 1.2.3.4, ::1 ✓"
        );
        assert_eq!(
            describe_check(&check(false, &[], &["1.2.3.4"], Some("no records"))),
            "no records (expected 1.2.3.4)"
        );
        assert_eq!(
            describe_check(&check(false, &["5.6.7.8"], &["1.2.3.4"], None)),
            "resolves to 5.6.7.8 (expected 1.2.3.4)"
        );
    }
}
