//! `logs`: what the site's server and cron code wrote with `console.*`
//! (`GET /api/sites/<name>/logs`, deploy key). The server keeps the last
//! 1000 lines per slot; `--follow` polls for new ones after the last id seen.

use std::time::Duration;

use anyhow::bail;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use crate::http::{Api, Body};
use crate::project::Config;
use crate::releases::deploy_api;

/// The most lines the server keeps (and returns at once).
pub const MAX_LINES: u32 = 1000;
pub const DEFAULT_LINES: u32 = 100;
const POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Line {
    pub id: i64,
    /// Epoch milliseconds.
    pub ts: i64,
    pub source: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct Logs {
    logs: Vec<Line>,
}

async fn fetch(
    api: &Api,
    cfg: &Config,
    live: bool,
    after: Option<i64>,
    limit: u32,
) -> anyhow::Result<Vec<Line>> {
    let mut url = api.url(&[&cfg.site, "logs"]);
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("slot", if live { "live" } else { "preview" })
            .append_pair("limit", &limit.to_string());
        if let Some(a) = after {
            q.append_pair("after", &a.to_string());
        }
    }
    let res = api.send(Method::GET, url, Body::None).await?;
    if res.status == StatusCode::NOT_FOUND && res.error_message() == "not found" {
        bail!(
            "{} can't show logs yet (its server predates them); update it",
            cfg.endpoint_str()
        );
    }
    if !res.status.is_success() {
        bail!("{}", res.error_message());
    }
    Ok(res.json::<Logs>()?.logs)
}

/// `2026-11-27 14:03:12.345 warn  server/a.js  message`, in `tz`; further
/// lines of a multi-line message are indented under the first.
pub fn format_line(line: &Line, tz: &TimeZone) -> String {
    let at = Timestamp::from_millisecond(line.ts)
        .map(|t| {
            t.to_zoned_datetime(tz.clone())
                .strftime("%Y-%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_else(|_| line.ts.to_string());
    let head = format!("{at} {:<5} {}  ", line.level, line.source);
    let indent = " ".repeat(head.chars().count());
    let mut out = head;
    for (i, part) in line.message.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
            out.push_str(&indent);
        }
        out.push_str(part);
    }
    out
}

fn print(lines: &[Line], json: bool, tz: &TimeZone) -> anyhow::Result<()> {
    for line in lines {
        if json {
            println!("{}", serde_json::to_string(line)?);
        } else {
            println!("{}", format_line(line, tz));
        }
    }
    Ok(())
}

pub async fn logs(live: bool, lines: u32, follow: bool, json: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    let tz = TimeZone::system();
    let first = fetch(&api, &cfg, live, None, lines).await?;
    let slot = if live { "live site" } else { "preview" };
    if first.is_empty() && !follow && !json {
        eprintln!("No log lines from the {slot} yet.");
    }
    print(&first, json, &tz)?;
    if !follow {
        return Ok(());
    }
    if !json {
        eprintln!("Following the {slot}'s logs (Ctrl-C to stop)…");
    }
    // Before any line, 0: the first line logged has id 1 or more.
    let mut cursor = first.last().map_or(0, |l| l.id);
    loop {
        let batch = tokio::select! {
            b = fetch(&api, &cfg, live, Some(cursor), MAX_LINES) => b?,
            _ = tokio::signal::ctrl_c() => return Ok(()),
        };
        print(&batch, json, &tz)?;
        if let Some(last) = batch.last() {
            cursor = last.id;
        }
        // A full batch may have more behind it: ask again at once.
        if batch.len() < MAX_LINES as usize {
            tokio::select! {
                () = tokio::time::sleep(POLL) => {}
                _ = tokio::signal::ctrl_c() => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_show_time_level_source_and_indented_continuations() {
        let line = Line {
            id: 1,
            ts: 1_795_000_000_123,
            source: "server/a.js".into(),
            level: "warn".into(),
            message: "first\nsecond".into(),
        };
        let at = Timestamp::from_millisecond(line.ts)
            .expect("ts")
            .to_zoned_datetime(TimeZone::UTC)
            .strftime("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let head = format!("{at} warn  server/a.js  ");
        assert_eq!(
            format_line(&line, &TimeZone::UTC),
            format!("{head}first\n{}second", " ".repeat(head.len()))
        );
        assert!(at.ends_with(".123"), "{at}");
    }
}
