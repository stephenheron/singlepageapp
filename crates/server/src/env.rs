//! Per-site environment variables, exposed to server/cron code as `ctx.env`.
//!
//! A site's secrets live in `sites/<name>/.env`, uploaded through the
//! deploy-key API, outside `public/` so never served, never broadcast. User
//! code can't write it. The site's preview reads the same file, plus
//! [`PREVIEW_VAR`]`=1` so its code can tell where it runs; live code never
//! sees that variable, even if the file sets it. Parsed results are cached per site, keyed on the
//! file's mtime and size, so a re-uploaded file is picked up on the next call
//! without re-reading an unchanged one.
//!
//! The file is parsed with `dotenvy` (the parser the CLI checks `.env` with
//! before syncing it): `KEY=value` lines, `export`, `#` comments, single- and
//! double-quoted values (double quotes allow `\n`, `\"`, `\\` escapes and span
//! lines). One difference from dotenvy's defaults: there is no `$VAR`
//! substitution. A `$` is an ordinary character, so a value never picks up
//! the server's own environment (which holds the operator's secrets) or
//! another variable. A file dotenvy can't parse gives the site no variables.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::sites;

/// A parsed `.env`. A key defined twice keeps its last value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteEnv {
    pub vars: BTreeMap<String, String>,
}

impl SiteEnv {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }
}

/// Set to `"1"` in a preview's `ctx.env`, and never in a live site's.
pub const PREVIEW_VAR: &str = "SINGLEPAGE_PREVIEW";

/// Stands in for `$` while dotenvy parses, so it never substitutes. A
/// Unicode noncharacter: no text file has a reason to contain it.
const DOLLAR: char = '\u{FDD0}';

/// Parse `.env` text, or say why it isn't a valid dotenv file.
pub fn parse(text: &str) -> Result<SiteEnv, String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if text.contains(DOLLAR) {
        return Err("it contains U+FDD0".to_owned());
    }
    let literal = text.replace('$', &DOLLAR.to_string());
    let mut vars = BTreeMap::new();
    for entry in dotenvy::from_read_iter(literal.as_bytes()) {
        let (k, v) = entry.map_err(|e| e.to_string().replace(DOLLAR, "$"))?;
        vars.insert(k.replace(DOLLAR, "$"), v.replace(DOLLAR, "$"));
    }
    Ok(SiteEnv { vars })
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

    /// The site key's `.env` values: the site's parsed file (empty if absent,
    /// unreadable or invalid), with [`PREVIEW_VAR`] set for a preview and
    /// removed for the live site.
    pub fn read(&self, key: &str) -> Arc<SiteEnv> {
        let k = sites::SiteKey::parse(key);
        let file = self.read_file(k.name);
        let mut env = (*file).clone();
        if k.preview {
            env.vars.insert(PREVIEW_VAR.to_owned(), "1".to_owned());
        } else if env.vars.remove(PREVIEW_VAR).is_none() {
            return file;
        }
        Arc::new(env)
    }

    /// The site's parsed `.env` file, cached on its mtime and size.
    fn read_file(&self, site: &str) -> Arc<SiteEnv> {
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
        // Invalid UTF-8 becomes U+FFFD. A directory or a read racing a delete
        // reads as empty.
        let text = std::fs::read(&path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let env = match parse(&text) {
            Ok(env) => Arc::new(env),
            Err(e) => {
                eprintln!("{site}: ignoring .env: {e}");
                Arc::default()
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn env(s: &str) -> Vec<(String, String)> {
        parse(s)
            .unwrap_or_else(|e| panic!("{s:?}: {e}"))
            .vars
            .into_iter()
            .collect()
    }

    fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = p
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn dotenv_syntax() {
        assert_eq!(
            env(
                "A=1\nB = 2\n#c\nexport C=3\nD=\"x\\ny\"\nE='q\\n'\nG=1 # cmt\nJ=\"multi\nline\"\n"
            ),
            pairs(&[
                ("A", "1"),
                ("B", "2"),
                ("C", "3"),
                ("D", "x\ny"),
                ("E", "q\\n"),
                ("G", "1"),
                ("J", "multi\nline"),
            ])
        );
        assert_eq!(env("\u{FEFF}A=1"), pairs(&[("A", "1")]));
        assert_eq!(env("A=1\r\nB=2\r\n"), pairs(&[("A", "1"), ("B", "2")]));
        assert_eq!(
            env("A=\"a \\\"q\\\" \\\\ b\""),
            pairs(&[("A", "a \"q\" \\ b")])
        );
        assert_eq!(env("A=1\nA=2"), pairs(&[("A", "2")]));
        assert_eq!(
            env("A=\"\"\nB=''\nC="),
            pairs(&[("A", ""), ("B", ""), ("C", "")])
        );
        assert_eq!(env(""), pairs(&[]));
        for bad in ["A=\"unterminated", "A=v w", "A B=1", "=x", "A='x"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn dollar_signs_are_literal() {
        // Never the server's environment, nor another variable.
        assert_eq!(
            env(
                "A=1\nB=$A\nC=${A}x\nD=\"$HOME\"\nE='$PATH'\nF=pa$$word\nG=${SINGLEPAGE_ADMIN_TOKEN}"
            ),
            pairs(&[
                ("A", "1"),
                ("B", "$A"),
                ("C", "${A}x"),
                ("D", "$HOME"),
                ("E", "$PATH"),
                ("F", "pa$$word"),
                ("G", "${SINGLEPAGE_ADMIN_TOKEN}"),
            ])
        );
        assert!(parse("A=\u{FDD0}").is_err());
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
        // An invalid file gives no variables.
        std::fs::write(&f, "API_KEY=\"unterminated\n").expect("write");
        assert_eq!(*cache.read("s"), SiteEnv::default());
        std::fs::remove_file(&f).expect("rm");
        assert_eq!(*cache.read("s"), SiteEnv::default());
        assert_eq!(*cache.read("missing-site"), SiteEnv::default());
    }

    #[test]
    fn a_preview_shares_the_site_file_and_is_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("s/preview")).expect("mkdir");
        let cache = EnvCache::new(dir.path().to_owned());
        assert_eq!(cache.read("preview--s").get(PREVIEW_VAR), Some("1"));
        std::fs::write(dir.path().join("s/.env"), "K=v\nSINGLEPAGE_PREVIEW=1\n").expect("write");
        // A preview-local file is never read.
        std::fs::write(dir.path().join("s/preview/.env"), "K=other\n").expect("write");
        let preview = cache.read("preview--s");
        assert_eq!(preview.get("K"), Some("v"));
        assert_eq!(preview.get(PREVIEW_VAR), Some("1"));
        let live = cache.read("s");
        assert_eq!(live.get("K"), Some("v"));
        assert_eq!(live.get(PREVIEW_VAR), None);
    }
}
