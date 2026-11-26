//! Apex landing page: a live card grid of every site directory, newest
//! deploy first.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};

use crate::http::{self, Res};
use crate::storage;
use crate::state::AppState;
use crate::static_files::decode_text;

/// One card on the page.
#[derive(Debug, Clone, PartialEq)]
pub struct SiteCard {
    pub name: String,
    /// Shown under the title: the primary custom domain or `<name>.<base>`.
    pub host: String,
    pub url: String,
    pub title: String,
    /// Epoch milliseconds, if known.
    pub deployed_at: Option<i64>,
}

pub async fn apex_response(state: &AppState, headers: &HeaderMap, https: bool) -> Res {
    let (scheme, authority) = state.config().request_origin(headers, https);
    let state = state.clone();
    // All filesystem work, so do it off the async workers.
    let cards =
        tokio::task::spawn_blocking(move || collect_cards(&state, &scheme, &authority)).await;
    match cards {
        Ok(cards) => {
            let now = now_ms();
            http::typed(
                StatusCode::OK,
                "text/html; charset=utf-8",
                render(&cards, now),
            )
        }
        Err(e) => http::internal_error(&format!("apex listing: {e}")),
    }
}

fn collect_cards(state: &AppState, scheme: &str, authority: &str) -> Vec<SiteCard> {
    let base = &state.config().base_domain;
    // Missing/unreadable sites dir: an empty list. Symlinks are not listed
    // (a Dirent for a symlink is not a directory).
    let names: Vec<String> = std::fs::read_dir(&state.config().sites_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();

    let mut cards: Vec<SiteCard> = names
        .into_iter()
        .map(|name| {
            // A site with an active primary custom domain is listed under it
            // (always https: Caddy issues custom domains a cert on demand).
            let primary = state.domains().primary_domain(&name);
            let (host, url) = match &primary {
                Some(p) => (p.clone(), format!("https://{p}/")),
                None => (
                    format!("{name}.{base}"),
                    format!("{scheme}://{name}.{authority}/"),
                ),
            };
            let title = site_title(&state.site_dir(&name)).unwrap_or_else(|| name.clone());
            let deployed_at = site_deployed_at(state, &name);
            SiteCard {
                name,
                host,
                url,
                title,
                deployed_at,
            }
        })
        .collect();
    sort_cards(&mut cards);
    cards
}

/// Most recently deployed first; unknown deploy times sink to the bottom; ties
/// alphabetical.
pub fn sort_cards(cards: &mut [SiteCard]) {
    cards.sort_by(|a, b| b.deployed_at.cmp(&a.deployed_at).then_with(|| a.name.cmp(&b.name)));
}

/// The `deployed_at` recorded in the site's meta table on each file write,
/// else the newest mtime of `public/index.html` / `singlepage.json`. Only
/// databases that already exist are read (listing never creates one).
fn site_deployed_at(state: &AppState, name: &str) -> Option<i64> {
    let meta = state
        .storage()
        .meta_get_if_exists(name, storage::DEPLOYED_AT_META)
        .unwrap_or_else(|e| {
            eprintln!("apex: reading deployed_at for {name}: {e}");
            None
        });
    if let Some(ms) = meta.and_then(|v| v.parse::<i64>().ok()).filter(|&ms| ms > 0) {
        return Some(ms);
    }
    let dir = state.site_dir(name);
    ["public/index.html", "singlepage.json"]
        .iter()
        .filter_map(|rel| std::fs::metadata(dir.join(rel)).ok()?.modified().ok())
        .filter_map(epoch_ms)
        .max()
}

/// Milliseconds since the epoch (`None` before 1970).
fn epoch_ms(t: SystemTime) -> Option<i64> {
    i64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

fn now_ms() -> i64 {
    epoch_ms(SystemTime::now()).unwrap_or(0)
}

/// How much of `public/index.html` is searched for its `<title>`.
const TITLE_SCAN_BYTES: u64 = 8 * 1024;

/// The trimmed text of the first `<title>…</title>` (tag case-insensitive)
/// in the first [`TITLE_SCAN_BYTES`] of `public/index.html`; `None` if there
/// is none or it is blank.
pub fn site_title(site_dir: &Path) -> Option<String> {
    use std::io::Read;
    let path = site_dir.join("public").join("index.html");
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut head = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(TITLE_SCAN_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    find_title(&decode_text(&head))
}

/// The trimmed, non-empty text between the first `<title>` and the
/// `</title>` that follows it with no other tag in between (tags matched
/// case-insensitively).
fn find_title(head: &str) -> Option<String> {
    const OPEN: &str = "<title>";
    const CLOSE: &str = "</title>";
    let lower = head.to_ascii_lowercase(); // same byte offsets: ASCII-only change
    let mut from = 0;
    while let Some(off) = lower[from..].find(OPEN) {
        let start = from + off + OPEN.len();
        let end = lower[start..].find('<').map_or(lower.len(), |i| start + i);
        if lower[end..].starts_with(CLOSE) {
            let title = head[start..end].trim();
            return (!title.is_empty()).then(|| title.to_owned());
        }
        from = from + off + 1;
    }
    None
}

/// Compact relative time, e.g. "just now", "5 minutes ago".
pub fn time_ago(ts: i64, now: i64) -> String {
    let sec = ((now - ts) as f64 / 1000.0).round();
    if sec < 45.0 {
        return "just now".to_owned();
    }
    const UNITS: [(f64, &str); 4] = [
        (60.0, "hour"),
        (24.0, "day"),
        (30.0, "month"),
        (12.0, "year"),
    ];
    let mut value = sec / 60.0;
    let mut label = "minute";
    for (size, name) in UNITS {
        if value < size {
            break;
        }
        value /= size;
        label = name;
    }
    let n = value.round();
    let plural = if n == 1.0 { "" } else { "s" };
    format!("{n} {label}{plural} ago")
}

/// The deploy time for the card's tooltip, in UTC (`2025-01-01 12:00 UTC`).
pub fn utc_string(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts.strftime("%Y-%m-%d %H:%M UTC").to_string(),
        Err(_) => String::new(),
    }
}

/// Escape `&`, `<`, `>` and `"` for HTML text and double-quoted attributes.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// The page.
pub fn render(cards: &[SiteCard], now: i64) -> String {
    let grid = if cards.is_empty() {
        r#"<p class="empty">No sites found in <code>./sites</code> yet.</p>"#.to_owned()
    } else {
        let cards: Vec<String> = cards.iter().map(|c| render_card(c, now)).collect();
        format!("<div class=\"grid\">\n{}\n    </div>", cards.join("\n"))
    };
    format!("{PAGE_HEAD}{grid}\n</body>\n</html>")
}

fn render_card(c: &SiteCard, now: i64) -> String {
    let url = escape_html(&c.url);
    let title = escape_html(&c.title);
    let sub = escape_html(&c.host);
    let deployed = match c.deployed_at {
        Some(ts) => format!(
            "<span class=\"deployed\" title=\"{}\">Deployed {}</span>",
            escape_html(&utc_string(ts)),
            escape_html(&time_ago(ts, now))
        ),
        None => String::new(),
    };
    format!(
        r#"      <a class="card" href="{url}">
        <div class="thumb">
          <iframe src="{url}" loading="lazy" scrolling="no" tabindex="-1"
                  aria-hidden="true" sandbox="allow-scripts allow-same-origin"></iframe>
        </div>
        <div class="meta">
          <span class="title">{title}</span>
          <span class="sub">{sub}</span>
          {deployed}
        </div>
      </a>"#
    )
}

/// Everything before the card grid.
const PAGE_HEAD: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sites</title>
<style>
  :root {
    color-scheme: light dark;
    --preview-w: 1280px;    /* virtual viewport the iframe renders at */
    --card-w: 340px;        /* on-screen thumbnail width */
    --preview-scale: 0.265625; /* = card-w / preview-w */
  }
  * { box-sizing: border-box; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    margin: 0; padding: 3rem 1.5rem 4rem;
    background: #0b0d12; color: #e8e8ea;
    background-image: radial-gradient(1200px 600px at 50% -10%, #1a2030 0%, #0b0d12 60%);
    min-height: 100vh;
  }
  header { max-width: 1120px; margin: 0 auto 2.5rem; }
  h1 { margin: 0 0 .4rem; font-size: 2rem; letter-spacing: -0.02em; }
  header p { margin: 0; color: #9aa0ac; }
  .grid {
    max-width: 1120px; margin: 0 auto;
    display: grid; gap: 1.5rem; justify-content: center;
    grid-template-columns: repeat(auto-fill, var(--card-w));
  }
  .card {
    display: flex; flex-direction: column;
    text-decoration: none; color: inherit;
    background: #141821; border: 1px solid #232838; border-radius: 14px;
    overflow: hidden;
    transition: transform .15s ease, border-color .15s ease, box-shadow .15s ease;
  }
  .card:hover {
    transform: translateY(-3px);
    border-color: #3a4258;
    box-shadow: 0 12px 30px rgba(0,0,0,.45);
  }
  .thumb {
    position: relative; width: var(--card-w); aspect-ratio: 4 / 3;
    overflow: hidden; background: #0f1218;
    border-bottom: 1px solid #232838;
  }
  .thumb iframe {
    position: absolute; top: 0; left: 0;
    width: var(--preview-w); height: calc(var(--preview-w) * 3 / 4);
    border: 0;
    transform: scale(var(--preview-scale)); transform-origin: top left;
    pointer-events: none;
  }
  .meta { display: flex; flex-direction: column; gap: .15rem; padding: .85rem 1rem 1rem; }
  .title { font-weight: 600; font-size: 1rem; }
  .sub { font-size: .8rem; color: #8b91a0; }
  .deployed { font-size: .75rem; color: #6f7686; margin-top: .35rem; }
  .empty { max-width: 1120px; margin: 0 auto; color: #9aa0ac; }
  code { background: #1b2130; padding: .1rem .35rem; border-radius: 5px; }
</style>
</head>
<body>
  <header>
    <h1>Sites</h1>
  </header>
  "#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(
            find_title("<title>  Demo  </title>").as_deref(),
            Some("Demo")
        );
        assert_eq!(find_title("<TITLE>Up</Title>").as_deref(), Some("Up"));
        assert_eq!(find_title("<title>a\nb</title>").as_deref(), Some("a\nb"));
        assert_eq!(find_title("<title>a<b>c</title>"), None);
        assert_eq!(
            find_title("<title>a<b>c</title><title>x</title>").as_deref(),
            Some("x")
        );
        assert_eq!(find_title("<title><title>y</title>").as_deref(), Some("y"));
        assert_eq!(find_title("<title> \t\n </title>"), None);
        assert_eq!(find_title("<title>x"), None);
        assert_eq!(find_title("<title >x</title>"), None);
    }

    #[test]
    fn the_title_is_looked_for_in_the_first_8_kib() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("public")).expect("mkdir");
        let page = |html: String| {
            std::fs::write(dir.path().join("public/index.html"), html).expect("write");
            site_title(dir.path())
        };
        // 8176 bytes of padding + 16 bytes of tags and title: exactly 8 KiB.
        assert_eq!(page(format!("{}<title>t</title>", "é".repeat(4088))).as_deref(), Some("t"));
        assert_eq!(page(format!("{}<title>t</title>", "é".repeat(4089))), None);
        assert_eq!(page("\u{FEFF}<TITLE> Hi </TITLE>".to_owned()).as_deref(), Some("Hi"));
        std::fs::remove_file(dir.path().join("public/index.html")).expect("rm");
        assert_eq!(site_title(dir.path()), None);
    }

    #[test]
    fn relative_times() {
        let now = 1_000_000_000_000;
        let ago = |s: f64| time_ago(now - (s * 1000.0) as i64, now);
        assert_eq!(ago(0.0), "just now");
        assert_eq!(ago(44.4), "just now");
        assert_eq!(ago(-500.0), "just now");
        assert_eq!(ago(45.0), "1 minute ago");
        assert_eq!(ago(89.0), "1 minute ago");
        assert_eq!(ago(90.0), "2 minutes ago");
        assert_eq!(ago(3599.0), "60 minutes ago");
        assert_eq!(ago(3600.0), "1 hour ago");
        assert_eq!(ago(86400.0 * 3.0), "3 days ago");
        assert_eq!(ago(86400.0 * 30.0), "1 month ago");
        assert_eq!(ago(86400.0 * 400.0), "1 year ago");
        assert_eq!(ago(86400.0 * 30.0 * 12.0 * 3.0), "3 years ago");
    }

    #[test]
    fn sorting() {
        let card = |name: &str, at: Option<i64>| SiteCard {
            name: name.into(),
            host: String::new(),
            url: String::new(),
            title: String::new(),
            deployed_at: at,
        };
        let mut v = vec![
            card("b", None),
            card("a", None),
            card("c", Some(5)),
            card("d", Some(9)),
            card("e", Some(5)),
        ];
        sort_cards(&mut v);
        let names: Vec<&str> = v.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["d", "c", "e", "a", "b"]);
    }

    #[test]
    fn utc_format() {
        assert_eq!(utc_string(1735689600000), "2025-01-01 00:00 UTC");
        assert_eq!(utc_string(1735732800999), "2025-01-01 12:00 UTC");
    }

    #[test]
    fn escaping() {
        assert_eq!(
            escape_html(r#"<a href="x">&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;'&lt;/a&gt;"
        );
    }

    #[test]
    fn empty_page_shape() {
        let page = render(&[], 0);
        assert!(page.starts_with("<!doctype html>\n<html lang=\"en\">\n<head>\n"));
        assert!(page.ends_with(
            "  <header>\n    <h1>Sites</h1>\n  </header>\n  <p class=\"empty\">No sites found in <code>./sites</code> yet.</p>\n</body>\n</html>"
        ));
    }
}
