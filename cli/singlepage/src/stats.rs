//! `stats`: the site's page loads and function calls, from the hourly
//! counters the server keeps (`GET /api/sites/<name>/stats`, deploy key).

use std::collections::BTreeMap;

use anyhow::{Context as _, bail};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use reqwest::{Method, StatusCode};
use serde::Deserialize;

use crate::http::Body;
use crate::releases::deploy_api;

/// The longest window the server keeps.
pub const MAX_DAYS: u32 = 90;
const DEFAULT_DAYS: u32 = 30;
const HOUR_SECS: i64 = 3600;

#[derive(Debug, Clone, Deserialize)]
pub struct Stats {
    /// First UTC day of the window, `YYYY-MM-DD`.
    pub from: String,
    pub rows: Vec<Row>,
}

/// One counter row: per UTC `day`, or per `hour` (`2026-11-26T14:00Z`).
#[derive(Debug, Clone, Deserialize)]
pub struct Row {
    pub day: Option<String>,
    pub hour: Option<String>,
    pub kind: String,
    pub name: String,
    pub calls: u64,
    pub errors: u64,
    pub total_ms: u64,
}

pub async fn stats(days: Option<u32>, hourly: bool, json: bool) -> anyhow::Result<()> {
    let (cfg, api) = deploy_api()?;
    // Hourly lines cover the last N x 24 hours, which reach into one UTC day
    // more than N whole days.
    let (query_days, by) = match (hourly, days) {
        (true, d) => ((d.unwrap_or(1) + 1).min(MAX_DAYS), "hour"),
        (false, d) => (d.unwrap_or(DEFAULT_DAYS), "day"),
    };
    let mut url = api.url(&[&cfg.site, "stats"]);
    url.query_pairs_mut()
        .append_pair("days", &query_days.to_string())
        .append_pair("by", by);
    let res = api.send(Method::GET, url, Body::None).await?;
    if res.status == StatusCode::NOT_FOUND && res.error_message() == "not found" {
        bail!(
            "{} doesn't keep stats yet (its server predates them)",
            cfg.endpoint_str()
        );
    }
    if json {
        let res = res.check()?;
        println!("{}", String::from_utf8_lossy(&res.body).trim_end());
        return Ok(());
    }
    let stats: Stats = res.json()?;
    let report = if hourly {
        let hours = i64::from(days.unwrap_or(1)) * 24;
        hourly_report(&stats, hours, Timestamp::now(), &TimeZone::system())?
    } else {
        daily_report(&stats, days.unwrap_or(DEFAULT_DAYS))
    };
    print!("{report}");
    Ok(())
}

/// `8412` as `8,412`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Lay out `rows` (the first is the header) in columns two spaces apart;
/// `right[i]` right-aligns column `i`. Trailing spaces are dropped.
fn columns(rows: &[Vec<String>], right: &[bool]) -> String {
    let n = right.len();
    let widths: Vec<usize> = (0..n)
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in rows {
        let mut line = String::new();
        for i in 0..n {
            if i > 0 {
                line.push_str("  ");
            }
            let pad = " ".repeat(widths[i] - r[i].chars().count());
            if right[i] {
                line.push_str(&pad);
                line.push_str(&r[i]);
            } else {
                line.push_str(&r[i]);
                line.push_str(&pad);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// One name's counts over the window.
#[derive(Default)]
struct Totals {
    calls: u64,
    errors: u64,
    total_ms: u64,
}

/// Totals per name for one kind, busiest first.
fn totals(stats: &Stats, kind: &str) -> Vec<(String, Totals)> {
    let mut by_name: BTreeMap<&str, Totals> = BTreeMap::new();
    for r in stats.rows.iter().filter(|r| r.kind == kind) {
        let t = by_name.entry(&r.name).or_default();
        t.calls += r.calls;
        t.errors += r.errors;
        t.total_ms += r.total_ms;
    }
    let mut list: Vec<(String, Totals)> = by_name
        .into_iter()
        .map(|(n, t)| (n.to_owned(), t))
        .collect();
    list.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(&b.0)));
    list
}

/// Pages by loads and functions by calls, summed over the window.
pub fn daily_report(stats: &Stats, days: u32) -> String {
    let plural = if days == 1 { "" } else { "s" };
    let mut out = format!("Last {days} day{plural} (UTC)\n");
    let (pages, fns) = (totals(stats, "page"), totals(stats, "fn"));
    if pages.is_empty() && fns.is_empty() {
        out.push_str("\nNo page loads or function calls.\n");
        return out;
    }
    // Both sections share the name column, so their numbers line up.
    let width = pages
        .iter()
        .chain(&fns)
        .map(|(name, _)| name.chars().count() + 2)
        .chain(["Functions".len()])
        .max()
        .unwrap_or(0);
    let name = |n: &str| format!("{n:<width$}");
    if !pages.is_empty() {
        let mut rows = vec![vec![name("Pages"), "loads".to_owned()]];
        rows.extend(
            pages
                .iter()
                .map(|(n, t)| vec![name(&format!("  {n}")), thousands(t.calls)]),
        );
        out.push('\n');
        out.push_str(&columns(&rows, &[false, true]));
    }
    if !fns.is_empty() {
        let mut rows = vec![vec![
            name("Functions"),
            "calls".to_owned(),
            "errors".to_owned(),
            "avg".to_owned(),
        ]];
        rows.extend(fns.iter().map(|(n, t)| {
            let errors = if t.errors == 0 {
                "0".to_owned()
            } else {
                // Calls are never fewer than errors.
                let pct = t.errors as f64 * 100.0 / t.calls.max(1) as f64;
                format!("{} ({pct:.1}%)", thousands(t.errors))
            };
            let avg = (t.total_ms as f64 / t.calls.max(1) as f64).round();
            vec![
                name(&format!("  {n}")),
                thousands(t.calls),
                errors,
                format!("{} ms", thousands(avg as u64)),
            ]
        }));
        out.push('\n');
        out.push_str(&columns(&rows, &[false, true, false, true]));
    }
    out
}

/// Hours since the epoch of `YYYY-MM-DDTHH:00Z`, or of `YYYY-MM-DD` at 00:00.
fn parse_hour(s: &str) -> anyhow::Result<i64> {
    let (date, hour) = match s.split_once('T') {
        Some((d, rest)) => (d, rest.get(..2).unwrap_or("").parse::<i64>().ok()),
        None => (s, Some(0)),
    };
    let hour = hour.with_context(|| format!("unexpected hour {s:?} from the server"))?;
    let day = date
        .parse::<jiff::civil::Date>()
        .ok()
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
        .with_context(|| format!("unexpected date {s:?} from the server"))?;
    Ok(day.timestamp().as_second().div_euclid(HOUR_SECS) + hour)
}

/// One line per hour of the last `hours` up to `now`, in `tz`: page loads,
/// function calls and function errors. Hours before the window the server
/// answered for are left out; hours without traffic show zeros.
pub fn hourly_report(
    stats: &Stats,
    hours: i64,
    now: Timestamp,
    tz: &TimeZone,
) -> anyhow::Result<String> {
    let now_hour = now.as_second().div_euclid(HOUR_SECS);
    let first = (now_hour - hours + 1).max(parse_hour(&stats.from)?);
    // (loads, calls, errors) by hour.
    let mut by_hour: BTreeMap<i64, (u64, u64, u64)> = BTreeMap::new();
    for r in &stats.rows {
        let Some(hour) = &r.hour else { continue };
        let c = by_hour.entry(parse_hour(hour)?).or_default();
        match r.kind.as_str() {
            "page" => c.0 += r.calls,
            "fn" => {
                c.1 += r.calls;
                c.2 += r.errors;
            }
            _ => {}
        }
    }
    let zone = tz.iana_name().unwrap_or("local time");
    let mut out = format!("Last {hours} hours ({zone})\n\n");
    // Within a day the weekday is enough; past it, the date too.
    let label = if hours <= 24 {
        "%a %H:%M"
    } else {
        "%a %d %b %H:%M"
    };
    let mut rows = vec![vec![
        String::new(),
        "loads".into(),
        "calls".into(),
        "errors".into(),
    ]];
    for hour in first..=now_hour {
        let (loads, calls, errors) = by_hour.get(&hour).copied().unwrap_or_default();
        let at = Timestamp::from_second(hour * HOUR_SECS)
            .context("hour out of range")?
            .to_zoned_datetime(tz.clone());
        rows.push(vec![
            at.strftime(label).to_string(),
            thousands(loads),
            thousands(calls),
            thousands(errors),
        ]);
    }
    out.push_str(&columns(&rows, &[false, true, true, true]));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(period: &str, kind: &str, name: &str, calls: u64, errors: u64, total_ms: u64) -> Row {
        let hourly = period.contains('T');
        Row {
            day: (!hourly).then(|| period.to_owned()),
            hour: hourly.then(|| period.to_owned()),
            kind: kind.into(),
            name: name.into(),
            calls,
            errors,
            total_ms,
        }
    }

    #[test]
    fn thousands_separators() {
        for (n, s) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (8412, "8,412"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(thousands(n), s);
        }
    }

    #[test]
    fn daily_sums_per_name_busiest_first() {
        let stats = Stats {
            from: "2026-10-28".into(),
            rows: vec![
                row("2026-11-25", "page", "index.html", 8000, 0, 0),
                row("2026-11-26", "page", "index.html", 412, 0, 0),
                row("2026-11-26", "page", "about/index.html", 960, 0, 0),
                row(
                    "2026-11-25",
                    "fn",
                    "server/api/checkout.js",
                    1000,
                    10,
                    140_000,
                ),
                row("2026-11-26", "fn", "server/api/checkout.js", 102, 4, 14_280),
                row("2026-11-26", "fn", "server/api/search.js", 655, 0, 14_410),
                row("2026-11-26", "cron", "cron/tick.js", 9, 0, 0),
            ],
        };
        assert_eq!(
            daily_report(&stats, 30),
            "Last 30 days (UTC)\n\
             \n\
             Pages                     loads\n\
             \x20 index.html              8,412\n\
             \x20 about/index.html          960\n\
             \n\
             Functions                 calls  errors        avg\n\
             \x20 server/api/checkout.js  1,102  14 (1.3%)  140 ms\n\
             \x20 server/api/search.js      655  0           22 ms\n"
        );
        let empty = Stats {
            from: "2026-11-26".into(),
            rows: vec![],
        };
        assert_eq!(
            daily_report(&empty, 1),
            "Last 1 day (UTC)\n\nNo page loads or function calls.\n"
        );
    }

    #[test]
    fn hourly_lines_in_the_time_zone_with_empty_hours() {
        let stats = Stats {
            from: "2026-11-25".into(),
            rows: vec![
                row("2026-11-26T14:00Z", "page", "index.html", 200, 0, 0),
                row("2026-11-26T14:00Z", "page", "about/index.html", 12, 0, 0),
                row("2026-11-26T14:00Z", "fn", "server/a.js", 41, 0, 900),
                row("2026-11-26T16:00Z", "fn", "server/a.js", 97, 6, 900),
                // Outside the window.
                row("2026-11-26T10:00Z", "page", "index.html", 5, 0, 0),
            ],
        };
        let now: Timestamp = "2026-11-26T16:30:00Z".parse().expect("ts");
        let plus_one = TimeZone::fixed(jiff::tz::offset(1));
        assert_eq!(
            hourly_report(&stats, 3, now, &plus_one).expect("report"),
            "Last 3 hours (local time)\n\
             \n\
             \x20          loads  calls  errors\n\
             Thu 15:00    212     41       0\n\
             Thu 16:00      0      0       0\n\
             Thu 17:00      0     97       6\n"
        );
        // Longer windows show the date; the server's `from` bounds the start.
        let report = hourly_report(&stats, 48, now, &TimeZone::UTC).expect("report");
        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(lines[0], "Last 48 hours (UTC)");
        assert!(lines[3].starts_with("Wed 25 Nov 00:00"), "{report}");
        assert!(
            lines
                .last()
                .is_some_and(|l| l.starts_with("Thu 26 Nov 16:00")),
            "{report}"
        );
        assert_eq!(lines.len(), 3 + 41);
    }

    #[test]
    fn parses_hours_and_days() {
        assert_eq!(parse_hour("1970-01-02").expect("day"), 24);
        assert_eq!(parse_hour("1970-01-02T05:00Z").expect("hour"), 29);
        assert!(parse_hour("yesterday").is_err());
    }
}
