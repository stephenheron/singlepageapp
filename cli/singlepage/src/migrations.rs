//! `migrations` and `migrate`: where the site's migrations stand, and run
//! the pending ones (`GET|POST /api/sites/<name>/migrations`, deploy key).
//! `watch` runs them by itself; these are for checking, and for a slot no
//! `watch` is running against.

use anyhow::bail;
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::http::{Api, Body};
use crate::project::Config;
use crate::releases::deploy_api;

#[derive(Debug, Deserialize)]
struct Status {
    name: String,
    state: String,
}

#[derive(Debug, Deserialize)]
struct Listing {
    migrations: Vec<Status>,
    #[serde(default)]
    applied: Vec<String>,
}

fn slot_name(live: bool) -> &'static str {
    if live { "live" } else { "preview" }
}

async fn call(api: &Api, cfg: &Config, method: Method, live: bool) -> anyhow::Result<Listing> {
    let mut url = api.url(&[&cfg.site, "migrations"]);
    url.query_pairs_mut().append_pair("slot", slot_name(live));
    let res = api.send(method, url, Body::None).await?;
    if res.status == StatusCode::NOT_FOUND && res.error_message() == "not found" {
        bail!("this server has no migrations yet; update it");
    }
    if !res.status.is_success() {
        bail!("{}", res.error_message());
    }
    res.json()
}

/// One line per migration: what state it is in, and what to do about it.
fn print(listing: &Listing, live: bool) {
    let slot = if live { "live site" } else { "preview" };
    if listing.migrations.is_empty() {
        println!("No migrations in the {slot} (add migrations/0001_<name>.sql).");
        return;
    }
    println!("Migrations of the {slot}:");
    for m in &listing.migrations {
        let note = match m.state.as_str() {
            "applied" => "ran",
            "pending" => "pending",
            "changed" => "ran, but the file has changed since: add a new migration instead",
            "missing" => "ran; the file has been deleted",
            other => other,
        };
        println!("  migrations/{:<40} {note}", m.name);
    }
}

pub async fn status(live: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    print(&call(&api, &cfg, Method::GET, live).await?, live);
    Ok(())
}

pub async fn migrate(live: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let out = call(&api, &cfg, Method::POST, live).await?;
    if out.applied.is_empty() {
        println!("Nothing to run.");
    }
    for name in &out.applied {
        println!("✓ Ran migrations/{name}");
    }
    print(&out, live);
    Ok(())
}
