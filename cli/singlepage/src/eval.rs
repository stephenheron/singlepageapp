//! `eval`: run a snippet of JavaScript with the site's `ctx` on the server
//! (`POST /api/sites/<name>/eval`, deploy key) and print what it returns.
//! The snippet is the body of an async function: `return` sends a value back.

use std::io::{IsTerminal as _, Read as _};

use anyhow::{Context as _, bail};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::http::Body;
use crate::releases::deploy_api;

/// The longest run the server allows, in seconds.
pub const MAX_TIMEOUT_SECS: u32 = 60;

#[derive(Debug, Deserialize)]
struct Line {
    level: String,
    message: String,
}

#[derive(Debug, Deserialize)]
struct Out {
    #[serde(default)]
    result: serde_json::Value,
    error: Option<String>,
    #[serde(default)]
    timeout: bool,
    #[serde(default)]
    logs: Vec<Line>,
}

/// The snippet: the argument, the file, or stdin.
fn read_code(code: Option<String>, file: Option<String>) -> anyhow::Result<String> {
    if let Some(c) = code
        && c != "-"
    {
        return Ok(c);
    }
    if let Some(path) = file {
        return std::fs::read_to_string(&path).with_context(|| format!("cannot read {path}"));
    }
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        bail!("give the code as an argument, with --file, or on stdin");
    }
    let mut code = String::new();
    stdin
        .lock()
        .read_to_string(&mut code)
        .context("cannot read stdin")?;
    Ok(code)
}

pub async fn eval(
    code: Option<String>,
    file: Option<String>,
    live: bool,
    timeout: Option<u32>,
    json: bool,
) -> anyhow::Result<()> {
    let code = read_code(code, file)?;
    if code.trim().is_empty() {
        bail!("the code is empty");
    }
    let (cfg, api) = deploy_api()?;
    let mut url = api.url(&[&cfg.site, "eval"]);
    url.query_pairs_mut()
        .append_pair("slot", if live { "live" } else { "preview" });
    let mut body = serde_json::json!({ "code": code });
    if let Some(t) = timeout {
        body["timeoutMs"] = (u64::from(t) * 1000).into();
    }
    let res = api.send(Method::POST, url, Body::Json(body)).await?;
    if res.status == StatusCode::NOT_FOUND && res.error_message() == "not found" {
        bail!(
            "{} can't run code yet (its server predates eval); update it",
            cfg.endpoint_str()
        );
    }
    if !res.status.is_success() {
        bail!("{}", res.error_message());
    }
    if json {
        let text = String::from_utf8_lossy(&res.body).trim_end().to_owned();
        let out: Out = res.json()?;
        println!("{text}");
        if out.error.is_some() {
            std::process::exit(1);
        }
        return Ok(());
    }
    let out: Out = res.json()?;
    for line in &out.logs {
        eprintln!("[{}] {}", line.level, line.message);
    }
    if let Some(error) = out.error {
        if out.timeout {
            bail!("timed out: {error}");
        }
        bail!("{error}");
    }
    println!("{}", serde_json::to_string_pretty(&out.result)?);
    Ok(())
}
