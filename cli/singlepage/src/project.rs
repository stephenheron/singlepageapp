//! Project files in the working directory: `singlepage.json`, the local
//! credentials file, `.gitignore` edits, and token resolution.

use std::io::Write as _;
use std::path::Path;

use crate::dotenv::DotEnv;
use crate::js::{self, Js, Obj};
use crate::ui::die;

pub const CONFIG: &str = "singlepage.json";
pub const CREDS: &str = ".singlepage.credentials.json";
pub const ENV_FILE: &str = ".env";
pub const SCAFFOLD_DIRS: [&str; 3] = ["public", "server", "cron"];

/// `await Bun.file(path).text()`: `None` if unreadable; a UTF-8 BOM is dropped
/// and invalid UTF-8 becomes U+FFFD, as Bun decodes.
pub fn read_text(path: impl AsRef<Path>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// `await Bun.file(path).json()`: `None` if unreadable or not JSON.
pub fn read_json(path: impl AsRef<Path>) -> Option<Js> {
    Js::parse(&read_text(path)?)
}

/// `Bun.write(path, text)`; exits like an uncaught write error would.
pub fn write_file(path: impl AsRef<Path>, text: &str) {
    write_with_mode(path.as_ref(), text, None);
}

fn write_with_mode(path: &Path, text: &str, mode: Option<u32>) {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let res = opts
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = res {
        die(&format!("Cannot write {}: {e}", path.display()));
    }
}

/// The site config. `endpoint` has trailing slashes stripped.
#[derive(Debug, Clone)]
pub struct Config {
    pub endpoint: String,
    pub site: String,
    pub url: Option<String>,
}

/// Read `singlepage.json`, or exit with the Bun CLI's messages.
pub fn load_config() -> Config {
    let Some(cfg) = read_json(CONFIG) else {
        die(&format!(
            "No {CONFIG} found here. Run `singlepage init` first."
        ));
    };
    let field = |k: &str| cfg.get(k).filter(|v| v.truthy());
    let (Some(endpoint), Some(site)) = (field("endpoint"), field("site")) else {
        die(&format!(
            "{CONFIG} is missing \"endpoint\" or \"site\". Run `singlepage init`."
        ));
    };
    Config {
        endpoint: endpoint.to_js_string().trim_end_matches('/').to_string(),
        site: site.to_js_string(),
        url: field("url").map(Js::to_js_string),
    }
}

/// The credentials file as an object (`{}` when absent or unreadable).
pub fn load_creds() -> Obj {
    match read_json(CREDS) {
        Some(Js::Obj(o)) => o,
        _ => Obj::default(),
    }
}

/// Write the credentials file and make sure it is gitignored. A newly created
/// file is owner-only (0600); the Bun CLI created it with the default mode.
pub fn save_creds(creds: &Obj) {
    let text = Js::Obj(creds.clone()).pretty() + "\n";
    write_with_mode(Path::new(CREDS), &text, Some(0o600));
    ensure_gitignored(CREDS);
}

/// Append `entry` to ./.gitignore unless a line already matches it.
pub fn ensure_gitignored(entry: &str) {
    let contents = read_text(".gitignore").unwrap_or_default();
    if contents.split('\n').any(|l| js::trim(l) == entry) {
        return;
    }
    let prefix = if !contents.is_empty() && !contents.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    write_file(".gitignore", &format!("{contents}{prefix}{entry}\n"));
}

/// `creds[key] ?? process.env[var]`: the credentials file wins, the
/// environment (including Bun-style dotenv files) is the fallback.
fn resolve(creds: &Obj, key: &str, var: &str, env: &DotEnv) -> Option<Js> {
    match creds.get(key) {
        Some(Js::Null) | None => env.var(var).map(Js::Str),
        Some(v) => Some(v.clone()),
    }
}

/// The admin token, if one is configured and truthy.
pub fn admin_token(creds: &Obj, env: &DotEnv) -> Option<Js> {
    resolve(creds, "adminToken", "SINGLEPAGE_APP_TOKEN", env).filter(Js::truthy)
}

/// The deploy key, if one is configured and truthy.
pub fn deploy_key(creds: &Obj, env: &DotEnv) -> Option<Js> {
    resolve(creds, "deployKey", "SINGLEPAGE_DEPLOY_KEY", env).filter(Js::truthy)
}
