//! `access` and `access link`: who may see the live site.
//!
//! The mode itself is `"access"` in `singlepage.json` (`"public"`, the
//! default, or `"link"`), so it ships with promote and rollback like any
//! other config; these commands only read it and hand out the link.

use anyhow::bail;
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::AccessCommand;
use crate::http::{Api, Body};
use crate::project::{CONFIG, Config, read_text};
use crate::releases::deploy_api;

/// `public` / `private (link only)`, for people.
pub fn label(mode: &str) -> String {
    match mode {
        "public" => "public".to_owned(),
        "link" => "private (link only)".to_owned(),
        other => other.to_owned(),
    }
}

/// The mode live is serving.
pub async fn live_mode(api: &Api, cfg: &Config) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Access {
        mode: String,
    }
    let res = api
        .call(Method::GET, &[&cfg.site, "access"], Body::None)
        .await?;
    if res.status == StatusCode::NOT_FOUND {
        bail!("the server doesn't support private sites yet");
    }
    Ok(res.json::<Access>()?.mode)
}

/// The private site's link (`rotate`: a new one; earlier links stop working).
pub async fn link(api: &Api, site: &str, rotate: bool) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Link {
        url: String,
    }
    let body = serde_json::json!({ "rotate": rotate });
    let res = api
        .call(Method::POST, &[site, "access", "link"], Body::Json(body))
        .await?;
    if res.status == StatusCode::CONFLICT {
        bail!(
            "the live site is public: set \"access\": \"link\" in {CONFIG}, then `singlepage promote`"
        );
    }
    Ok(res.json::<Link>()?.url)
}

/// `"access"` in the local `singlepage.json` (`public` when absent).
fn local_mode() -> anyhow::Result<String> {
    let Some(text) = read_text(CONFIG)? else {
        return Ok("public".to_owned());
    };
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    Ok(v.get("access")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("public")
        .to_owned())
}

pub async fn access(cmd: Option<AccessCommand>) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    match cmd {
        None => {
            let live = live_mode(&api, &cfg).await?;
            println!("\"{}\" is {}.", cfg.site, label(&live));
            if live == "link" {
                println!("  Link: {}", link(&api, &cfg.site, false).await?);
            }
            let local = local_mode()?;
            if local != live {
                println!(
                    "  {CONFIG} here says {}: `singlepage promote` (or `watch --live`) applies it.",
                    label(&local)
                );
            }
        }
        Some(AccessCommand::Link { rotate }) => {
            let url = link(&api, &cfg.site, rotate).await?;
            if rotate {
                eprintln!("Issued a new link; earlier links and cookies no longer work.");
            }
            println!("{url}");
        }
    }
    Ok(())
}
