//! `init`, `rotate-key`, `delete` and `regen-docs`.

use anyhow::{Context as _, bail};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::docs::{self, AGENTS_FILE, SKILL_DIR, SKILL_FILE, SkillVars};
use crate::http::{Api, Body, Token};
use crate::project::{
    self, CONFIG, CREDS, Config, ENV_FILE, ExistingConfig, SCAFFOLD_DIRS, ensure_gitignored,
    load_config, load_creds, require_admin, save_creds, write_file,
};
use crate::ui::prompt;

const DEFAULT_ENDPOINT: &str = "http://localhost:3000";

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

/// Write the type declarations (always: they belong to the CLI's version)
/// and a `tsconfig.json` when the project has none. `Some` is what to tell
/// the user about a `tsconfig.json` that was left alone and doesn't map
/// `/__inject.js` to its types.
fn write_types() -> anyhow::Result<Option<String>> {
    if let Some(dir) = std::path::Path::new(docs::INJECT_TYPES_FILE).parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create {}/", dir.display()))?;
    }
    write_file(docs::INJECT_TYPES_FILE, docs::INJECT_TYPES)?;
    write_file(docs::SERVER_TYPES_FILE, docs::SERVER_TYPES)?;
    match project::read_text(docs::TSCONFIG_FILE)? {
        None => {
            write_file(docs::TSCONFIG_FILE, docs::TSCONFIG)?;
            Ok(None)
        }
        Some(text) if docs::tsconfig_maps_inject(&text) => Ok(None),
        Some(_) => Ok(Some(format!(
            "  {} is yours, so it wasn't changed. For types on `/__inject.js` imports, add to its compilerOptions:\n      \"paths\": {{ \"/__inject.js\": [\"./{}\"] }}",
            docs::TSCONFIG_FILE,
            docs::INJECT_TYPES_FILE
        ))),
    }
}

fn write_agent_docs_for(cfg: &Config) -> anyhow::Result<()> {
    write_agent_docs(&SkillVars {
        site: &cfg.site,
        url: cfg.site_url()?.as_str(),
        endpoint: &cfg.endpoint_str(),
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

pub async fn init(endpoint: Option<String>, private: bool) -> anyhow::Result<()> {
    let mut config = match project::existing_config()? {
        ExistingConfig::Project(_) if private => bail!(
            "this project already has a site: to make it private, set \"access\": \"link\" in {CONFIG} and `singlepage promote`"
        ),
        ExistingConfig::Project(cfg) => return refresh_project(&cfg, endpoint.as_deref()),
        ExistingConfig::Partial(map) => map,
        ExistingConfig::None => serde_json::Map::new(),
    };
    if private {
        config.insert("access".into(), "link".into());
    }
    // Sent with the creation, so the server makes the site private before
    // anyone can open it (a hand-written "access" counts too).
    let access = config.get("access").cloned();
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, "creating a site")?;

    let endpoint = match endpoint {
        Some(e) => e,
        None => {
            let default = match config.get("endpoint") {
                Some(serde_json::Value::String(e)) if !e.is_empty() => e.clone(),
                _ => DEFAULT_ENDPOINT.to_string(),
            };
            prompt(&format!("Single Page API endpoint [{default}]:")).unwrap_or(default)
        }
    };
    let endpoint = project::parse_endpoint(&endpoint)?;
    project::require_host_name(&endpoint)?;

    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let api = Api::new(&endpoint, Token::Admin, admin.clone());
    let mut body = serde_json::json!({ "name": dir_name });
    if let Some(a) = &access {
        body["access"] = a.clone();
    }
    let site: CreatedSite = api
        .call(Method::POST, &[], Body::Json(body))
        .await?
        .json()?;
    let private_link = if access.as_ref().and_then(serde_json::Value::as_str) == Some("link") {
        let deploy = Api::new(&endpoint, Token::Deploy, site.deploy_key.clone());
        Some(crate::access::link(&deploy, &site.name, false).await?)
    } else {
        None
    };

    project::write_config(config, &endpoint, &site.name, &site.url)?;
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
    let tsconfig_note = write_types()?;

    println!("✓ Created site \"{}\" at {}", site.name, site.url);
    if let Some(url) = &private_link {
        println!("  Private: only people with the link can open it.");
        println!("  Link: {url}");
    }
    println!();
    println!("  Config        {CONFIG}");
    println!("  Credentials   {CREDS} (gitignored; keep it secret)");
    println!("  Site secrets  {ENV_FILE} (gitignored; read by server code as ctx.env)");
    println!(
        "  Directories   {}",
        SCAFFOLD_DIRS.map(|d| format!("{d}/")).join(" ")
    );
    println!("  Agent guide   {SKILL_FILE}, {AGENTS_FILE}");
    println!(
        "  Types         {}, {}",
        docs::SERVER_TYPES_FILE,
        docs::INJECT_TYPES_FILE
    );
    if let Some(note) = tsconfig_note {
        println!("{note}");
    }
    println!();
    println!("Run `singlepage watch` to deploy.");
    Ok(())
}

/// `init` in an initialised project: no new site, no config changes; just
/// bring the agent guide up to date.
fn refresh_project(cfg: &Config, endpoint: Option<&str>) -> anyhow::Result<()> {
    if let Some(e) = endpoint
        && project::parse_endpoint(e).ok().as_ref() != Some(&cfg.endpoint)
    {
        bail!(
            "this project is already set up for site \"{}\" on {}; to move it, edit \"endpoint\" in {CONFIG}",
            cfg.site,
            cfg.endpoint_str()
        );
    }
    write_agent_docs_for(cfg)?;
    let tsconfig_note = write_types()?;
    println!(
        "✓ Already set up for site \"{}\" on {}. Refreshed the agent guide and types.",
        cfg.site,
        cfg.endpoint_str()
    );
    println!("  {SKILL_FILE}, {AGENTS_FILE}");
    println!("  {}, {}", docs::SERVER_TYPES_FILE, docs::INJECT_TYPES_FILE);
    if let Some(note) = tsconfig_note {
        println!("{note}");
    }
    if project::deploy_key(&load_creds()?).is_none() {
        println!("  No deploy key here yet: run `singlepage rotate-key` to issue one.");
    }
    Ok(())
}

// --- rotate-key ---------------------------------------------------------------

#[derive(Deserialize)]
struct RotatedKey {
    #[serde(rename = "deployKey")]
    deploy_key: String,
}

pub async fn rotate_key() -> anyhow::Result<()> {
    let cfg = load_config()?;
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, "rotating the deploy key")?;
    let api = Api::new(&cfg.endpoint, Token::Admin, admin);
    let res = api
        .call(Method::POST, &[&cfg.site, "deploy-key"], Body::None)
        .await?;
    let rotated: RotatedKey = res.json()?;
    // Only the deploy key is saved; an admin token from the environment stays there.
    creds.deploy_key = Some(rotated.deploy_key);
    save_creds(&creds)?;
    println!("✓ Rotated the deploy key for \"{}\".", cfg.site);
    println!("  Saved to {CREDS}. The previous key no longer works.");
    Ok(())
}

// --- delete -------------------------------------------------------------------

pub async fn delete() -> anyhow::Result<()> {
    let cfg = load_config()?;
    let mut creds = load_creds()?;
    let admin = require_admin(&creds, "deleting a site")?;
    println!(
        "This permanently deletes \"{}\" on {}: deployed files, KV data, logs, cron schedules and custom domains. Local files are untouched.",
        cfg.site,
        cfg.endpoint_str()
    );
    if prompt("Type the site name to confirm:").as_deref() != Some(cfg.site.as_str()) {
        bail!("confirmation didn't match; nothing was deleted");
    }
    let api = Api::new(&cfg.endpoint, Token::Admin, admin);
    let res = api.call(Method::DELETE, &[&cfg.site], Body::None).await?;
    let already_gone = res.status == StatusCode::NOT_FOUND;
    if !already_gone {
        res.check()?;
    }
    // The site and its deploy key are gone: unlink the project so `init`
    // creates a new site, keeping the rest of the config (cron, ...).
    project::forget_site()?;
    let had_key = creds.deploy_key.take().is_some();
    if had_key {
        save_creds(&creds)?;
    }
    if already_gone {
        println!(
            "Site \"{}\" doesn't exist on the server (already deleted?). Unlinked this project from it.",
            cfg.site
        );
    } else {
        println!("✓ Deleted site \"{}\".", cfg.site);
    }
    let key = if had_key {
        format!(" and the deploy key from {CREDS}")
    } else {
        String::new()
    };
    println!("  Removed \"site\" and \"url\" from {CONFIG} (the rest is kept){key}.");
    println!("  Run `singlepage init` to create a new site for this directory.");
    Ok(())
}

// --- regen-docs ---------------------------------------------------------------

pub fn regen_docs() -> anyhow::Result<()> {
    let cfg = load_config()?;
    write_agent_docs_for(&cfg)?;
    let tsconfig_note = write_types()?;
    println!(
        "✓ Regenerated the agent guide and types for \"{}\"",
        cfg.site
    );
    println!("  {SKILL_FILE}, {AGENTS_FILE}");
    println!("  {}, {}", docs::SERVER_TYPES_FILE, docs::INJECT_TYPES_FILE);
    if let Some(note) = tsconfig_note {
        println!("{note}");
    }
    Ok(())
}
