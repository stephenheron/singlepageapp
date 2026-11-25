//! Per-site environment variables, exposed to server/cron code as `ctx.env`
//! (`src/env.ts`).
//!
//! A site's secrets live in `sites/<name>/.env`, uploaded through the
//! deploy-key API, outside `public/` so never served, never broadcast. User
//! code can't write it. Parsed results are cached per site, keyed on the
//! file's mtime and size, so a re-uploaded file is picked up on the next call
//! without re-reading an unchanged one.
//!
//! The TS calls `node:util`'s `parseEnv`, which in Bun 1.4 is Bun's own dotenv
//! parser (`src/dotenv/env_loader.rs` in oven-sh/bun, with overrides on and
//! `$VAR` expansion off), not Node's. [`parse`] ports that parser.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::sites;

/// A parsed `.env`: entries in first-definition order (a later duplicate
/// replaces the value in place, like the JS object the TS builds).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteEnv {
    pub vars: Vec<(String, String)>,
}

impl SiteEnv {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// `JSON.stringify(readSiteEnv(site))`, what the sandbox receives. A JS
    /// object enumerates array-index keys (`"0"`, `"2023"`) first in numeric
    /// order, then the rest in insertion order; this reproduces that.
    pub fn to_json(&self) -> String {
        let mut index: Vec<(u32, &(String, String))> = Vec::new();
        let mut named: Vec<&(String, String)> = Vec::new();
        for kv in &self.vars {
            match array_index(&kv.0) {
                Some(i) => index.push((i, kv)),
                None => named.push(kv),
            }
        }
        index.sort_by_key(|(i, _)| *i);
        let mut out = String::from("{");
        let mut first = true;
        for (k, v) in index.iter().map(|(_, kv)| *kv).chain(named) {
            if !first {
                out.push(',');
            }
            first = false;
            // serde_json escapes strings exactly as JSON.stringify does for
            // well-formed text (", \, control characters; nothing else).
            out.push_str(&serde_json::Value::String(k.clone()).to_string());
            out.push(':');
            out.push_str(&serde_json::Value::String(v.clone()).to_string());
        }
        out.push('}');
        out
    }
}

/// A canonical array index: `0` or no leading zero, below 2^32 - 1.
fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    k.parse::<u32>().ok().filter(|i| *i != u32::MAX)
}

/// The `.env` reader with its mtime cache. Cheap to clone.
#[derive(Clone)]
pub struct EnvCache {
    sites_dir: PathBuf,
    cache: Arc<Mutex<HashMap<String, Cached>>>,
}

struct Cached {
    sig: (Option<SystemTime>, u64),
    env: Arc<SiteEnv>,
}

impl EnvCache {
    pub fn new(sites_dir: PathBuf) -> EnvCache {
        EnvCache {
            sites_dir,
            cache: Arc::default(),
        }
    }

    /// `readSiteEnv`: the site's parsed `.env`; empty if absent or unreadable.
    pub fn read(&self, site: &str) -> Arc<SiteEnv> {
        let path = sites::site_dir(&self.sites_dir, site).join(".env");
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let sig = match std::fs::metadata(&path) {
            Ok(m) => (m.modified().ok(), m.len()),
            Err(_) => {
                cache.remove(site); // file gone: forget any cached values
                return Arc::default();
            }
        };
        if let Some(hit) = cache.get(site)
            && hit.sig == sig
        {
            return Arc::clone(&hit.env);
        }
        // `readFileSync(path, "utf8")`: invalid UTF-8 becomes U+FFFD. A
        // directory or a read racing a delete reads as empty.
        let env = match std::fs::read(&path) {
            Ok(bytes) => Arc::new(parse(String::from_utf8_lossy(&bytes).as_bytes())),
            Err(_) => Arc::default(),
        };
        cache.insert(
            site.to_owned(),
            Cached {
                sig,
                env: Arc::clone(&env),
            },
        );
        env
    }
}

// --- Bun's dotenv parser ------------------------------------------------------

/// ASCII only: trimming bytes of a multi-byte sequence would corrupt it.
const WHITESPACE: &[u8] = b"\t\x0B\x0C \n\r";

fn is_ws(b: u8) -> bool {
    WHITESPACE.contains(&b)
}

struct Parser<'a> {
    pos: usize,
    src: &'a [u8],
}

/// Parse `.env` text (Bun's `Loader::load_from_string::<true, false>`).
pub fn parse(src: &[u8]) -> SiteEnv {
    let src = src.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(src);
    let mut p = Parser { pos: 0, src };
    let mut vars: Vec<(String, String)> = Vec::new();
    while p.pos < p.src.len() {
        let Some(key) = p.parse_key(true) else {
            p.skip_line();
            continue;
        };
        let value = p.parse_value();
        let key = String::from_utf8_lossy(key).into_owned();
        let value = String::from_utf8_lossy(&value).into_owned();
        match vars.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => vars.push((key, value)),
        }
    }
    SiteEnv { vars }
}

impl<'a> Parser<'a> {
    fn skip_line(&mut self) {
        match self.src[self.pos..]
            .iter()
            .position(|b| *b == b'\n' || *b == b'\r')
        {
            Some(i) => self.pos += i + 1,
            None => self.pos = self.src.len(),
        }
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.src.len() && is_ws(self.src[self.pos]) {
            self.pos += 1;
        }
    }

    fn parse_key(&mut self, check_export: bool) -> Option<&'a [u8]> {
        if check_export {
            self.skip_whitespace();
        }
        let start = self.pos;
        let mut end = start;
        while end < self.src.len()
            && matches!(self.src[end], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.')
        {
            end += 1;
        }
        if end < self.src.len() && start < end {
            self.pos = end;
            self.skip_whitespace();
            if self.pos < self.src.len() {
                if check_export
                    && end < self.pos
                    && &self.src[start..end] == b"export"
                    && let Some(key) = self.parse_key(false)
                {
                    return Some(key);
                }
                match self.src[self.pos] {
                    b'=' => {
                        self.pos += 1;
                        return Some(&self.src[start..end]);
                    }
                    // YAML-ish `KEY: value` (the colon must be followed by whitespace).
                    b':' if self.src.get(self.pos + 1).is_some_and(|b| is_ws(*b)) => {
                        self.pos += 2;
                        return Some(&self.src[start..end]);
                    }
                    _ => {}
                }
            }
        }
        self.pos = start;
        None
    }

    /// A value starting with a quote; `None` if it is never closed (the value
    /// is then taken unquoted). Within `"…"`, `\n` and `\r` are the only
    /// escapes; a lone CR becomes LF and CRLF becomes LF in every quote style.
    fn parse_quoted(&mut self, quote: u8) -> Option<Vec<u8>> {
        let start = self.pos;
        let mut end = start + 1;
        while end < self.src.len() {
            match self.src[end] {
                b'\\' => end += 1,
                q if q == quote => {
                    end += 1;
                    // The first unescaped closing quote ends the value; the rest
                    // of the line is discarded.
                    self.pos = end;
                    self.skip_line();
                    let mut out = Vec::new();
                    let mut i = start;
                    while i < end {
                        match self.src[i] {
                            b'\\' if quote == b'"' => {
                                match self.src.get(i + 1) {
                                    Some(b'n') => out.push(b'\n'),
                                    Some(b'r') => out.push(b'\r'),
                                    _ => out.extend_from_slice(&self.src[i..(i + 2).min(end)]),
                                }
                                i += 2;
                            }
                            b'\r' => {
                                i += 1;
                                if i >= end || self.src[i] != b'\n' {
                                    out.push(b'\n');
                                }
                            }
                            c => {
                                out.push(c);
                                i += 1;
                            }
                        }
                    }
                    // Drop the surrounding quotes.
                    let len = out.len();
                    return Some(out.get(1..len.saturating_sub(1)).unwrap_or(&[]).to_vec());
                }
                _ => {}
            }
            end += 1;
        }
        None
    }

    fn parse_value(&mut self) -> Vec<u8> {
        let start = self.pos;
        self.skip_whitespace();
        if self.pos >= self.src.len() {
            return Vec::new();
        }
        let quote = self.src[self.pos];
        if matches!(quote, b'`' | b'"' | b'\'')
            && let Some(v) = self.parse_quoted(quote)
        {
            return v;
        }
        // Unquoted (or an unterminated quote): up to a comment or line end,
        // trimmed. Scanning restarts at `start`, before the skipped whitespace.
        let mut end = start;
        while end < self.src.len() && !matches!(self.src[end], b'#' | b'\r' | b'\n') {
            end += 1;
        }
        self.pos = end;
        let raw = &self.src[start..end];
        let lead = raw.iter().position(|b| !is_ws(*b)).unwrap_or(raw.len());
        let trail = raw.iter().rposition(|b| !is_ws(*b)).map_or(lead, |i| i + 1);
        raw[lead..trail.max(lead)].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(s: &str) -> Vec<(String, String)> {
        parse(s.as_bytes()).vars
    }

    fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
        p.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// Every expectation below was produced by `require("node:util").parseEnv`
    /// in Bun 1.4.2.
    #[test]
    fn matches_bun_parse_env() {
        assert_eq!(
            env(
                "A=1\nB = 2 \n#c\nexport C=3\nD=\"x\\ny\"\nE='q'\nF=`b`\nG=1 # cmt\nH=\"a\" junk\n=x\nI\nJ=\"multi\nline\"\n  K  =  v  v  \nL=\"unterminated\nM=2"
            ),
            pairs(&[
                ("A", "1"),
                ("B", "2"),
                ("C", "3"),
                ("D", "x\ny"),
                ("E", "q"),
                ("F", "b"),
                ("G", "1"),
                ("H", "a"),
                ("J", "multi\nline"),
                ("K", "v  v"),
                ("L", "\"unterminated"),
                ("M", "2"),
            ])
        );
        assert_eq!(env("\u{FEFF}A=1"), pairs(&[("A", "1")]));
        assert_eq!(env("A=1\r\nB=2\r\n"), pairs(&[("A", "1"), ("B", "2")]));
        assert_eq!(env("export  X=1"), pairs(&[("X", "1")]));
        assert_eq!(env("A=\"x\"#y"), pairs(&[("A", "x")]));
        assert_eq!(env("A=#notcomment"), pairs(&[("A", "")]));
        assert_eq!(env("A= \"sp\" "), pairs(&[("A", "sp")]));
        assert_eq!(env("A=a\\nb"), pairs(&[("A", "a\\nb")]));
        assert_eq!(env("A='a\\nb'"), pairs(&[("A", "a\\nb")]));
        assert_eq!(env("A=\"\\\\n\""), pairs(&[("A", "\\\\n")]));
        assert_eq!(
            env("A=\"a\\tb\\rc\\\\d\\\"e\""),
            pairs(&[("A", "a\\tb\rc\\\\d\\\"e")])
        );
        assert_eq!(
            env("A=1\nB=$A\nC=${A}x"),
            pairs(&[("A", "1"), ("B", "$A"), ("C", "${A}x")])
        );
        assert_eq!(env("A=x\\\nB=y"), pairs(&[("A", "x\\"), ("B", "y")]));
        assert_eq!(env("A:1\nB: 2"), pairs(&[("B", "2")]));
        assert_eq!(env("A = \"  pad  \""), pairs(&[("A", "  pad  ")]));
        assert_eq!(env("A=\"un\nB=1\n\""), pairs(&[("A", "un\nB=1\n")]));
        assert_eq!(env("A=`x\ny`"), pairs(&[("A", "x\ny")]));
        assert_eq!(env("  # c\n  A=1"), pairs(&[("A", "1")]));
        assert_eq!(env("A=1\nA=2"), pairs(&[("A", "2")]));
        assert_eq!(env("A=\"\""), pairs(&[("A", "")]));
        assert_eq!(env("A=''"), pairs(&[("A", "")]));
        assert_eq!(
            env("a.b-c=1\n1A=2\nA B=3"),
            pairs(&[("a.b-c", "1"), ("1A", "2")])
        );
        assert_eq!(env("A=b=c"), pairs(&[("A", "b=c")]));
        assert_eq!(env("A=\"q\"\"r\""), pairs(&[("A", "q")]));
        assert_eq!(env("export A"), pairs(&[]));
        assert_eq!(env("A=v\t\t"), pairs(&[("A", "v")]));
        assert_eq!(env("A=\tv"), pairs(&[("A", "v")]));
        assert_eq!(env(""), pairs(&[]));
        assert_eq!(env("A="), pairs(&[("A", "")]));
    }

    #[test]
    fn json_key_order() {
        let e = parse(b"b=1\n10=x\na=2\n2=y\n01=z\n");
        assert_eq!(
            e.to_json(),
            r#"{"2":"y","10":"x","b":"1","a":"2","01":"z"}"#
        );
        assert_eq!(parse(b"Q=\"a\\\"b\"").to_json(), r#"{"Q":"a\\\"b"}"#);
    }

    #[test]
    fn cache_follows_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("s")).expect("mkdir");
        let cache = EnvCache::new(dir.path().to_owned());
        assert_eq!(*cache.read("s"), SiteEnv::default());
        let f = dir.path().join("s/.env");
        std::fs::write(&f, "API_KEY=first\n").expect("write");
        assert_eq!(cache.read("s").get("API_KEY"), Some("first"));
        // Different size: re-read even within the same mtime tick.
        std::fs::write(&f, "API_KEY=second\nEXTRA=x\n").expect("write");
        let e = cache.read("s");
        assert_eq!(e.get("API_KEY"), Some("second"));
        assert_eq!(e.get("EXTRA"), Some("x"));
        std::fs::remove_file(&f).expect("rm");
        assert_eq!(*cache.read("s"), SiteEnv::default());
        assert_eq!(*cache.read("missing-site"), SiteEnv::default());
    }
}
