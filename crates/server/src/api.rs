//! Management API, `/api/*` (`handleApi` in `src/api.ts`). Host-agnostic.
//!
//! Auth: site creation, deletion and deploy-key rotation take the admin token
//! (`SINGLEPAGE_APP_TOKEN`); file writes take the target site's own deploy key
//! (the admin token cannot deploy). Both arrive as `Authorization: Bearer <t>`
//! and are compared in constant time; only the deploy key's SHA-256 is stored.
//!
//! Deliberate differences from the TS (everything else matches it):
//! - Upload/delete paths are validated before use instead of prefix-checked
//!   and then resolved: no `.`/`..`/empty segments (so no leading or trailing
//!   slash), no backslash or NUL, and the result must be under `public/`,
//!   `server/` or `cron/`, or be `singlepage.json` / `.env`. The TS accepts
//!   `public/../data/db.sqlite`, letting a deploy key overwrite the database.
//! - A path that is (or runs through) a directory/file conflict is a 400, not
//!   an unhandled 500.
//! - Uploads are written to a temp file in the target directory and renamed
//!   into place, so readers never see a partial file.
//! - Every `/api/sites/<name>/...` route checks that the decoded name is
//!   slug-shaped ([`sites::is_slug`]). Deletion and the domain routes already
//!   did (400 `invalid site name`, kept); deploy-key rotation and file
//!   transfer did not, so `POST /api/sites/..%2F<dir>/deploy-key` wrote a
//!   deploy-key hash into the database of a directory outside the site (and
//!   created `data/` there). Those now answer 404 `unknown site`, since no
//!   such site can exist.
//! - A malformed `%` escape in a path segment is a 400, not an unhandled
//!   `URIError` 500.

use std::io;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

use crate::domains::{self, DomainError};
use crate::http::{self, Res};
use crate::js;
use crate::kv::{self, KvError, Storage};
use crate::kv_route::{blocking, read_body_capped};
use crate::sites;
use crate::state::AppState;
use crate::static_files::decode_text;

/// A matched API route. Path captures are still percent-encoded, exactly as
/// the TS regexes see them (`decodeURIComponent` happens in each handler).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiRoute {
    /// `POST /api/sites`
    CreateSite,
    /// `DELETE /api/sites/<name>`
    DeleteSite { name: String },
    /// `/api/sites/<name>/domains[/<domain>][/verify]`, any method (405s are
    /// the handler's job).
    Domains {
        name: String,
        domain: Option<String>,
        verify: bool,
    },
    /// `POST /api/sites/<name>/deploy-key`
    RotateDeployKey { name: String },
    /// `PUT|DELETE /api/sites/<name>/files`
    Files { name: String },
}

/// Match in the TS order; `None` is `404 {"error":"not found"}`.
pub fn match_route(method: &Method, pathname: &str) -> Option<ApiRoute> {
    if method == Method::POST && pathname == "/api/sites" {
        return Some(ApiRoute::CreateSite);
    }
    let rest = pathname.strip_prefix("/api/sites/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    // `[^/]+`: every captured segment is non-empty.
    if segs.iter().any(|s| s.is_empty()) {
        return None;
    }
    let name = segs[0].to_owned();
    match segs[1..] {
        [] if method == Method::DELETE => Some(ApiRoute::DeleteSite { name }),
        ["domains"] => Some(ApiRoute::Domains {
            name,
            domain: None,
            verify: false,
        }),
        ["domains", d] => Some(ApiRoute::Domains {
            name,
            domain: Some(d.to_owned()),
            verify: false,
        }),
        ["domains", d, "verify"] => Some(ApiRoute::Domains {
            name,
            domain: Some(d.to_owned()),
            verify: true,
        }),
        ["deploy-key"] if method == Method::POST => Some(ApiRoute::RotateDeployKey { name }),
        ["files"] if method == Method::PUT || method == Method::DELETE => {
            Some(ApiRoute::Files { name })
        }
        _ => None,
    }
}

pub async fn handle_api(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
) -> Res {
    match match_route(method, url.path()) {
        None => error(StatusCode::NOT_FOUND, "not found"),
        Some(ApiRoute::CreateSite) => create_site(state, headers, body).await,
        Some(ApiRoute::DeleteSite { name }) => delete_site(state, headers, &name).await,
        Some(ApiRoute::RotateDeployKey { name }) => rotate_key(state, headers, &name).await,
        Some(ApiRoute::Files { name }) => files(state, method, url, headers, body, &name).await,
        Some(ApiRoute::Domains {
            name,
            domain,
            verify,
        }) => {
            handle_domains(
                state,
                method,
                headers,
                body,
                &name,
                domain.as_deref(),
                verify,
            )
            .await
        }
    }
}

/// `decodeURIComponent` of a path segment, or a 400 (deliberate fix: the TS
/// throws, a 500).
fn decode_segment(raw: &str) -> Result<String, Box<Res>> {
    js::decode_uri_component(raw).map_err(|_| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "malformed percent-encoding in path",
        ))
    })
}

// --- responses ---------------------------------------------------------------

fn error(status: StatusCode, message: &str) -> Res {
    #[derive(Serialize)]
    struct E<'a> {
        error: &'a str,
    }
    respond(status, &E { error: message })
}

fn respond(status: StatusCode, body: &impl Serialize) -> Res {
    match serde_json::to_string(body) {
        Ok(s) => http::json(status, s),
        Err(e) => http::internal_error(&e),
    }
}

fn unauthorized() -> Res {
    error(StatusCode::UNAUTHORIZED, "unauthorized")
}

fn unknown_site() -> Res {
    error(StatusCode::NOT_FOUND, "unknown site")
}

fn storage_error(e: &KvError) -> Res {
    http::internal_error(&format!("api: {e}"))
}

// --- auth --------------------------------------------------------------------

/// `bearer(req)`: the token after a case-sensitive `Bearer ` ("" otherwise).
/// Header bytes are taken as Latin-1, as the Fetch `Headers` object exposes them.
fn bearer(headers: &HeaderMap) -> String {
    // `Headers.get` joins repeated headers with ", ".
    let joined = headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .map(|v| {
            v.as_bytes()
                .iter()
                .map(|&b| char::from(b))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(", ");
    joined
        .strip_prefix("Bearer ")
        .map(str::to_owned)
        .unwrap_or_default()
}

/// `secretEquals`: constant-time over the UTF-8 bytes (false on length mismatch).
pub fn secret_equals(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn is_admin(state: &AppState, headers: &HeaderMap) -> bool {
    secret_equals(&bearer(headers), &state.config().app_token)
}

/// `hashKey`: hex SHA-256, what is stored instead of the key.
pub fn hash_key(raw: &str) -> String {
    Sha256::digest(raw.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `generateDeployKey`: `sp_` + 32 random bytes, base64url without padding.
pub fn generate_deploy_key() -> Result<String, KvError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| KvError::Io(io::Error::other(e.to_string())))?;
    Ok(format!(
        "sp_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    ))
}

/// `setSiteDeployKey`: issue a key, store only its hash, return the raw key.
fn set_site_deploy_key(storage: &Storage, site: &str) -> Result<String, KvError> {
    let raw = generate_deploy_key()?;
    storage.meta_set(site, kv::DEPLOY_KEY_META, &hash_key(&raw))?;
    Ok(raw)
}

/// `verifyDeployKey`: a site with no stored hash accepts no key.
fn verify_deploy_key(storage: &Storage, site: &str, token: &str) -> Result<bool, KvError> {
    Ok(match storage.meta_get(site, kv::DEPLOY_KEY_META)? {
        Some(stored) if !stored.is_empty() => secret_equals(&hash_key(token), &stored),
        _ => false,
    })
}

// --- site creation / deletion --------------------------------------------------

/// `slugify`: lowercase, trim, runs of anything outside `[a-z0-9-]` to one
/// `-`, collapse repeated `-`, strip leading/trailing `-`.
pub fn slugify(input: &str) -> String {
    let lower = input.to_lowercase();
    let mut out = String::new();
    let mut last_dash = false;
    for c in js::trim(&lower).chars() {
        let keep = c.is_ascii_lowercase() || c.is_ascii_digit();
        if keep {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            // Both `[^a-z0-9-]+` and literal `-` runs end up as a single `-`.
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Serialises site creation and deletion, so two concurrent creates can't pick
/// the same free name and a create can't interleave with a delete of that name.
fn lifecycle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// `uniqueSiteName`: `base`, else `base-1`, `base-2`, ... among the
/// directories in the sites dir (a stray file of that name doesn't count).
fn unique_site_name(sites_dir: &Path, base: &str) -> String {
    let existing: std::collections::HashSet<String> = std::fs::read_dir(sites_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    if !existing.contains(base) {
        return base.to_owned();
    }
    let mut n = 1u64;
    while existing.contains(&format!("{base}-{n}")) {
        n += 1;
    }
    format!("{base}-{n}")
}

pub fn starter_html(name: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>{name}</title>
  </head>
  <body>
    <h1>{name}</h1>
    <p>New site created by <code>singlepage init</code>.</p>
  </body>
</html>
"#
    )
}

/// The whole request body (Bun's global cap applies to chunked bodies when
/// read), or Bun's bare 413.
async fn read_body(state: &AppState, body: Body) -> Result<axum::body::Bytes, Box<Res>> {
    let cap = state.config().max_body_bytes;
    match read_body_capped(body, cap, cap).await {
        Ok(Some(b)) => Ok(b),
        Ok(None) => Err(Box::new(http::reject_and_close(
            StatusCode::PAYLOAD_TOO_LARGE,
        ))),
        Err(e) => Err(Box::new(http::internal_error(&format!(
            "reading request body: {e}"
        )))),
    }
}

async fn create_site(state: &AppState, headers: &HeaderMap, body: Body) -> Res {
    if !is_admin(state, headers) {
        return unauthorized();
    }
    let bytes = match read_body(state, body).await {
        Ok(b) => b,
        Err(res) => return *res,
    };
    // `await req.json()`; then `String(body?.name ?? "")`.
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&decode_text(&bytes)) else {
        return error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let raw_name = match parsed.get("name") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(v) if parsed.is_object() => js::json_to_string(v),
        Some(_) => String::new(),
    };
    let base = slugify(&raw_name);
    if base.is_empty() {
        return error(StatusCode::BAD_REQUEST, "a valid 'name' is required");
    }

    let st = state.clone();
    let created = blocking(move || {
        let _guard = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
        let name = unique_site_name(&st.config().sites_dir, &base);
        let index = st.site_dir(&name).join("public").join("index.html");
        write_atomic(&index, starter_html(&name).as_bytes())?;
        st.storage().ensure_db(&name)?;
        let key = set_site_deploy_key(st.storage(), &name)?;
        Ok((name, key))
    })
    .await;
    let (name, deploy_key) = match created {
        Ok(v) => v,
        Err(e) => return storage_error(&e),
    };

    // The public URL from the origin the client reached (never the listen port).
    let (scheme, authority) = state.config().request_origin(headers);
    #[derive(Serialize)]
    struct Created {
        name: String,
        url: String,
        #[serde(rename = "deployKey")]
        deploy_key: String,
    }
    let url = format!("{scheme}://{name}.{authority}/");
    respond(
        StatusCode::CREATED,
        &Created {
            name,
            url,
            deploy_key,
        },
    )
}

async fn delete_site(state: &AppState, headers: &HeaderMap, raw_name: &str) -> Res {
    if !is_admin(state, headers) {
        return unauthorized();
    }
    let name = match decode_segment(raw_name) {
        Ok(n) => n,
        Err(res) => return *res,
    };
    // Real sites are slug-shaped; this keeps `..` and friends from the rm below.
    if !sites::is_slug(&name) {
        return error(StatusCode::BAD_REQUEST, "invalid site name");
    }
    if !state.site_dir(&name).exists() {
        return unknown_site();
    }

    let st = state.clone();
    let n = name.clone();
    let removed = blocking(move || {
        let _guard = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
        st.hook_cron_stop(&n);
        st.hook_sandbox_invalidate_site(&n);
        st.hook_close_site_sockets(&n);
        st.hook_domains_forget_site(&n);
        st.storage().close_db(&n);
        let dir = st.site_dir(&n);
        let res = match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        // A request that reopened the database while the files were going
        // away holds an unlinked file; forget it so a recreated site is fresh.
        // (Opening never recreates the site directory, so nothing reappears.)
        st.storage().close_db(&n);
        res.map_err(KvError::Io)
    })
    .await;
    if let Err(e) = removed {
        return storage_error(&e);
    }

    #[derive(Serialize)]
    struct Deleted {
        ok: bool,
        name: String,
        deleted: bool,
    }
    respond(
        StatusCode::OK,
        &Deleted {
            ok: true,
            name,
            deleted: true,
        },
    )
}

async fn rotate_key(state: &AppState, headers: &HeaderMap, raw_name: &str) -> Res {
    if !is_admin(state, headers) {
        return unauthorized();
    }
    // Deliberate fix: the TS doesn't slug-check this name, so `..%2Fx`
    // rotated a "key" for a directory outside the sites dir.
    let name = match decode_segment(raw_name) {
        Ok(n) => n,
        Err(res) => return *res,
    };
    if !sites::is_slug(&name) || !state.site_dir(&name).exists() {
        return unknown_site();
    }
    let st = state.clone();
    let n = name.clone();
    let deploy_key = match blocking(move || set_site_deploy_key(st.storage(), &n)).await {
        Ok(k) => k,
        Err(e) => return storage_error(&e),
    };
    #[derive(Serialize)]
    struct Rotated {
        name: String,
        #[serde(rename = "deployKey")]
        deploy_key: String,
    }
    respond(StatusCode::OK, &Rotated { name, deploy_key })
}

// --- custom domains --------------------------------------------------------------

fn domain_error(e: &DomainError) -> Res {
    match e {
        DomainError::Api(status, msg) => error(*status, msg),
        DomainError::Storage(e) => storage_error(e),
    }
}

/// `await req.json()`: the parsed body, or `400 invalid JSON body`.
async fn json_body(state: &AppState, body: Body) -> Result<serde_json::Value, Box<Res>> {
    let bytes = read_body(state, body).await?;
    serde_json::from_str(&decode_text(&bytes))
        .map_err(|_| Box::new(error(StatusCode::BAD_REQUEST, "invalid JSON body")))
}

/// `body?.<field>` of a parsed JSON body (`undefined` unless it's an object).
fn field<'a>(body: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    body.as_object().and_then(|o| o.get(name))
}

/// `handleDomains` (admin token):
///
/// ```text
/// GET    /api/sites/<name>/domains                  -> { domains }
/// POST   /api/sites/<name>/domains { domain, primary? }
///                                                   -> 201 { domain, check }  (checks DNS once)
/// POST   /api/sites/<name>/domains/<domain>/verify  -> { domain, check }
/// PATCH  /api/sites/<name>/domains/<domain> { primary: boolean } -> { domains }
/// DELETE /api/sites/<name>/domains/<domain>         -> { ok, domain, deleted }
/// ```
async fn handle_domains(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
    raw_domain: Option<&str>,
    verify: bool,
) -> Res {
    if !is_admin(state, headers) {
        return unauthorized();
    }
    let name = match decode_segment(raw_name) {
        Ok(n) => n,
        Err(res) => return *res,
    };
    if !sites::is_slug(&name) {
        return error(StatusCode::BAD_REQUEST, "invalid site name");
    }
    if !state.site_dir(&name).exists() {
        return unknown_site();
    }
    let base = &state.config().base_domain;
    let domain = match raw_domain {
        None => None,
        Some(raw) => {
            let decoded = match decode_segment(raw) {
                Ok(d) => d,
                Err(res) => return *res,
            };
            match domains::normalize_domain(&decoded, base) {
                Ok(d) => Some(d),
                Err(msg) => return error(StatusCode::BAD_REQUEST, &msg),
            }
        }
    };

    #[derive(Serialize)]
    struct Checked {
        domain: domains::DomainRecord,
        check: domains::CheckResult,
    }
    #[derive(Serialize)]
    struct List {
        domains: Vec<domains::DomainRecord>,
    }
    let list = |domains| respond(StatusCode::OK, &List { domains });

    // The collection: list + add.
    let Some(domain) = domain else {
        if verify {
            return error(StatusCode::NOT_FOUND, "not found");
        }
        if method == Method::GET {
            return match domains::list_domains(state, &name).await {
                Ok(d) => list(d),
                Err(e) => domain_error(&e),
            };
        }
        if method != Method::POST {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        }
        let parsed = match json_body(state, body).await {
            Ok(v) => v,
            Err(res) => return *res,
        };
        // `normalizeDomain(body?.domain)`: `String(input ?? "")`.
        let input = match field(&parsed, "domain") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(v) => js::json_to_string(v),
        };
        let domain = match domains::normalize_domain(&input, base) {
            Ok(d) => d,
            Err(msg) => return error(StatusCode::BAD_REQUEST, &msg),
        };
        let primary = field(&parsed, "primary").and_then(serde_json::Value::as_bool);
        if let Err(e) = domains::add_domain(state, &name, &domain, primary).await {
            return domain_error(&e);
        }
        // Try activating straight away: if DNS was set up first, it's live now.
        return match domains::verify_domain(state, &name, &domain).await {
            Ok((domain, check)) => respond(StatusCode::CREATED, &Checked { domain, check }),
            Err(e) => domain_error(&e),
        };
    };

    // One domain: verify / set primary / remove.
    if verify {
        if method != Method::POST {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        }
        return match domains::verify_domain(state, &name, &domain).await {
            Ok((domain, check)) => respond(StatusCode::OK, &Checked { domain, check }),
            Err(e) => domain_error(&e),
        };
    }
    match *method {
        Method::PATCH => {
            let parsed = match json_body(state, body).await {
                Ok(v) => v,
                Err(res) => return *res,
            };
            let Some(primary) = field(&parsed, "primary").and_then(serde_json::Value::as_bool)
            else {
                return error(StatusCode::BAD_REQUEST, "'primary' (boolean) is required");
            };
            let records = match domains::list_domains(state, &name).await {
                Ok(r) => r,
                Err(e) => return domain_error(&e),
            };
            let Some(current) = records.iter().find(|r| r.domain == domain) else {
                return error(
                    StatusCode::NOT_FOUND,
                    &format!("{domain} is not attached to this site"),
                );
            };
            // primary:false only clears it if this domain holds it; otherwise a no-op.
            let target = if primary {
                Some(Some(domain.clone()))
            } else if current.primary {
                Some(None)
            } else {
                None
            };
            match target {
                None => list(records),
                Some(t) => match domains::set_primary(state, &name, t).await {
                    Ok(d) => list(d),
                    Err(e) => domain_error(&e),
                },
            }
        }
        Method::DELETE => match domains::remove_domain(state, &name, &domain).await {
            Ok(true) => {
                #[derive(Serialize)]
                struct Removed<'a> {
                    ok: bool,
                    domain: &'a str,
                    deleted: bool,
                }
                respond(
                    StatusCode::OK,
                    &Removed {
                        ok: true,
                        domain: &domain,
                        deleted: true,
                    },
                )
            }
            Ok(false) => error(
                StatusCode::NOT_FOUND,
                &format!("{domain} is not attached to this site"),
            ),
            Err(e) => domain_error(&e),
        },
        _ => error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

// --- files ---------------------------------------------------------------------

/// Top-level directories the upload API may write below.
const WRITABLE_ROOTS: [&str; 3] = ["public", "server", "cron"];
/// Exact site-root files it may write. `.env` holds the site's secrets
/// (outside `public/`, so never served; `ctx.env` for server code);
/// `singlepage.json` carries the cron config.
const WRITABLE_FILES: [&str; 2] = ["singlepage.json", ".env"];

/// The upload allow-list, applied to an already-normal path: `Some(rel)` if
/// `rel` may be written. Rejects any `.`, `..` or empty segment (which covers
/// leading, trailing and doubled slashes), backslashes and NULs, so what is
/// checked is exactly what is written.
pub fn allowed_upload_path(rel: &str) -> Option<&str> {
    if rel.contains(['\\', '\0']) {
        return None;
    }
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return None;
    }
    let ok = match segs.as_slice() {
        [file] => WRITABLE_FILES.contains(file),
        [root, _, ..] => WRITABLE_ROOTS.contains(root),
        [] => false,
    };
    ok.then_some(rel)
}

/// Why a filesystem operation on an allowed path failed.
enum FileError {
    /// The target, or a would-be parent directory, is the wrong kind of entry.
    Conflict(&'static str),
    Other(io::Error),
}

impl From<io::Error> for FileError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::IsADirectory | io::ErrorKind::DirectoryNotEmpty => {
                FileError::Conflict("path is a directory")
            }
            io::ErrorKind::NotADirectory | io::ErrorKind::AlreadyExists => {
                FileError::Conflict("path conflicts with an existing file")
            }
            _ => FileError::Other(e),
        }
    }
}

/// Write `bytes` to `path` via a temp file in the same directory + rename, so
/// a reader sees the old file or the new one, never a partial write.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    if path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "target is a directory",
        ));
    }
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(|e| io::Error::other(e.to_string()))?;
    let suffix: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{file_name}.{suffix}.sp-upload"));
    let written = (|| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn put_file(site_dir: &Path, rel: &str, bytes: &[u8]) -> Result<(), FileError> {
    // A component on the way that exists as a file: say so rather than
    // relying on what mkdir reports.
    let mut p = site_dir.to_path_buf();
    let segs: Vec<&str> = rel.split('/').collect();
    for seg in &segs[..segs.len().saturating_sub(1)] {
        p.push(seg);
        if p.exists() && !p.is_dir() {
            return Err(FileError::Conflict("path conflicts with an existing file"));
        }
    }
    write_atomic(&site_dir.join(rel), bytes)?;
    Ok(())
}

fn delete_file(site_dir: &Path, rel: &str) -> Result<(), FileError> {
    let path = site_dir.join(rel);
    if path.is_dir() {
        return Err(FileError::Conflict("path is a directory"));
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        // `rm(abs, { force: true })`: a missing file (or missing parent) is fine.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// After a write or delete: live reload for public files, sandbox / cron
/// refresh for code and config (`notifyReloadForPath` + `onSourceChange`).
fn after_change(state: &AppState, site: &str, rel: &str) {
    if let Some(public) = rel.strip_prefix("public/") {
        state.hook_reload(site, &format!("/{public}"));
    }
    if rel == "singlepage.json" {
        state.hook_cron_reschedule(site);
    } else if rel.starts_with("server/") || rel.starts_with("cron/") {
        state.hook_sandbox_invalidate(site, rel);
    }
}

async fn files(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
) -> Res {
    let name = match decode_segment(raw_name) {
        Ok(n) => n,
        Err(res) => return *res,
    };
    // Existence before the key check: checking the key opens the database,
    // which must not happen for a deleted site (or a path outside the sites
    // dir: deliberate fix, the TS doesn't slug-check this name).
    if !sites::is_slug(&name) || !state.site_dir(&name).exists() {
        return unknown_site();
    }
    let token = bearer(headers);
    let authorized = {
        let (storage, n) = (state.storage().clone(), name.clone());
        blocking(move || verify_deploy_key(&storage, &n, &token)).await
    };
    match authorized {
        Ok(true) => {}
        Ok(false) => return unauthorized(),
        Err(e) => return storage_error(&e),
    }

    // `url.searchParams.get("path") ?? ""`.
    let relpath = url
        .query_pairs()
        .find(|(k, _)| k == "path")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    if relpath.is_empty() {
        return error(StatusCode::BAD_REQUEST, "'path' query param is required");
    }
    if allowed_upload_path(&relpath).is_none() {
        return error(StatusCode::BAD_REQUEST, "path not allowed");
    }

    let is_put = method == Method::PUT;
    let bytes = if is_put {
        match read_body(state, body).await {
            Ok(b) => Some(b),
            Err(res) => return *res,
        }
    } else {
        None
    };

    let st = state.clone();
    let (n, rel) = (name.clone(), relpath.clone());
    let done = tokio::task::spawn_blocking(move || {
        let dir = st.site_dir(&n);
        match &bytes {
            Some(b) => put_file(&dir, &rel, b)?,
            None => delete_file(&dir, &rel)?,
        }
        st.storage()
            .meta_set(&n, kv::DEPLOYED_AT_META, &kv::now_ms().to_string())
            .map_err(|e| FileError::Other(io::Error::other(e.to_string())))?;
        after_change(&st, &n, &rel);
        Ok::<(), FileError>(())
    })
    .await;
    match done {
        Ok(Ok(())) => {}
        Ok(Err(FileError::Conflict(msg))) => return error(StatusCode::BAD_REQUEST, msg),
        Ok(Err(FileError::Other(e))) => return http::internal_error(&format!("files: {e}")),
        Err(e) => return http::internal_error(&format!("files: {e}")),
    }

    #[derive(Serialize)]
    struct Written<'a> {
        ok: bool,
        path: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        deleted: Option<bool>,
    }
    respond(
        StatusCode::OK,
        &Written {
            ok: true,
            path: &relpath,
            deleted: (!is_put).then_some(true),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes() {
        let m = |method: Method, p: &str| match_route(&method, p);
        let name = || "demo".to_owned();
        assert_eq!(m(Method::POST, "/api/sites"), Some(ApiRoute::CreateSite));
        assert_eq!(m(Method::GET, "/api/sites"), None);
        assert_eq!(m(Method::POST, "/api/sites/"), None);
        assert_eq!(
            m(Method::DELETE, "/api/sites/demo"),
            Some(ApiRoute::DeleteSite { name: name() })
        );
        assert_eq!(m(Method::GET, "/api/sites/demo"), None);
        assert_eq!(
            m(Method::GET, "/api/sites/demo/domains"),
            Some(ApiRoute::Domains {
                name: name(),
                domain: None,
                verify: false
            })
        );
        // The TS regex's greedy `(?:/([^/]+))?` takes `verify` as the domain.
        assert_eq!(
            m(Method::POST, "/api/sites/demo/domains/verify"),
            Some(ApiRoute::Domains {
                name: name(),
                domain: Some("verify".into()),
                verify: false
            })
        );
        assert_eq!(
            m(Method::POST, "/api/sites/demo/domains/a.example/verify"),
            Some(ApiRoute::Domains {
                name: name(),
                domain: Some("a.example".into()),
                verify: true
            })
        );
        assert_eq!(m(Method::GET, "/api/sites/demo/domains/a/b/c"), None);
        assert_eq!(
            m(Method::POST, "/api/sites/demo/deploy-key"),
            Some(ApiRoute::RotateDeployKey { name: name() })
        );
        assert_eq!(m(Method::GET, "/api/sites/demo/deploy-key"), None);
        assert_eq!(
            m(Method::PUT, "/api/sites/demo/files"),
            Some(ApiRoute::Files { name: name() })
        );
        assert_eq!(m(Method::POST, "/api/sites/demo/files"), None);
        assert_eq!(m(Method::GET, "/api/nope"), None);
        assert_eq!(m(Method::DELETE, "/api/sites//files"), None);
    }

    #[test]
    fn slugs() {
        // Each pair measured against the Bun server's POST /api/sites.
        for (input, slug) in [
            ("My Cool Site!", "my-cool-site"),
            ("  --Hello__World--  ", "hello-world"),
            ("  Café__Ünïcode--Site  ", "caf-n-code-site"),
            ("123", "123"),
            ("a.b/c", "a-b-c"),
            ("1e+21", "1e-21"),
            ("1,2,,[object Object]", "1-2-object-object"),
            ("\u{212A}-kelvin", "k-kelvin"),
            ("\u{130}x", "i-x"),
            ("!!!", ""),
            ("---", ""),
            ("", ""),
        ] {
            assert_eq!(slugify(input), slug, "{input:?}");
        }
    }

    #[test]
    fn upload_paths() {
        for ok in [
            "public/a/b/c.bin",
            "server/fn.js",
            "cron/job.js",
            "singlepage.json",
            ".env",
            "public/.well-known/x",
            "public/..x",
            "public/a..b",
        ] {
            assert_eq!(allowed_upload_path(ok), Some(ok), "{ok}");
        }
        for bad in [
            "data/db.sqlite",
            "index.html",
            "publicx/a.txt",
            "public",
            "server",
            "public/",
            "public//a",
            "/public/a",
            "./public/a",
            "public/./a",
            "public/../data/x",
            "public/../server/x.js",
            "public/a/..",
            "../other/public/x",
            "server/../../../etc/x",
            ".env.local",
            "singlepage.json/x",
            "Public/a.txt",
            "public\\..\\data",
            "public/a\0b",
            "",
        ] {
            assert_eq!(allowed_upload_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn keys_and_secrets() {
        let k = generate_deploy_key().expect("key");
        assert!(k.starts_with("sp_"));
        assert_eq!(k.len(), 3 + 43);
        assert!(
            k[3..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(k, generate_deploy_key().expect("key"));
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(secret_equals("same", "same"));
        assert!(!secret_equals("same", "Same"));
        assert!(!secret_equals("same", "same!"));
        assert!(!secret_equals("", "x"));
        assert!(secret_equals("", ""));

        let mut h = HeaderMap::new();
        assert_eq!(bearer(&h), "");
        h.insert(header::AUTHORIZATION, "Bearer tok".parse().expect("hv"));
        assert_eq!(bearer(&h), "tok");
        h.insert(header::AUTHORIZATION, "bearer tok".parse().expect("hv"));
        assert_eq!(bearer(&h), "");
        h.insert(header::AUTHORIZATION, "tok".parse().expect("hv"));
        assert_eq!(bearer(&h), "");
    }

    #[test]
    fn atomic_writes_and_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let site = dir.path();
        put_file(site, "public/a/b.txt", b"one").ok().expect("put");
        put_file(site, "public/a/b.txt", b"two")
            .ok()
            .expect("overwrite");
        assert_eq!(
            std::fs::read(site.join("public/a/b.txt")).expect("read"),
            b"two"
        );
        // No temp files left behind.
        let names: Vec<_> = std::fs::read_dir(site.join("public/a"))
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("b.txt")]);
        assert!(matches!(
            put_file(site, "public/a", b"x"),
            Err(FileError::Conflict("path is a directory"))
        ));
        assert!(matches!(
            put_file(site, "public/a/b.txt/c", b"x"),
            Err(FileError::Conflict("path conflicts with an existing file"))
        ));
        assert!(matches!(
            delete_file(site, "public/a"),
            Err(FileError::Conflict("path is a directory"))
        ));
        assert!(delete_file(site, "public/a/b.txt/c").is_ok());
        assert!(delete_file(site, "public/never").is_ok());
        assert!(delete_file(site, "public/a/b.txt").is_ok());
        assert!(!site.join("public/a/b.txt").exists());
    }
}
