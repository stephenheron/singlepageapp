//! `init`, `rotate-key`, `delete`, `regen-docs` and `domain`: one-shot
//! management API calls, ported line by line from src/cli.ts (same messages,
//! same exit codes, same file writes).

use std::time::Duration;

use reqwest::Method;

use crate::docs::{self, AGENTS_FILE, SKILL_DIR, SKILL_FILE, SkillVars};
use crate::dotenv::DotEnv;
use crate::http::{self, Body, Response};
use crate::js::{self, Js, Obj, encode_uri_component as enc};
use crate::project::{
    CONFIG, CREDS, Config, ENV_FILE, SCAFFOLD_DIRS, admin_token, ensure_gitignored, load_config,
    load_creds, read_json, read_text, save_creds, write_file,
};
use crate::ui::{die, prompt};

const UNAUTHORIZED: &str =
    "Unauthorized — the admin token (SINGLEPAGE_APP_TOKEN) doesn't match the server.";

/// Template-literal interpolation of a possibly-undefined value.
fn s(v: Option<&Js>) -> String {
    v.map_or_else(|| "undefined".into(), Js::to_js_string)
}

async fn call(endpoint: &str, method: Method, url: &str, token: &Js, body: Body) -> Response {
    match http::send(method, url, &token.to_js_string(), body).await {
        Ok(r) => r,
        Err(e) => die(&format!("Could not reach {endpoint}: {e}")),
    }
}

/// The 401 / non-2xx handling shared by init, rotate-key and delete.
fn check(res: &Response) {
    if res.status == 401 {
        die(UNAUTHORIZED);
    }
    if !res.ok() {
        die(&format!("Server error {}: {}", res.status, res.text()));
    }
}

fn json_or_die(res: &Response) -> Js {
    res.json().unwrap_or_else(|| {
        die(&format!(
            "Server returned invalid JSON (status {})",
            res.status
        ))
    })
}

/// Write the Claude skill and upsert the AGENTS.md block for a site.
fn write_agent_docs(vars: &SkillVars) {
    if let Err(e) = std::fs::create_dir_all(SKILL_DIR) {
        die(&format!("Cannot create {SKILL_DIR}: {e}"));
    }
    write_file(SKILL_FILE, &docs::build_skill_md(vars));
    let existing = read_text(AGENTS_FILE).unwrap_or_default();
    write_file(
        AGENTS_FILE,
        &docs::upsert_agents_block(&existing, &docs::render_skill(docs::SKILL_TEMPLATE, vars)),
    );
}

// --- init ---------------------------------------------------------------------

pub async fn init(env: &DotEnv) {
    let creds = load_creds();
    let Some(admin) = admin_token(&creds, env) else {
        die(
            "An admin token is required to create a site. Set SINGLEPAGE_APP_TOKEN (e.g. in a .env file) and retry.",
        );
    };

    // Reuse a previously saved endpoint as the default, if present.
    let default_endpoint = match read_json(CONFIG).as_ref().and_then(|p| p.get("endpoint")) {
        None | Some(Js::Null) => "http://localhost".to_string(),
        Some(v) => v.to_js_string(),
    };
    let answer = prompt(&format!("Single Page API endpoint [{default_endpoint}]:"))
        .map(|a| js::trim(&a).to_string())
        .filter(|a| !a.is_empty());
    let endpoint = answer
        .unwrap_or(default_endpoint)
        .trim_end_matches('/')
        .to_string();
    if endpoint.is_empty() {
        die("No endpoint provided. Aborting.");
    }

    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let mut body = Obj::default();
    body.set("name", Js::Str(dir_name));
    let res = call(
        &endpoint,
        Method::POST,
        &format!("{endpoint}/api/sites"),
        &admin,
        Body::Json(Js::Obj(body).compact()),
    )
    .await;
    check(&res);
    let site = json_or_die(&res);
    let (name, url) = (site.get("name").cloned(), site.get("url").cloned());

    // Persist `url` too: regen-docs renders the guide's header from it.
    let mut config = Obj::default();
    config.set("endpoint", Js::str(&endpoint));
    config.set_opt("site", name.clone());
    config.set_opt("url", url.clone());
    config.set("cron", Js::Obj(Obj::default()));
    write_file(CONFIG, &(Js::Obj(config).pretty() + "\n"));
    let mut new_creds = Obj::default();
    new_creds.set("adminToken", admin);
    new_creds.set_opt("deployKey", site.get("deployKey").cloned());
    save_creds(&new_creds);

    for dir in SCAFFOLD_DIRS {
        if let Err(e) = std::fs::create_dir_all(dir) {
            die(&format!("Cannot create {dir}/: {e}"));
        }
    }

    // Seed a gitignored `.env` for site secrets. Never clobber an existing one.
    ensure_gitignored(ENV_FILE);
    if !std::path::Path::new(ENV_FILE).exists() {
        write_file(
            ENV_FILE,
            "# Site secrets for server/ and cron/ code, read as ctx.env.NAME\n\
             # Synced to the server (never served to the browser). Keep only\n\
             # site secrets here — NOT SINGLEPAGE_* operator tokens.\n\
             # EXAMPLE_API_KEY=your-key-here\n",
        );
    }

    let (name, url) = (s(name.as_ref()), s(url.as_ref()));
    write_agent_docs(&SkillVars {
        site: &name,
        url: &url,
        endpoint: &endpoint,
    });

    println!("\n✓ Created site \"{name}\"");
    println!("  URL:         {url}");
    println!("  Config:      ./{CONFIG}");
    println!("  Credentials: ./{CREDS} (gitignored — keep it secret)");
    println!("  Secrets:     ./{ENV_FILE} (gitignored — site secrets, read as ctx.env)");
    println!(
        "  Dirs:        {}",
        SCAFFOLD_DIRS.map(|d| format!("{d}/")).join("  ")
    );
    println!("  Agent guide: ./{SKILL_FILE}  +  ./{AGENTS_FILE}");
}

// --- rotate-key -------------------------------------------------------------------

pub async fn rotate_key(env: &DotEnv) {
    let cfg = load_config();
    let mut creds = load_creds();
    let Some(admin) = admin_token(&creds, env) else {
        die(
            "An admin token is required to rotate a deploy key. Set SINGLEPAGE_APP_TOKEN and retry.",
        );
    };
    let url = format!("{}/api/sites/{}/deploy-key", cfg.endpoint, enc(&cfg.site));
    let res = call(&cfg.endpoint, Method::POST, &url, &admin, Body::None).await;
    check(&res);
    let data = json_or_die(&res);
    creds.set("adminToken", admin);
    creds.set_opt("deployKey", data.get("deployKey").cloned());
    save_creds(&creds);
    println!("\n✓ Rotated deploy key for \"{}\".", cfg.site);
    println!("  Saved to ./{CREDS}. The previous key no longer works.");
}

// --- delete -------------------------------------------------------------------------

pub async fn delete(env: &DotEnv) {
    let cfg = load_config();
    let mut creds = load_creds();
    let Some(admin) = admin_token(&creds, env) else {
        die("An admin token is required to delete a site. Set SINGLEPAGE_APP_TOKEN and retry.");
    };
    println!(
        "This permanently deletes \"{}\" on {} — deployed files, KV data, logs, and cron schedules. Local files are untouched.",
        cfg.site, cfg.endpoint
    );
    let answer = prompt("Type the site name to confirm:");
    if answer.as_deref().map(js::trim) != Some(cfg.site.as_str()) {
        die("Confirmation didn't match. Aborting.");
    }
    let url = format!("{}/api/sites/{}", cfg.endpoint, enc(&cfg.site));
    let res = call(&cfg.endpoint, Method::DELETE, &url, &admin, Body::None).await;
    if res.status == 401 {
        die(UNAUTHORIZED);
    }
    if res.status == 404 {
        die(&format!(
            "Site \"{}\" doesn't exist on the server (already deleted?).",
            cfg.site
        ));
    }
    check(&res);
    // The site's deploy key died with it; drop it locally (keep the admin token).
    creds.remove("deployKey");
    creds.set("adminToken", admin);
    save_creds(&creds);
    println!("\n✓ Deleted site \"{}\".", cfg.site);
    println!("  Run `singlepage init` to create a fresh site from this directory.");
}

// --- regen-docs ----------------------------------------------------------------------

pub fn regen_docs() {
    let cfg = load_config();
    // Older configs have no `url`; fall back to the endpoint.
    let url = cfg.url.clone().unwrap_or_else(|| cfg.endpoint.clone());
    write_agent_docs(&SkillVars {
        site: &cfg.site,
        url: &url,
        endpoint: &cfg.endpoint,
    });
    println!("✓ Regenerated agent guide for \"{}\"", cfg.site);
    println!("  Skill:  ./{SKILL_FILE}");
    println!("  Agents: ./{AGENTS_FILE}");
}

// --- domain ------------------------------------------------------------------------------

const DOMAIN_USAGE: &str = "Usage:
  singlepage domain list
  singlepage domain add <domain> [--primary | --no-primary]
  singlepage domain verify <domain>
  singlepage domain primary <domain>     (or --none to clear)
  singlepage domain remove <domain>";

const VERIFY_POLL: Duration = Duration::from_millis(5000);
const VERIFY_POLL_TRIES: usize = 12; // ~1 minute of waiting for DNS after `add`

/// Admin-authorized JSON call against this site's domains API; exits on failure.
async fn domains_api(
    cfg: &Config,
    admin: &Js,
    method: Method,
    suffix: &str,
    body: Option<Js>,
) -> Js {
    let url = format!(
        "{}/api/sites/{}/domains{suffix}",
        cfg.endpoint,
        enc(&cfg.site)
    );
    let body = body.map_or(Body::None, |b| Body::Json(b.compact()));
    let res = call(&cfg.endpoint, method, &url, admin, body).await;
    if res.status == 401 {
        die(UNAUTHORIZED);
    }
    let data = res.json().unwrap_or(Js::Obj(Obj::default()));
    if !res.ok() {
        match data.get("error") {
            None | Some(Js::Null) => die(&format!("✗ Server error {}", res.status)),
            Some(e) => die(&format!("✗ {}", e.to_js_string())),
        }
    }
    data
}

/// The DNS record(s) to create, phrased for the user. A CNAME to the site's
/// own host survives a server IP change, but a bare domain can't hold a
/// CNAME, so offer A/AAAA too.
pub fn dns_instructions(
    domain: &str,
    site: &str,
    site_url: Option<&str>,
    server_ips: &[String],
) -> String {
    let target = match site_url {
        Some(u) => match url::Url::parse(u) {
            Ok(u) => u.host_str().unwrap_or_default().to_string(),
            Err(_) => die(&format!("Invalid site URL in {CONFIG}: {u}")),
        },
        None => format!("{site}.<BASE_DOMAIN>"),
    };
    let v4: Vec<&String> = server_ips.iter().filter(|ip| !ip.contains(':')).collect();
    let v6: Vec<&String> = server_ips.iter().filter(|ip| ip.contains(':')).collect();
    let mut lines = vec![
        format!("  Point {domain} at the server with ONE of:"),
        format!("    {domain}  CNAME  {target}     (subdomains like shop.example.com — preferred)"),
        "  or, for a bare domain (CNAME isn't allowed there):".to_string(),
    ];
    if v4.is_empty() {
        lines.push(format!("    {domain}  A     <server IP>"));
    }
    lines.extend(v4.iter().map(|ip| format!("    {domain}  A     {ip}")));
    lines.extend(v6.iter().map(|ip| format!("    {domain}  AAAA  {ip}")));
    lines.push(
        "  Behind Cloudflare? Set the record to \"DNS only\" (grey cloud), or it won't verify."
            .to_string(),
    );
    lines.join("\n")
}

fn strings(v: Option<&Js>) -> Vec<String> {
    v.and_then(Js::as_arr)
        .map(|a| {
            a.iter()
                .map(|x| match x {
                    Js::Null => String::new(),
                    x => x.to_js_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn describe_check(check: &Js) -> String {
    if check.get("ok").is_some_and(Js::truthy) {
        return format!("resolves to {} ✓", strings(check.get("ips")).join(", "));
    }
    let expected = strings(check.get("expected"));
    let expected = if expected.is_empty() {
        String::new()
    } else {
        format!(" (expected {})", expected.join(", "))
    };
    format!("{}{expected}", s(check.get("error")))
}

fn print_domain(r: &Js) {
    let mut flags = vec![s(r.get("status"))];
    if r.get("primary").is_some_and(Js::truthy) {
        flags.push("primary".into());
    }
    println!("  {}  [{}]", s(r.get("domain")), flags.join(", "));
    if is_status(r, "pending")
        && let Some(err) = r
            .get("lastCheck")
            .and_then(|c| c.get("error"))
            .filter(|e| e.truthy())
    {
        println!("      last check: {}", err.to_js_string());
    }
}

fn is_status(r: &Js, status: &str) -> bool {
    r.get("status").and_then(Js::as_str) == Some(status)
}

fn domain_list(data: &Js) -> &[Js] {
    data.get("domains").and_then(Js::as_arr).unwrap_or(&[])
}

pub async fn domain(args: &[String], env: &DotEnv) {
    let sub = args.first().map(String::as_str);
    let target = args.get(1).map(String::as_str);
    let flags: Vec<&str> = args
        .iter()
        .skip(2)
        .map(String::as_str)
        .filter(|a| a.starts_with("--"))
        .collect();
    let cfg = load_config();
    let Some(admin) = admin_token(&load_creds(), env) else {
        die("An admin token is required to manage domains. Set SINGLEPAGE_APP_TOKEN and retry.");
    };
    let path = |d: &str| format!("/{}", enc(d));

    if sub == Some("list") {
        let data = domains_api(&cfg, &admin, Method::GET, "", None).await;
        let domains = domain_list(&data);
        if domains.is_empty() {
            println!(
                "No custom domains for \"{}\". Add one with `singlepage domain add <domain>`.",
                cfg.site
            );
            return;
        }
        println!("Custom domains for \"{}\":", cfg.site);
        domains.iter().for_each(print_domain);
        return;
    }

    let clear_primary = sub == Some("primary") && target == Some("--none");
    let target = match target {
        Some(t) if !t.is_empty() && (!t.starts_with("--") || clear_primary) => t,
        _ => die(DOMAIN_USAGE),
    };

    match sub {
        Some("add") => {
            let has = |f: &str| flags.contains(&f);
            if has("--primary") && has("--no-primary") {
                die("Pick one of --primary / --no-primary.");
            }
            let mut body = Obj::default();
            body.set("domain", Js::str(target));
            if has("--primary") {
                body.set("primary", Js::Bool(true));
            } else if has("--no-primary") {
                body.set("primary", Js::Bool(false));
            }
            let data = domains_api(&cfg, &admin, Method::POST, "", Some(Js::Obj(body))).await;
            let mut rec = data.get("domain").cloned().unwrap_or(Js::Null);
            let mut chk = data.get("check").cloned().unwrap_or(Js::Null);
            let primary = if rec.get("primary").is_some_and(Js::truthy) {
                " (primary)"
            } else {
                ""
            };
            println!(
                "✓ Attached {} to \"{}\"{primary}.",
                s(rec.get("domain")),
                cfg.site
            );
            if !is_status(&rec, "active") {
                let dom = s(rec.get("domain"));
                println!(
                    "\n{}\n",
                    dns_instructions(
                        &dom,
                        &cfg.site,
                        cfg.url.as_deref(),
                        &strings(chk.get("expected"))
                    )
                );
                println!("Waiting for DNS ({})...", describe_check(&chk));
                let mut i = 0;
                while i < VERIFY_POLL_TRIES && !is_status(&rec, "active") {
                    tokio::time::sleep(VERIFY_POLL).await;
                    let suffix = format!("{}/verify", path(&s(rec.get("domain"))));
                    let data = domains_api(&cfg, &admin, Method::POST, &suffix, None).await;
                    rec = data.get("domain").cloned().unwrap_or(Js::Null);
                    chk = data.get("check").cloned().unwrap_or(Js::Null);
                    i += 1;
                }
            }
            let dom = s(rec.get("domain"));
            if is_status(&rec, "active") {
                println!("✓ {dom} is active — https://{dom}/");
                println!("  (The first visit takes a moment while the TLS certificate is issued.)");
            } else {
                println!("… Still pending: {}", describe_check(&chk));
                println!(
                    "  DNS changes can take a while. The server re-checks pending domains every 10 minutes,\n  or run `singlepage domain verify {dom}` to check now."
                );
            }
        }
        Some("verify") => {
            let suffix = format!("{}/verify", path(target));
            let data = domains_api(&cfg, &admin, Method::POST, &suffix, None).await;
            let rec = data.get("domain").cloned().unwrap_or(Js::Null);
            let chk = data.get("check").cloned().unwrap_or(Js::Null);
            let dom = s(rec.get("domain"));
            if is_status(&rec, "active") {
                println!("✓ {dom} is active ({})", describe_check(&chk));
            } else {
                println!("… {dom} is pending: {}", describe_check(&chk));
                println!(
                    "\n{}",
                    dns_instructions(
                        &dom,
                        &cfg.site,
                        cfg.url.as_deref(),
                        &strings(chk.get("expected"))
                    )
                );
            }
        }
        Some("primary") => {
            if clear_primary {
                let data = domains_api(&cfg, &admin, Method::GET, "", None).await;
                let Some(current) = domain_list(&data)
                    .iter()
                    .find(|d| d.get("primary").is_some_and(Js::truthy))
                else {
                    println!("\"{}\" has no primary domain.", cfg.site);
                    return;
                };
                let dom = s(current.get("domain"));
                let mut body = Obj::default();
                body.set("primary", Js::Bool(false));
                domains_api(
                    &cfg,
                    &admin,
                    Method::PATCH,
                    &path(&dom),
                    Some(Js::Obj(body)),
                )
                .await;
                println!("✓ Cleared primary domain (was {dom}). No host redirects now.");
                return;
            }
            let mut body = Obj::default();
            body.set("primary", Js::Bool(true));
            let data = domains_api(
                &cfg,
                &admin,
                Method::PATCH,
                &path(target),
                Some(Js::Obj(body)),
            )
            .await;
            let Some(rec) = domain_list(&data)
                .iter()
                .find(|d| d.get("primary").is_some_and(Js::truthy))
            else {
                die("Server response names no primary domain.");
            };
            println!(
                "✓ {} is now the primary domain for \"{}\".",
                s(rec.get("domain")),
                cfg.site
            );
            if !is_status(rec, "active") {
                println!("  It takes effect (redirects) once the domain is active.");
            }
        }
        Some("remove") => {
            domains_api(&cfg, &admin, Method::DELETE, &path(target), None).await;
            println!(
                "✓ Removed {target} from \"{}\". Remember to delete its DNS record.",
                cfg.site
            );
        }
        _ => die(DOMAIN_USAGE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_instructions_lists_cname_and_addresses() {
        let ips = ["203.0.113.7".to_string(), "2001:db8::1".to_string()];
        assert_eq!(
            dns_instructions(
                "shop.example.com",
                "s",
                Some("https://s.example.net/"),
                &ips
            ),
            "  Point shop.example.com at the server with ONE of:\n    shop.example.com  CNAME  s.example.net     (subdomains like shop.example.com — preferred)\n  or, for a bare domain (CNAME isn't allowed there):\n    shop.example.com  A     203.0.113.7\n    shop.example.com  AAAA  2001:db8::1\n  Behind Cloudflare? Set the record to \"DNS only\" (grey cloud), or it won't verify."
        );
        let none = dns_instructions("a.test", "s", None, &[]);
        assert!(none.contains("a.test  CNAME  s.<BASE_DOMAIN>  "));
        assert!(none.contains("a.test  A     <server IP>"));
    }

    #[test]
    fn describe_check_like_bun() {
        let ok = Js::parse(r#"{"ok":true,"ips":["1.2.3.4","::1"],"expected":[],"error":null}"#);
        assert_eq!(
            describe_check(&ok.expect("json")),
            "resolves to 1.2.3.4, ::1 ✓"
        );
        let bad = Js::parse(r#"{"ok":false,"ips":[],"expected":["1.2.3.4"],"error":"no records"}"#);
        assert_eq!(
            describe_check(&bad.expect("json")),
            "no records (expected 1.2.3.4)"
        );
        let null = Js::parse(r#"{"ok":false,"ips":[],"expected":[],"error":null}"#);
        assert_eq!(describe_check(&null.expect("json")), "null");
    }
}
