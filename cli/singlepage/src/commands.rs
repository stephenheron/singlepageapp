//! `init`, `rotate-key`, `delete` and `regen-docs`.

use anyhow::{Context as _, bail};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::docs::{self, AGENTS_FILE, SKILL_DIR, SKILL_FILE, SkillVars};
use crate::dotenv::DotEnv;
use crate::http::{Api, Body, Token};
use crate::project::{
    self, ADMIN_TOKEN_VAR, CONFIG, CREDS, Config, Credentials, ENV_FILE, SCAFFOLD_DIRS,
    ensure_gitignored, load_config, load_creds, save_creds, write_file,
};
use crate::ui::prompt;

const DEFAULT_ENDPOINT: &str = "http://localhost:3000";

/// The admin token, or an error saying how to provide one.
fn require_admin(creds: &Credentials, env: &DotEnv, action: &str) -> anyhow::Result<String> {
    match project::admin_token(creds, env) {
        Some(t) => Ok(t),
        None => bail!(
            "{action} needs the admin token: set {ADMIN_TOKEN_VAR} in the environment and retry"
        ),
    }
}

/// Write the Claude skill and upsert the AGENTS.md block for a site.
fn write_agent_docs(vars: &SkillVars) -> anyhow::Result<()> {
    std::fs::create_dir_all(SKILL_DIR).with_context(|| format!("cannot create {SKILL_DIR}"))?;
    write_file(SKILL_FILE, &docs::build_skill_md(vars))?;
    let existing = project::read_text(AGENTS_FILE)?.unwrap_or_default();
    write_file(
        AGENTS_FILE,
        &docs::upsert_agents_block(&existing, &docs::render_skill(docs::SKILL_TEMPLATE, vars)),
    )
}

fn write_agent_docs_for(cfg: &Config) -> anyhow::Result<()> {
    // Configs written before `url` was saved fall back to the endpoint.
    let endpoint = cfg.endpoint_str();
    write_agent_docs(&SkillVars {
        site: &cfg.site,
        url: cfg.url.as_deref().unwrap_or(&endpoint),
        endpoint: &endpoint,
    })
}

// --- init ---------------------------------------------------------------------

#[derive(Deserialize)]
struct CreatedSite {
    name: String,
    url: String,
    #[serde(rename = "deployKey")]
    deploy_key: String,
}

const ENV_TEMPLATE: &str = "\
# Site secrets for server/ and cron/ code, read as ctx.env.NAME
# Synced to the server (never served to the browser). Keep only
# site secrets here, not SINGLEPAGE_* operator tokens.
# EXAMPLE_API_KEY=your-key-here
";

pub async fn init(endpoint: Option<String>, env: &DotEnv) -> anyhow::Result<()> {
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, env, "creating a site")?;

    let endpoint = match endpoint {
        Some(e) => e,
        None => prompt(&format!("Single Page API endpoint [{DEFAULT_ENDPOINT}]:"))
            .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string()),
    };
    let endpoint = project::parse_endpoint(&endpoint)?;

    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let api = Api::new(&endpoint, Token::Admin, admin.clone());
    let site: CreatedSite = api
        .call(
            Method::POST,
            &[],
            Body::Json(serde_json::json!({ "name": dir_name })),
        )
        .await?
        .json()?;

    project::write_config(&endpoint, &site.name, &site.url)?;
    creds.admin_token = Some(admin);
    creds.deploy_key = Some(site.deploy_key);
    save_creds(&creds)?;

    for dir in SCAFFOLD_DIRS {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {dir}/"))?;
    }
    // A gitignored `.env` for site secrets; an existing one is kept.
    ensure_gitignored(ENV_FILE)?;
    if project::read_text(ENV_FILE)?.is_none() {
        write_file(ENV_FILE, ENV_TEMPLATE)?;
    }
    let endpoint = project::endpoint_str(&endpoint);
    write_agent_docs(&SkillVars {
        site: &site.name,
        url: &site.url,
        endpoint: &endpoint,
    })?;

    println!("✓ Created site \"{}\" at {}", site.name, site.url);
    println!();
    println!("  Config        {CONFIG}");
    println!("  Credentials   {CREDS} (gitignored; keep it secret)");
    println!("  Site secrets  {ENV_FILE} (gitignored; read by server code as ctx.env)");
    println!(
        "  Directories   {}",
        SCAFFOLD_DIRS.map(|d| format!("{d}/")).join(" ")
    );
    println!("  Agent guide   {SKILL_FILE}, {AGENTS_FILE}");
    println!();
    println!("Run `singlepage watch` to deploy.");
    Ok(())
}

// --- rotate-key ---------------------------------------------------------------

#[derive(Deserialize)]
struct RotatedKey {
    #[serde(rename = "deployKey")]
    deploy_key: String,
}

pub async fn rotate_key(env: &DotEnv) -> anyhow::Result<()> {
    let cfg = load_config()?;
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, env, "rotating the deploy key")?;
    let api = Api::new(&cfg.endpoint, Token::Admin, admin.clone());
    let res = api
        .call(Method::POST, &[&cfg.site, "deploy-key"], Body::None)
        .await?;
    let rotated: RotatedKey = res.json()?;
    creds.admin_token = Some(admin);
    creds.deploy_key = Some(rotated.deploy_key);
    save_creds(&creds)?;
    println!("✓ Rotated the deploy key for \"{}\".", cfg.site);
    println!("  Saved to {CREDS}. The previous key no longer works.");
    Ok(())
}

// --- delete -------------------------------------------------------------------

pub async fn delete(env: &DotEnv) -> anyhow::Result<()> {
    let cfg = load_config()?;
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, env, "deleting a site")?;
    println!(
        "This permanently deletes \"{}\" on {}: deployed files, KV data, logs, cron schedules and custom domains. Local files are untouched.",
        cfg.site,
        cfg.endpoint_str()
    );
    if prompt("Type the site name to confirm:").as_deref() != Some(cfg.site.as_str()) {
        bail!("confirmation didn't match; nothing was deleted");
    }
    let api = Api::new(&cfg.endpoint, Token::Admin, admin.clone());
    let res = api.call(Method::DELETE, &[&cfg.site], Body::None).await?;
    if res.status == StatusCode::NOT_FOUND {
        bail!(
            "site \"{}\" doesn't exist on the server (already deleted?)",
            cfg.site
        );
    }
    res.check()?;
    // The site's deploy key died with it.
    creds.deploy_key = None;
    creds.admin_token = Some(admin);
    save_creds(&creds)?;
    println!("✓ Deleted site \"{}\".", cfg.site);
    println!("  Run `singlepage init` to create a fresh site from this directory.");
    Ok(())
}

// --- regen-docs ---------------------------------------------------------------

pub fn regen_docs() -> anyhow::Result<()> {
    let cfg = load_config()?;
    write_agent_docs_for(&cfg)?;
    println!("✓ Regenerated the agent guide for \"{}\"", cfg.site);
    println!("  {SKILL_FILE}, {AGENTS_FILE}");
    Ok(())
}
