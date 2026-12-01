//! Management API, `/api/*`. Host-agnostic.
//!
//! Auth: site creation, deletion and deploy-key rotation take the admin token
//! (`SINGLEPAGE_APP_TOKEN`); file writes take the target site's own deploy key
//! (the admin token cannot deploy). Both arrive as `Authorization: Bearer <t>`
//! and are compared in constant time; only the deploy key's SHA-256 is stored.
//!
//! Paths and names:
//! - Upload/delete paths are validated before use: no `.`/`..`/empty segments
//!   (so no leading or trailing slash), no backslash or NUL, and the result
//!   must be under `public/`, `server/` or `cron/`, or be `singlepage.json` /
//!   `.env`. A path that is (or runs through) a directory/file conflict is a 400.
//! - Uploads are written to a temp file in the target directory and renamed
//!   into place, so readers never see a partial file.
//! - Every `/api/sites/<name>/...` route checks that the decoded name is
//!   a site name ([`sites::is_site_name`]; never a preview key): deletion and the domain routes answer
//!   400 `invalid site name`, deploy-key rotation and file transfer 404
//!   `unknown site` (no such site can exist).
//! - A malformed `%` escape in a path segment is a 400.
//!
//! Errors are `{"error":"<message>"}` ([`http::error`]).
//!
//! Versioning: clients send `Singlepage-Api: <n>` ([`API_VERSION_HEADER`]) and
//! every API response carries the server's [`API_VERSION`] in the same
//! header. A request below [`MIN_CLIENT_API_VERSION`] is refused with 400
//! `this CLI is too old for this server`; one without the header counts as
//! version 1 (the CLIs from before the header).

use std::io;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

use crate::access::{self, Mode};
use crate::domains::{self, DomainError};
use crate::http::{self, Res};
use crate::kv_route::{blocking, read_body_capped};
use crate::releases;
use crate::routes;
use crate::sites;
use crate::state::AppState;
use crate::static_files::decode_text;
use crate::stats::{self, By};
use crate::storage::migrations::{self, MigrateError, Migration};
use crate::storage::{self, Storage, StorageError};
use singlepage_sandbox::{RunOptions, RunResult};

/// The request and response header carrying an API version.
pub const API_VERSION_HEADER: &str = "singlepage-api";

/// The management API's contract version. Bump it (and the CLI's copy, in
/// `cli/singlepage/src/http.rs`) when a change means a CLI built for one
/// version misbehaves against the other: a route or body changes shape, a
/// request changes meaning, or the sandbox host calls the CLI's bundled
/// shims use change.
pub const API_VERSION: u32 = 2;

/// The oldest client version this server serves. Raise it to
/// [`API_VERSION`] when older CLIs would do the wrong thing rather than
/// merely lack a feature.
pub const MIN_CLIENT_API_VERSION: u32 = 1;

/// The client's API version from its request header: absent is 1.
fn client_api_version(headers: &HeaderMap) -> Result<u32, ()> {
    match headers.get(API_VERSION_HEADER) {
        None => Ok(1),
        Some(v) => v
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .ok_or(()),
    }
}

/// A matched API route. Path captures are still percent-encoded (each
/// handler decodes its own).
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
    /// `DELETE /api/sites/<name>/preview`, `POST …/preview/reset`,
    /// `POST …/preview/link`
    Preview { name: String, action: PreviewAction },
    /// `POST …/promote`, `POST …/rollback`, `GET|POST …/releases`,
    /// `GET …/releases/<id>`
    Releases { name: String, action: ReleaseAction },
    /// `GET /api/sites/<name>/stats`
    Stats { name: String },
    /// `GET /api/sites/<name>/logs?slot=&after=&limit=`
    Logs { name: String },
    /// `POST /api/sites/<name>/eval?slot=`
    Eval { name: String },
    /// `GET /api/sites/<name>/access`, `POST …/access/link`
    Access { name: String, link: bool },
    /// `GET|POST /api/sites/<name>/migrations?slot=`
    Migrations { name: String },
    /// `GET …/objects`, `GET …/objects/usage`,
    /// `PUT|GET|HEAD|PATCH|DELETE …/objects/object` (`crate::objects_api`)
    Objects { name: String, action: ObjectsAction },
}

/// What a [`ApiRoute::Objects`] request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectsAction {
    List,
    Usage,
    /// One object, by `?key=`; the method says what to do with it.
    Object,
}

impl ApiRoute {
    /// Whether the request body is exempt from the global body cap: an
    /// object upload, whose handler enforces the per-object cap itself.
    pub fn uncapped_body(&self, method: &Method) -> bool {
        *method == Method::PUT
            && matches!(
                self,
                ApiRoute::Objects {
                    action: ObjectsAction::Object,
                    ..
                }
            )
    }
}

/// What a [`ApiRoute::Releases`] request does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAction {
    Promote,
    Rollback,
    List,
    Snapshot,
    /// One release; the id is still percent-encoded.
    Get(String),
}

/// What a [`ApiRoute::Preview`] request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewAction {
    Delete,
    Reset,
    Link,
}

/// The route for a method and path; `None` is `404 {"error":"not found"}`.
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
        ["preview"] if method == Method::DELETE => Some(ApiRoute::Preview {
            name,
            action: PreviewAction::Delete,
        }),
        ["preview", "reset"] if method == Method::POST => Some(ApiRoute::Preview {
            name,
            action: PreviewAction::Reset,
        }),
        ["preview", "link"] if method == Method::POST => Some(ApiRoute::Preview {
            name,
            action: PreviewAction::Link,
        }),
        ["promote"] if method == Method::POST => Some(ApiRoute::Releases {
            name,
            action: ReleaseAction::Promote,
        }),
        ["rollback"] if method == Method::POST => Some(ApiRoute::Releases {
            name,
            action: ReleaseAction::Rollback,
        }),
        ["releases"] if method == Method::GET => Some(ApiRoute::Releases {
            name,
            action: ReleaseAction::List,
        }),
        ["releases"] if method == Method::POST => Some(ApiRoute::Releases {
            name,
            action: ReleaseAction::Snapshot,
        }),
        ["releases", id] if method == Method::GET => Some(ApiRoute::Releases {
            name,
            action: ReleaseAction::Get((*id).to_owned()),
        }),
        ["stats"] if method == Method::GET => Some(ApiRoute::Stats { name }),
        ["logs"] if method == Method::GET => Some(ApiRoute::Logs { name }),
        ["eval"] if method == Method::POST => Some(ApiRoute::Eval { name }),
        ["access"] if method == Method::GET => Some(ApiRoute::Access { name, link: false }),
        ["access", "link"] if method == Method::POST => Some(ApiRoute::Access { name, link: true }),
        ["migrations"] if method == Method::GET || method == Method::POST => {
            Some(ApiRoute::Migrations { name })
        }
        ["objects"] if method == Method::GET => Some(ApiRoute::Objects {
            name,
            action: ObjectsAction::List,
        }),
        ["objects", "usage"] if method == Method::GET => Some(ApiRoute::Objects {
            name,
            action: ObjectsAction::Usage,
        }),
        ["objects", "object"]
            if [
                Method::PUT,
                Method::GET,
                Method::HEAD,
                Method::PATCH,
                Method::DELETE,
            ]
            .contains(method) =>
        {
            Some(ApiRoute::Objects {
                name,
                action: ObjectsAction::Object,
            })
        }
        _ => None,
    }
}

pub async fn handle_api(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    https: bool,
    body: Body,
) -> Res {
    let mut res = match client_api_version(headers) {
        Err(()) => error(
            StatusCode::BAD_REQUEST,
            "invalid singlepage-api header: expected a version number",
        ),
        Ok(v) if v < MIN_CLIENT_API_VERSION => error(
            StatusCode::BAD_REQUEST,
            "this CLI is too old for this server",
        ),
        Ok(_) => route_api(state, method, url, headers, https, body).await,
    };
    res.headers_mut()
        .insert(API_VERSION_HEADER, header::HeaderValue::from(API_VERSION));
    res
}

async fn route_api(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    https: bool,
    body: Body,
) -> Res {
    match match_route(method, url.path()) {
        None => error(StatusCode::NOT_FOUND, "not found"),
        Some(ApiRoute::CreateSite) => create_site(state, headers, https, body).await,
        Some(ApiRoute::DeleteSite { name }) => delete_site(state, headers, &name).await,
        Some(ApiRoute::RotateDeployKey { name }) => rotate_key(state, headers, &name).await,
        Some(ApiRoute::Files { name }) => files(state, method, url, headers, body, &name).await,
        Some(ApiRoute::Preview { name, action }) => {
            preview_route(state, headers, https, body, &name, action).await
        }
        Some(ApiRoute::Releases { name, action }) => {
            release_route(state, headers, body, &name, action).await
        }
        Some(ApiRoute::Stats { name }) => stats_route(state, url, headers, &name).await,
        Some(ApiRoute::Logs { name }) => logs_route(state, url, headers, &name).await,
        Some(ApiRoute::Eval { name }) => eval_route(state, url, headers, body, &name).await,
        Some(ApiRoute::Migrations { name }) => {
            migrations_route(state, method, url, headers, &name).await
        }
        Some(ApiRoute::Objects { name, action }) => {
            crate::objects_api::objects_route(state, method, url, headers, body, &name, action)
                .await
        }
        Some(ApiRoute::Access { name, link }) => {
            access_route(state, headers, https, body, &name, link).await
        }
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

/// A percent-decoded path segment, or a 400.
fn decode_segment(raw: &str) -> Result<String, Box<Res>> {
    http::percent_decode(raw).map_err(|_| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "malformed percent-encoding in path",
        ))
    })
}

// --- responses ---------------------------------------------------------------

fn error(status: StatusCode, message: &str) -> Res {
    http::error(status, message)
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

fn storage_error(e: &StorageError) -> Res {
    http::internal_error(&format!("api: {e}"))
}

// --- auth --------------------------------------------------------------------

/// The token of a single `Authorization: Bearer <token>` header (the scheme
/// is case-insensitive, RFC 9110 §11.1); `None` otherwise.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (value, None) = (values.next()?, values.next()) else {
        return None;
    };
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Constant-time over the UTF-8 bytes (false on length mismatch).
pub fn secret_equals(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn is_admin(state: &AppState, headers: &HeaderMap) -> bool {
    bearer(headers).is_some_and(|t| secret_equals(t, &state.config().app_token))
}

/// Hex SHA-256, what is stored instead of the key.
pub fn hash_key(raw: &str) -> String {
    Sha256::digest(raw.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `sp_` + 32 random bytes, base64url without padding.
pub fn generate_deploy_key() -> Result<String, StorageError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| StorageError::Io(io::Error::other(e.to_string())))?;
    Ok(format!(
        "sp_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    ))
}

/// Issue a key, store only its hash, return the raw key.
fn set_site_deploy_key(storage: &Storage, site: &str) -> Result<String, StorageError> {
    let raw = generate_deploy_key()?;
    storage.meta_set(site, storage::DEPLOY_KEY_META, &hash_key(&raw))?;
    Ok(raw)
}

/// A site with no stored hash accepts no key.
fn verify_deploy_key(storage: &Storage, site: &str, token: &str) -> Result<bool, StorageError> {
    Ok(match storage.meta_get(site, storage::DEPLOY_KEY_META)? {
        Some(stored) if !stored.is_empty() => secret_equals(&hash_key(token), &stored),
        _ => false,
    })
}

/// The decoded site name, if it names an existing site and the request
/// carries that site's deploy key; otherwise the response to send. Existence
/// is checked first: checking the key opens the site's database, which must
/// not happen for a deleted site (or a path outside the sites dir).
pub(crate) async fn deploy_auth(
    state: &AppState,
    headers: &HeaderMap,
    raw_name: &str,
) -> Result<String, Box<Res>> {
    let name = decode_segment(raw_name)?;
    if !sites::is_site_name(&name) || !state.site_dir(&name).exists() {
        return Err(Box::new(unknown_site()));
    }
    let Some(token) = bearer(headers).map(str::to_owned) else {
        return Err(Box::new(unauthorized()));
    };
    let authorized = {
        let (storage, n) = (state.storage().clone(), name.clone());
        blocking(move || verify_deploy_key(&storage, &n, &token)).await
    };
    match authorized {
        Ok(true) => Ok(name),
        Ok(false) => Err(Box::new(unauthorized())),
        Err(e) => Err(Box::new(storage_error(&e))),
    }
}

/// Drop what is held in memory for a site key: sandbox contexts and
/// database handles (and its sockets, if `close_sockets`).
fn forget_key(state: &AppState, key: &str, close_sockets: bool) {
    state.hook_sandbox_invalidate_site(key);
    if close_sockets {
        state.hook_close_site_sockets(key);
    }
    state.storage().close_site(key);
}

// --- site creation / deletion --------------------------------------------------

/// `slugify`: lowercase, trim, runs of anything outside `[a-z0-9-]` to one
/// `-`, collapse repeated `-`, strip leading/trailing `-`.
pub fn slugify(input: &str) -> String {
    let lower = input.to_lowercase();
    let mut out = String::new();
    let mut last_dash = false;
    for c in lower.trim().chars() {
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

/// `base`, else `base-1`, `base-2`, ... among the
/// directories in the sites dir (a stray file of that name doesn't count),
/// each cut to [`sites::MAX_SITE_NAME_LEN`].
fn unique_site_name(sites_dir: &Path, base: &str) -> String {
    let existing: std::collections::HashSet<String> = std::fs::read_dir(sites_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let candidate = |suffix: &str| {
        // `base` is ASCII (a slug), so any byte index is a char boundary.
        let keep = sites::MAX_SITE_NAME_LEN - suffix.len();
        let head = base[..base.len().min(keep)].trim_end_matches('-');
        format!("{head}{suffix}")
    };
    let first = candidate("");
    if !existing.contains(&first) {
        return first;
    }
    let mut n = 1u64;
    while existing.contains(&candidate(&format!("-{n}"))) {
        n += 1;
    }
    candidate(&format!("-{n}"))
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

/// The whole request body (the global cap applies to chunked bodies as they
/// are read), or a 413.
async fn read_body(state: &AppState, body: Body) -> Result<axum::body::Bytes, Box<Res>> {
    let cap = state.config().max_body_bytes;
    match read_body_capped(body, cap, cap).await {
        Ok(Some(b)) => Ok(b),
        Ok(None) => Err(Box::new(http::reject_and_close(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        ))),
        Err(e) => Err(Box::new(http::internal_error(&format!(
            "reading request body: {e}"
        )))),
    }
}

async fn create_site(state: &AppState, headers: &HeaderMap, https: bool, body: Body) -> Res {
    if !is_admin(state, headers) {
        return unauthorized();
    }
    let bytes = match read_body(state, body).await {
        Ok(b) => b,
        Err(res) => return *res,
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&decode_text(&bytes)) else {
        return error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let raw_name = parsed
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let base = slugify(raw_name);
    if base.is_empty() {
        return error(StatusCode::BAD_REQUEST, "a valid 'name' is required");
    }
    let mode = match parsed.get("access") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(m)) => match Mode::parse(m) {
            Some(m) => Some(m),
            None => return error(StatusCode::BAD_REQUEST, access::INVALID),
        },
        Some(_) => return error(StatusCode::BAD_REQUEST, access::INVALID),
    };

    let st = state.clone();
    let created = blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_write();
        let name = unique_site_name(&st.config().sites_dir, &base);
        let dir = st.site_dir(&name);
        // A private site's config goes in first, so that no request finds
        // the site before it is private.
        if let Some(mode) = mode {
            let config = format!("{}\n", serde_json::json!({ "access": mode.as_str() }));
            write_atomic(&dir.join("singlepage.json"), config.as_bytes())?;
        }
        write_atomic(
            &dir.join("public").join("index.html"),
            starter_html(&name).as_bytes(),
        )?;
        st.storage().open_site(&name)?;
        st.hook_access_reload(&name);
        let key = set_site_deploy_key(st.storage(), &name)?;
        Ok((name, key))
    })
    .await;
    let (name, deploy_key) = match created {
        Ok(v) => v,
        Err(e) => return storage_error(&e),
    };

    // The public URL from the origin the client reached (never the listen port).
    let (scheme, authority) = state.config().request_origin(headers, https);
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
    if !sites::is_site_name(&name) {
        return error(StatusCode::BAD_REQUEST, "invalid site name");
    }
    if !state.site_dir(&name).exists() {
        return unknown_site();
    }

    let st = state.clone();
    let n = name.clone();
    let removed = blocking(move || {
        let aside = {
            let _guard = sites::lifecycle_lock().blocking_write();
            let preview = sites::preview_key(&n);
            st.hook_cron_stop(&n);
            st.hook_domains_forget_site(&n);
            st.access().forget(&n);
            st.stats().forget_site(&n);
            forget_key(&st, &n, true);
            forget_key(&st, &preview, true);
            let res = sites::move_site_dir_aside(&st.config().sites_dir, &n);
            // A request that reopened the databases before the directory was
            // renamed holds files that are now gone; forget them so a recreated
            // site is fresh. (Opening never recreates the site directory, so
            // nothing reappears.)
            st.storage().close_site(&n);
            st.storage().close_site(&preview);
            res.map_err(StorageError::Io)?
        };
        // The rename was the atomic step; removing the tree (stored files
        // included) needs no lock. A crash here leaves a leftover that the
        // next start removes.
        match aside {
            Some(dir) => std::fs::remove_dir_all(dir).map_err(StorageError::Io),
            None => Ok(()),
        }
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
    // Only slug-shaped names can be sites (`..%2Fx` must not reach the
    // filesystem).
    let name = match decode_segment(raw_name) {
        Ok(n) => n,
        Err(res) => return *res,
    };
    if !sites::is_site_name(&name) || !state.site_dir(&name).exists() {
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
pub(crate) async fn json_body(state: &AppState, body: Body) -> Result<serde_json::Value, Box<Res>> {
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
    if !sites::is_site_name(&name) {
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
        let input = field(&parsed, "domain")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let domain = match domains::normalize_domain(input, base) {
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

/// Top-level directories the upload API may write below. `migrations/`
/// holds only migration files, one level deep ([`migrations::valid_name`]).
const WRITABLE_ROOTS: [&str; 4] = ["public", "server", "cron", migrations::MIGRATIONS_DIR];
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
        [migrations::MIGRATIONS_DIR, file] => migrations::valid_name(file),
        [migrations::MIGRATIONS_DIR, ..] => false,
        [root, _, ..] => WRITABLE_ROOTS.contains(root),
        [] => false,
    };
    ok.then_some(rel)
}

/// Why a filesystem operation on an allowed path failed.
enum FileError {
    /// The site was deleted while the request was in flight.
    NoSite,
    /// The target, or a would-be parent directory, is the wrong kind of entry.
    Conflict(&'static str),
    /// The upload is refused, with this status and reason.
    Refused(StatusCode, String),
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
        state.hook_access_reload(site);
    } else if rel.starts_with("server/") || rel.starts_with("cron/") {
        state.hook_sandbox_invalidate(site, rel);
    }
}

/// Which slot a file request writes to (`?slot=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Live,
    Preview,
}

async fn files(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };

    // `url.searchParams.get("path") ?? ""`.
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let relpath = param("path").unwrap_or_default();
    if relpath.is_empty() {
        return error(StatusCode::BAD_REQUEST, "'path' query param is required");
    }
    if allowed_upload_path(&relpath).is_none() {
        if relpath.starts_with("migrations/") {
            return error(StatusCode::BAD_REQUEST, migrations::NAME_RULE);
        }
        return error(StatusCode::BAD_REQUEST, "path not allowed");
    }
    let slot = match param("slot").as_deref() {
        None | Some("live") => Slot::Live,
        Some("preview") => Slot::Preview,
        Some(_) => return error(StatusCode::BAD_REQUEST, "'slot' must be live or preview"),
    };
    if slot == Slot::Preview && relpath == ".env" {
        return error(
            StatusCode::BAD_REQUEST,
            ".env is shared by the site and its preview: upload it without slot=preview",
        );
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
    if relpath == "singlepage.json"
        && let Some(b) = &bytes
        && let Err(msg) = access::validate(b)
    {
        return error(StatusCode::BAD_REQUEST, msg);
    }
    if relpath == "singlepage.json"
        && let Some(b) = &bytes
        && let Err(msg) = routes::validate(b)
    {
        return error(StatusCode::BAD_REQUEST, &msg);
    }
    // A migration file, as text: checked against the slot's record below.
    let migration = match (relpath.strip_prefix("migrations/"), &bytes) {
        (Some(file), Some(b)) => match std::str::from_utf8(b) {
            Ok(sql) => Some(Migration::new(file, sql)),
            Err(_) => return error(StatusCode::BAD_REQUEST, "a migration must be UTF-8 text"),
        },
        _ => None,
    };

    let st = state.clone();
    let (n, rel) = (name.clone(), relpath.clone());
    let done = tokio::task::spawn_blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_read();
        // Checked again under the lock: the site may have been deleted while
        // the body was arriving, and writing would recreate its directory.
        if !st.site_dir(&n).is_dir() {
            return Err(FileError::NoSite);
        }
        let (key, deployed_meta) = match slot {
            Slot::Live => (n.clone(), storage::DEPLOYED_AT_META),
            Slot::Preview => (sites::preview_key(&n), storage::PREVIEW_DEPLOYED_AT_META),
        };
        let dir = st.site_dir(&key);
        if slot == Slot::Preview {
            // The first preview write creates the preview.
            match std::fs::create_dir(&dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        if let Some(m) = &migration {
            // Changing a migration that has run would leave the file and the
            // schema disagreeing; refuse it before writing.
            st.storage()
                .check_migration_upload(&key, m)
                .map_err(|e| FileError::Refused(migrate_status(&e), e.to_string()))?;
        }
        match &bytes {
            Some(b) => put_file(&dir, &rel, b)?,
            None => delete_file(&dir, &rel)?,
        }
        st.storage()
            .meta_set(&n, deployed_meta, &storage::now_ms().to_string())
            .map_err(|e| FileError::Other(io::Error::other(e.to_string())))?;
        after_change(&st, &key, &rel);
        Ok::<(), FileError>(())
    })
    .await;
    match done {
        Ok(Ok(())) => {}
        Ok(Err(FileError::NoSite)) => return unknown_site(),
        Ok(Err(FileError::Conflict(msg))) => return error(StatusCode::BAD_REQUEST, msg),
        Ok(Err(FileError::Refused(status, msg))) => return error(status, &msg),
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

// --- preview ---------------------------------------------------------------------

/// A JSON object body, where an empty body counts as `{}`.
async fn optional_json(state: &AppState, body: Body) -> Result<serde_json::Value, Box<Res>> {
    let bytes = read_body(state, body).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str::<serde_json::Value>(&decode_text(&bytes)) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "invalid JSON body",
        ))),
    }
}

/// `true` if the body's `field` is `true`; a 400 if it is there but not a boolean.
fn flag(body: &serde_json::Value, name: &str) -> Result<bool, Box<Res>> {
    match field(body, name) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            &format!("'{name}' must be a boolean"),
        ))),
    }
}

/// `preview delete` (`reset` false) and `preview reset [--from-live]`.
///
/// The global lifecycle lock is held exclusively only for the quick steps:
/// moving the old preview aside and snapshotting live's databases into a
/// staging directory (phase 1), and renaming the staging directory into
/// place (phase 3). Hard-linking the stored files' blobs (phase 2), and
/// removing the old preview's tree, run without it, so a preview with many
/// objects doesn't hold up every site's uploads, logs and migrations. The
/// staging directory is not a slot until the rename, so the new preview
/// appears complete or not at all. Whatever went wrong, there is then no
/// preview, as after `preview delete`: never one whose rows name missing
/// blobs. A preview created while phase 2 ran (an upload to it) is replaced.
async fn reset_preview(
    state: &AppState,
    name: &str,
    reset: bool,
    from_live: bool,
) -> Result<(), StorageError> {
    let sites_dir = state.config().sites_dir.clone();
    let key = sites::preview_key(name);
    // Phase 1.
    let (st, n, k, dir) = (
        state.clone(),
        name.to_owned(),
        key.clone(),
        sites_dir.clone(),
    );
    let (old, staged) = blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_write();
        if !st.site_dir(&n).is_dir() {
            return Err(StorageError::NoSite);
        }
        forget_key(&st, &k, !reset);
        let old = sites::move_preview_dir_aside(&dir, &n)?;
        st.storage().close_site(&k);
        if !reset {
            return Ok((old, None));
        }
        let staging = sites::staging_dir(&dir, &format!("{n}-preview"));
        let built = (|| {
            std::fs::create_dir(&staging)?;
            let mut blobs = None;
            if from_live {
                crate::releases::link_code(&st.site_dir(&n), &staging)?;
                let data = staging.join(storage::DATA_DIR);
                std::fs::create_dir(&data)?;
                st.storage().copy_kv_to(&n, &data.join(storage::KV_FILE))?;
                st.storage()
                    .copy_app_to(&n, &data.join(storage::APP_FILE))?;
                blobs = st
                    .storage()
                    .copy_files_to(&n, &data.join(storage::FILES_FILE))?;
            }
            Ok::<_, StorageError>(blobs)
        })();
        Ok((old, Some((staging, built))))
    })
    .await?;
    let discard = |p: PathBuf| async move {
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(p)).await;
    };
    if let Some(old) = old {
        discard(old).await;
    }
    let Some((staging, built)) = staged else {
        return Ok(());
    };
    // Phase 2: the stored files' blobs, linked in without the lock.
    let seeded = match built {
        Ok(Some(blobs)) => state
            .files()
            .seed_slot(name, &staging.join(storage::DATA_DIR), blobs)
            .await
            .map_err(|e| StorageError::Io(io::Error::other(e.to_string()))),
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = seeded {
        discard(staging).await;
        return Err(e);
    }
    // Phase 3.
    let (st, n, k, dir, stg) = (
        state.clone(),
        name.to_owned(),
        key,
        sites_dir,
        staging.clone(),
    );
    let swapped = blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_write();
        if !st.site_dir(&n).is_dir() {
            return Err(StorageError::NoSite);
        }
        forget_key(&st, &k, false);
        let interim = sites::move_preview_dir_aside(&dir, &n)?;
        st.storage().close_site(&k);
        std::fs::rename(&stg, st.site_dir(&k))?;
        st.storage().meta_set(
            &n,
            storage::PREVIEW_DEPLOYED_AT_META,
            &storage::now_ms().to_string(),
        )?;
        st.hook_reload(&k, "/");
        Ok(interim)
    })
    .await;
    match swapped {
        Ok(interim) => {
            if let Some(p) = interim {
                discard(p).await;
            }
            Ok(())
        }
        Err(e) => {
            discard(staging).await;
            Err(e)
        }
    }
}

/// `handlePreview` (deploy key):
///
/// ```text
/// DELETE /api/sites/<name>/preview                         -> { ok, deleted }
/// POST   /api/sites/<name>/preview/reset { fromLive? }     -> { ok, fromLive }
/// POST   /api/sites/<name>/preview/link  { rotate? }       -> { url }
/// ```
async fn preview_route(
    state: &AppState,
    headers: &HeaderMap,
    https: bool,
    body: Body,
    raw_name: &str,
    action: PreviewAction,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let parsed = match action {
        PreviewAction::Delete => serde_json::json!({}),
        _ => match optional_json(state, body).await {
            Ok(v) => v,
            Err(res) => return *res,
        },
    };
    match action {
        PreviewAction::Link => {
            let rotate = match flag(&parsed, "rotate") {
                Ok(b) => b,
                Err(res) => return *res,
            };
            let (storage, secret, n) = (
                state.storage().clone(),
                state.config().auth_secret.clone(),
                name.clone(),
            );
            let token = match blocking(move || {
                crate::preview::GATE.current_token(&storage, &secret, &n, rotate)
            })
            .await
            {
                Ok(t) => t,
                Err(e) => return storage_error(&e),
            };
            let (scheme, authority) = state.config().request_origin(headers, https);
            let key = sites::preview_key(&name);
            #[derive(Serialize)]
            struct Link {
                url: String,
            }
            let url = format!(
                "{scheme}://{key}.{authority}/?{}={token}",
                crate::preview::GATE.param
            );
            respond(StatusCode::OK, &Link { url })
        }
        PreviewAction::Delete | PreviewAction::Reset => {
            let reset = action == PreviewAction::Reset;
            let from_live = match flag(&parsed, "fromLive") {
                Ok(b) => b && reset,
                Err(res) => return *res,
            };
            let done = reset_preview(state, &name, reset, from_live).await;
            match done {
                Ok(()) => {}
                Err(StorageError::NoSite) => return unknown_site(),
                Err(e) => return storage_error(&e),
            }
            if reset {
                #[derive(Serialize)]
                struct Reset {
                    ok: bool,
                    #[serde(rename = "fromLive")]
                    from_live: bool,
                }
                respond(
                    StatusCode::OK,
                    &Reset {
                        ok: true,
                        from_live,
                    },
                )
            } else {
                #[derive(Serialize)]
                struct Deleted {
                    ok: bool,
                    deleted: bool,
                }
                respond(
                    StatusCode::OK,
                    &Deleted {
                        ok: true,
                        deleted: true,
                    },
                )
            }
        }
    }
}

// --- access ----------------------------------------------------------------------

/// Who may see the live site (deploy key):
///
/// ```text
/// GET  /api/sites/<name>/access                -> { mode }
/// POST /api/sites/<name>/access/link {rotate?} -> { url }   (409 when public)
/// ```
///
/// The mode is set in `singlepage.json`, not here. The link is on the
/// site's primary custom domain when it has one (cookies are per host).
async fn access_route(
    state: &AppState,
    headers: &HeaderMap,
    https: bool,
    body: Body,
    raw_name: &str,
    link: bool,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let mode = state.access().mode(&name);
    if !link {
        #[derive(Serialize)]
        struct Access {
            mode: Mode,
        }
        return respond(StatusCode::OK, &Access { mode });
    }
    let parsed = match optional_json(state, body).await {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let rotate = match flag(&parsed, "rotate") {
        Ok(b) => b,
        Err(res) => return *res,
    };
    if mode == Mode::Public {
        return error(
            StatusCode::CONFLICT,
            "the site is public: set \"access\": \"link\" in singlepage.json and deploy it first",
        );
    }
    let (storage, secret, n) = (
        state.storage().clone(),
        state.config().auth_secret.clone(),
        name.clone(),
    );
    let token =
        match blocking(move || access::GATE.current_token(&storage, &secret, &n, rotate)).await {
            Ok(t) => t,
            Err(e) => return storage_error(&e),
        };
    let origin = match state.domains().primary_domain(&name) {
        Some(primary) => format!("https://{primary}"),
        None => {
            let (scheme, authority) = state.config().request_origin(headers, https);
            format!("{scheme}://{name}.{authority}")
        }
    };
    #[derive(Serialize)]
    struct Link {
        url: String,
    }
    let url = format!("{origin}/?{}={token}", access::GATE.param);
    respond(StatusCode::OK, &Link { url })
}

// --- releases --------------------------------------------------------------------

/// Why a release request failed.
enum ReleaseFail {
    NoSite,
    Release(releases::ReleaseError),
    Storage(StorageError),
    /// The preview's migrations can't run on live (or haven't run on the
    /// preview).
    Migrate(StatusCode, String),
}

impl From<MigrateError> for ReleaseFail {
    fn from(e: MigrateError) -> Self {
        match e {
            MigrateError::Storage(e) => ReleaseFail::Storage(e),
            other => ReleaseFail::Migrate(migrate_status(&other), format!("live: {other}")),
        }
    }
}

impl From<releases::ReleaseError> for ReleaseFail {
    fn from(e: releases::ReleaseError) -> Self {
        ReleaseFail::Release(e)
    }
}

impl From<io::Error> for ReleaseFail {
    fn from(e: io::Error) -> Self {
        ReleaseFail::Release(releases::ReleaseError::Io(e))
    }
}

impl From<StorageError> for ReleaseFail {
    fn from(e: StorageError) -> Self {
        ReleaseFail::Storage(e)
    }
}

fn release_error(e: &releases::ReleaseError) -> Res {
    use releases::ReleaseError as E;
    match e {
        E::NoPreview | E::NothingBefore => error(StatusCode::CONFLICT, &e.to_string()),
        E::NotFound(_) => error(StatusCode::NOT_FOUND, &e.to_string()),
        E::OverCap(_) => error(StatusCode::INSUFFICIENT_STORAGE, &e.to_string()),
        E::Corrupt(_) | E::Io(_) => http::internal_error(&format!("releases: {e}")),
    }
}

/// A release's `message` and `git` from a request body.
fn parse_note(body: &serde_json::Value) -> Result<releases::Note, Box<Res>> {
    let bad = |m: &str| Box::new(error(StatusCode::BAD_REQUEST, m));
    let message = match field(body, "message") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(m)) if m.chars().count() <= releases::MAX_MESSAGE_CHARS => {
            Some(m.clone()).filter(|m| !m.trim().is_empty())
        }
        Some(serde_json::Value::String(_)) => {
            return Err(bad(&format!(
                "'message' is longer than {} characters",
                releases::MAX_MESSAGE_CHARS
            )));
        }
        Some(_) => return Err(bad("'message' must be a string")),
    };
    let git = match field(body, "git") {
        None | Some(serde_json::Value::Null) => None,
        Some(g) => {
            let commit = field(g, "commit").and_then(serde_json::Value::as_str);
            let dirty = field(g, "dirty").and_then(serde_json::Value::as_bool);
            match (commit, dirty) {
                (Some(c), Some(d))
                    if (4..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    Some(releases::Git {
                        commit: c.to_ascii_lowercase(),
                        dirty: d,
                    })
                }
                _ => return Err(bad("'git' must be { commit: <hex sha>, dirty: boolean }")),
            }
        }
    };
    Ok(releases::Note { message, git })
}

/// `to` from a rollback body: a positive integer, or absent.
fn parse_target(body: &serde_json::Value) -> Result<Option<u64>, Box<Res>> {
    match field(body, "to") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => match v.as_u64().filter(|&n| n >= 1) {
            Some(n) => Ok(Some(n)),
            None => Err(Box::new(error(
                StatusCode::BAD_REQUEST,
                "'to' must be a release id (a positive integer)",
            ))),
        },
    }
}

/// `handleReleases` (deploy key):
///
/// ```text
/// POST /api/sites/<name>/promote  { message?, git?, dryRun? } -> { release, changes }
/// POST /api/sites/<name>/rollback { to?, dryRun? }            -> { release, target, changes }
/// GET  /api/sites/<name>/releases                             -> { current, liveDirty, releases }
/// POST /api/sites/<name>/releases { message?, git? }          -> 201 { release }
/// GET  /api/sites/<name>/releases/<id>                        -> manifest
/// ```
///
/// Anything that writes holds the lifecycle lock exclusively, so no upload
/// runs while a slot is hashed or swapped.
async fn release_route(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
    action: ReleaseAction,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let get_id = match &action {
        ReleaseAction::Get(raw) => match decode_segment(raw) {
            Ok(id) => match id.parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => return error(StatusCode::NOT_FOUND, &format!("release {id} not found")),
            },
            Err(res) => return *res,
        },
        _ => None,
    };
    let writes = matches!(
        action,
        ReleaseAction::Promote | ReleaseAction::Rollback | ReleaseAction::Snapshot
    );
    let parsed = if writes {
        match optional_json(state, body).await {
            Ok(v) => v,
            Err(res) => return *res,
        }
    } else {
        serde_json::json!({})
    };
    let (note, dry_run, target) = match (
        parse_note(&parsed),
        flag(&parsed, "dryRun"),
        parse_target(&parsed),
    ) {
        (Ok(n), Ok(d), Ok(t)) => (n, d, t),
        (Err(res), _, _) | (_, Err(res), _) | (_, _, Err(res)) => return *res,
    };

    let st = state.clone();
    let done = tokio::task::spawn_blocking(
        move || -> Result<(StatusCode, serde_json::Value), ReleaseFail> {
            let lock = sites::lifecycle_lock();
            let _write = writes.then(|| lock.blocking_write());
            let _read = (!writes).then(|| lock.blocking_read());
            let site_dir = st.site_dir(&name);
            if !site_dir.is_dir() {
                return Err(ReleaseFail::NoSite);
            }
            let store = releases::Store::new(&site_dir, st.config().release_storage_bytes);
            let now = storage::now_ms();
            match action {
                ReleaseAction::List => {
                    let ids = store.ids()?;
                    let mut list = Vec::with_capacity(ids.len());
                    for id in ids.iter().rev() {
                        list.push(store.load(*id)?);
                    }
                    let live_dirty = match list.first() {
                        Some(m) => store.differs(&site_dir, &m.files)?,
                        None => false,
                    };
                    let summaries: Vec<_> = list.iter().map(releases::Manifest::summary).collect();
                    Ok((
                        StatusCode::OK,
                        serde_json::json!({
                            "current": list.first().map(|m| m.id),
                            "liveDirty": live_dirty,
                            "releases": to_json(&summaries),
                        }),
                    ))
                }
                ReleaseAction::Get(_) => {
                    let m = store.load(get_id.unwrap_or(0))?;
                    Ok((StatusCode::OK, to_json(&m)))
                }
                ReleaseAction::Snapshot => {
                    let summary = releases::snapshot(&store, &site_dir, note, now)?;
                    Ok((
                        StatusCode::CREATED,
                        serde_json::json!({ "release": to_json(&summary) }),
                    ))
                }
                ReleaseAction::Promote | ReleaseAction::Rollback => {
                    let before = access::read_mode(&site_dir);
                    // Promote: the migrations that ran (or, dry, would run) on live.
                    let mut migrated: Option<Vec<String>> = None;
                    let (outcome, after) = if action == ReleaseAction::Promote {
                        let key = sites::preview_key(&name);
                        let preview = st.site_dir(&key);
                        if preview.is_dir() {
                            let files = migrations::read_slot(&preview)?;
                            check_preview_migrated(st.storage(), &key, &files)?;
                            // Before the code: the new code may need the new
                            // schema, and the old code must cope with it
                            // (docs/sql.md). A failure leaves live's code as
                            // it was.
                            migrated = Some(if dry_run {
                                st.storage().pending_migrations(&name, &files)?
                            } else {
                                st.storage().migrate(&name, &files, migrate_deadline())?
                            });
                        }
                        let o = releases::promote(&store, &site_dir, &preview, note, dry_run, now)?;
                        (o, access::read_mode(&preview))
                    } else {
                        let o = releases::rollback(&store, &site_dir, target, dry_run, now)?;
                        // After a real rollback live holds the target's files (and
                        // pruning may have dropped the target's manifest).
                        let after = match (&o.target, dry_run) {
                            (Some(t), true) => {
                                let config =
                                    store.read_file(&store.load(t.id)?, "singlepage.json")?;
                                access::mode_of(config.as_deref())
                            }
                            _ => access::read_mode(&site_dir),
                        };
                        (o, after)
                    };
                    if !dry_run {
                        // Live's code changed wholesale: fresh contexts, the new
                        // cron config and access mode, and a reload for open tabs.
                        st.hook_sandbox_invalidate_site(&name);
                        st.hook_cron_reschedule(&name);
                        st.hook_access_reload(&name);
                        st.hook_reload(&name, "/");
                        st.storage().meta_set(
                            &name,
                            storage::DEPLOYED_AT_META,
                            &now.to_string(),
                        )?;
                    }
                    let mut body = to_json(&outcome);
                    body["access"] = serde_json::json!({ "before": before, "after": after });
                    if let Some(m) = migrated {
                        body["migrations"] = serde_json::json!(m);
                    }
                    Ok((StatusCode::OK, body))
                }
            }
        },
    )
    .await;
    match done {
        Ok(Ok((status, body))) => respond(status, &body),
        Ok(Err(ReleaseFail::NoSite)) => unknown_site(),
        Ok(Err(ReleaseFail::Release(e))) => release_error(&e),
        Ok(Err(ReleaseFail::Storage(e))) => storage_error(&e),
        Ok(Err(ReleaseFail::Migrate(status, msg))) => error(status, &msg),
        Err(e) => http::internal_error(&format!("releases: {e}")),
    }
}

// --- migrations ------------------------------------------------------------------

/// How long one migrate request (or a promote's migrations) may run SQL. It
/// holds the lifecycle lock, so it is kept well under a request's minute.
const MIGRATE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

fn migrate_deadline() -> std::time::Instant {
    std::time::Instant::now() + MIGRATE_DEADLINE
}

/// The status a [`MigrateError`] answers with.
fn migrate_status(e: &MigrateError) -> StatusCode {
    match e {
        MigrateError::SameNumber(..) | MigrateError::Failed { .. } => StatusCode::BAD_REQUEST,
        MigrateError::Changed(_) | MigrateError::OutOfOrder { .. } => StatusCode::CONFLICT,
        MigrateError::Storage(StorageError::Quota(_)) => StatusCode::INSUFFICIENT_STORAGE,
        MigrateError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Refuse to promote a preview whose migrations haven't all run on it:
/// only migrations that worked on the preview go to live.
fn check_preview_migrated(
    storage: &Storage,
    key: &str,
    files: &[Migration],
) -> Result<(), ReleaseFail> {
    let status = storage.migration_status(key, files)?;
    let not_run: Vec<String> = status
        .iter()
        .filter(|s| {
            matches!(
                s.state,
                migrations::State::Pending | migrations::State::Changed
            )
        })
        .map(|s| {
            format!(
                "migrations/{} ({})",
                s.name,
                to_json(&s.state).as_str().unwrap_or("")
            )
        })
        .collect();
    if not_run.is_empty() {
        return Ok(());
    }
    Err(ReleaseFail::Migrate(
        StatusCode::CONFLICT,
        format!(
            "the preview's migrations haven't all run on it: {}. `singlepage watch` runs them \
             and shows why one fails",
            not_run.join(", ")
        ),
    ))
}

/// Migrations (deploy key):
///
/// ```text
/// GET  /api/sites/<name>/migrations?slot=live|preview -> { migrations: [{ name, state, appliedAt? }] }
/// POST /api/sites/<name>/migrations?slot=live|preview -> { applied: [name], migrations }
/// ```
///
/// `state` is `applied`, `pending`, `changed` (ran, file edited since) or
/// `missing` (ran, file deleted). POST runs the slot's pending files in
/// order; a failure is 400 `{ error, applied }` with what ran before it.
async fn migrations_route(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    raw_name: &str,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let slot = url
        .query_pairs()
        .find(|(k, _)| k == "slot")
        .map(|(_, v)| v.into_owned());
    let preview = match slot.as_deref() {
        None | Some("live") => false,
        Some("preview") => true,
        Some(_) => return error(StatusCode::BAD_REQUEST, "'slot' must be live or preview"),
    };
    let run = method == Method::POST;
    let st = state.clone();
    let done = blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_read();
        if !st.site_dir(&name).is_dir() {
            return Ok(Err((
                StatusCode::NOT_FOUND,
                "unknown site".to_owned(),
                None,
            )));
        }
        let key = if preview {
            sites::preview_key(&name)
        } else {
            name.clone()
        };
        let dir = st.site_dir(&key);
        if preview && !dir.is_dir() {
            return Ok(Err((
                StatusCode::CONFLICT,
                "the site has no preview yet: `singlepage watch` creates it".to_owned(),
                None,
            )));
        }
        let files = migrations::read_slot(&dir)?;
        let applied = if run {
            match st.storage().migrate(&key, &files, migrate_deadline()) {
                Ok(ran) => Some(ran),
                Err(MigrateError::Storage(e)) => return Err(e),
                Err(e) => {
                    let ran = match &e {
                        MigrateError::Failed { applied, .. } => Some(applied.clone()),
                        _ => None,
                    };
                    return Ok(Err((migrate_status(&e), e.to_string(), ran)));
                }
            }
        } else {
            None
        };
        let status = st.storage().migration_status(&key, &files)?;
        Ok(Ok((applied, status)))
    })
    .await;
    match done {
        Ok(Ok((applied, status))) => {
            let mut body = serde_json::json!({ "migrations": to_json(&status) });
            if let Some(a) = applied {
                body["applied"] = serde_json::json!(a);
            }
            respond(StatusCode::OK, &body)
        }
        Ok(Err((StatusCode::NOT_FOUND, _, _))) => unknown_site(),
        Ok(Err((status, msg, ran))) => {
            let mut body = serde_json::json!({ "error": msg });
            if let Some(ran) = ran {
                body["applied"] = serde_json::json!(ran);
            }
            respond(status, &body)
        }
        Err(e) => storage_error(&e),
    }
}

// --- logs ------------------------------------------------------------------------

/// Lines `GET …/logs` returns when `limit` is not given.
const DEFAULT_LOG_LINES: i64 = 100;

/// The lines server and cron code logged (deploy key):
///
/// ```text
/// GET /api/sites/<name>/logs?slot=live|preview&after=<id>&limit=<n>
///     -> { logs: [{ id, ts, source, level, message }] }
/// ```
///
/// Oldest first. Without `after`, the newest `limit` lines (1 to the
/// retention of [`storage::LOG_RETENTION`], default [`DEFAULT_LOG_LINES`]);
/// with it, the first `limit` lines after that id, which is how a follower
/// polls. An `after` past the newest line (the logs were emptied since)
/// counts as none. The default slot is live; a site without a preview
/// answers 409 for `slot=preview`.
async fn logs_route(state: &AppState, url: &Url, headers: &HeaderMap, raw_name: &str) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let preview = match param("slot").as_deref() {
        None | Some("live") => false,
        Some("preview") => true,
        Some(_) => return error(StatusCode::BAD_REQUEST, "'slot' must be live or preview"),
    };
    let limit = match param("limit") {
        None => DEFAULT_LOG_LINES,
        Some(l) => match l.parse::<i64>() {
            Ok(n) if (1..=storage::LOG_RETENTION).contains(&n) => n,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "'limit' must be an integer from 1 to {}",
                        storage::LOG_RETENTION
                    ),
                );
            }
        },
    };
    let after = match param("after") {
        None => None,
        Some(a) => match a.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return error(StatusCode::BAD_REQUEST, "'after' must be a line id"),
        },
    };

    let st = state.clone();
    let rows = blocking(move || {
        let _guard = sites::lifecycle_lock().blocking_read();
        let key = if preview {
            sites::preview_key(&name)
        } else {
            name.clone()
        };
        if preview && !st.site_dir(&key).is_dir() {
            return Ok(None);
        }
        st.storage().logs(&key, after, limit).map(Some)
    })
    .await;
    match rows {
        Ok(Some(logs)) => respond(StatusCode::OK, &serde_json::json!({ "logs": logs })),
        Ok(None) => error(
            StatusCode::CONFLICT,
            "the site has no preview yet: `singlepage watch` creates it",
        ),
        Err(e) => storage_error(&e),
    }
}

// --- eval ------------------------------------------------------------------------

/// The longest snippet `POST …/eval` takes.
const MAX_EVAL_CODE_BYTES: usize = 1024 * 1024;
/// `timeoutMs` when not given, and its ceiling (a server function's budget).
const DEFAULT_EVAL_TIMEOUT_MS: u64 = 30_000;
const MAX_EVAL_TIMEOUT_MS: u64 = 60_000;
/// How much of the snippet the audit line quotes.
const EVAL_AUDIT_QUOTE_CHARS: usize = 200;

/// The module a snippet runs as: an async function body with `ctx` in
/// scope. Its value is returned inside a one-element array so that the
/// driver never reads it as a response descriptor (a row with a `body`
/// column, a `Response`); the route unwraps it.
fn eval_module(code: &str) -> String {
    format!("export default async (input, ctx) => [await (async () => {{\n{code}\n}})()];\n")
}

/// `code` on one line, cut to [`EVAL_AUDIT_QUOTE_CHARS`] characters.
fn eval_quote(code: &str) -> String {
    let flat = code.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(EVAL_AUDIT_QUOTE_CHARS) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// Run a snippet with the site's `ctx` (deploy key):
///
/// ```text
/// POST /api/sites/<name>/eval?slot=live|preview { code, timeoutMs? }
///     -> { result, logs: [{ level, message }], ms }
///      | { error, timeout, logs, ms }
/// ```
///
/// `code` is the body of an async function with `ctx` in scope (`kv`,
/// `sql`, `env`, `fetch`, `console`; `user` is null, as in cron); what it
/// returns comes back as JSON. It runs in a context of its own under the
/// server functions' limits, for `timeoutMs` (1 to 60000, default 30000).
/// Its console lines come back in `logs` rather than going to the site's
/// logs, which get one audit line per run instead (source `eval`). A thrown
/// error or a timeout is still a 200, with `error`; 4xx are for the request
/// itself. A deploy key can already deploy and call code, so this grants
/// nothing new. The default slot is live; 409 for `slot=preview` without a
/// preview.
async fn eval_route(
    state: &AppState,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let preview = match url
        .query_pairs()
        .find(|(k, _)| k == "slot")
        .map(|(_, v)| v.into_owned())
        .as_deref()
    {
        None | Some("live") => false,
        Some("preview") => true,
        Some(_) => return error(StatusCode::BAD_REQUEST, "'slot' must be live or preview"),
    };
    let body = match json_body(state, body).await {
        Ok(b) => b,
        Err(res) => return *res,
    };
    let code = match field(&body, "code").and_then(serde_json::Value::as_str) {
        Some(c) if !c.trim().is_empty() => c.to_owned(),
        _ => return error(StatusCode::BAD_REQUEST, "'code' must be a non-empty string"),
    };
    if code.len() > MAX_EVAL_CODE_BYTES {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("'code' is longer than {MAX_EVAL_CODE_BYTES} bytes"),
        );
    }
    let timeout_ms = match field(&body, "timeoutMs") {
        None | Some(serde_json::Value::Null) => DEFAULT_EVAL_TIMEOUT_MS,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_EVAL_TIMEOUT_MS).contains(&n) => n,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!("'timeoutMs' must be an integer from 1 to {MAX_EVAL_TIMEOUT_MS}"),
                );
            }
        },
    };
    let key = if preview {
        sites::preview_key(&name)
    } else {
        name.clone()
    };
    if preview && !state.site_dir(&key).is_dir() {
        return error(
            StatusCode::CONFLICT,
            "the site has no preview yet: `singlepage watch` creates it",
        );
    }

    let mut opts = RunOptions::new(std::time::Duration::from_millis(timeout_ms));
    opts.source = Some("eval".to_owned());
    let started = std::time::Instant::now();
    let (result, lines) = state
        .sandbox()
        .run_source(&key, "eval.js", &eval_module(&code), "{}", opts)
        .await;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let logs: Vec<serde_json::Value> = lines
        .iter()
        .map(|(level, message)| {
            serde_json::json!({ "level": level, "message": storage::truncate_log_message(message) })
        })
        .collect();

    let (out, audit_level, outcome) = match result {
        RunResult::Ok(reply) => {
            // `[value]`, from `eval_module`.
            let value = serde_json::from_str::<serde_json::Value>(&reply.json)
                .ok()
                .and_then(|v| v.as_array().and_then(|a| a.first().cloned()))
                .unwrap_or(serde_json::Value::Null);
            (
                serde_json::json!({ "result": value, "logs": logs, "ms": ms }),
                "log",
                "ok".to_owned(),
            )
        }
        RunResult::NotFound => return unknown_site(),
        other => {
            let timeout = other.is_timeout();
            let msg = other.error_message().unwrap_or("failed").to_owned();
            (
                serde_json::json!({ "error": msg, "timeout": timeout, "logs": logs, "ms": ms }),
                "error",
                format!("failed: {msg}"),
            )
        }
    };
    let audit = format!(
        "eval ({} bytes, {ms} ms) {outcome}: {}",
        code.len(),
        eval_quote(&code)
    );
    let st = state.clone();
    let _ = blocking(move || st.storage().append_log(&key, "eval", audit_level, &audit)).await;
    respond(StatusCode::OK, &out)
}

// --- stats -----------------------------------------------------------------------

/// The longest window `GET …/stats` covers: the hourly rows' retention.
const MAX_STATS_DAYS: i64 = 90;
const DAY_MS: i64 = 24 * stats::HOUR_MS;

/// `YYYY-MM-DD` of a day number (days since 1970-01-01, UTC).
fn utc_date(day: i64) -> String {
    jiff::Timestamp::from_second(day * 86_400)
        .map(|ts| ts.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Page-load and function-call counts (deploy key):
///
/// ```text
/// GET /api/sites/<name>/stats?days=30&by=day
///     -> { from, to, rows: [{ day | hour, kind, name, calls, errors, total_ms }] }
/// ```
///
/// The window is the last `days` (1 to 90, default 30) UTC days, today
/// included; `from` and `to` are its first and last day. `by=day` (the
/// default) sums each name's rows per UTC day; `by=hour` returns the hourly
/// rows as stored. Pending counts are flushed first, so the answer is current.
async fn stats_route(state: &AppState, url: &Url, headers: &HeaderMap, raw_name: &str) -> Res {
    let name = match deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let days = match param("days") {
        None => 30,
        Some(d) => match d.parse::<i64>() {
            Ok(n) if (1..=MAX_STATS_DAYS).contains(&n) => n,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!("'days' must be an integer from 1 to {MAX_STATS_DAYS}"),
                );
            }
        },
    };
    let by = match param("by").as_deref() {
        None | Some("day") => By::Day,
        Some("hour") => By::Hour,
        Some(_) => return error(StatusCode::BAD_REQUEST, "'by' must be day or hour"),
    };
    let today = storage::now_ms().div_euclid(DAY_MS);
    let first = today - (days - 1);

    let st = state.clone();
    let rows = blocking(move || {
        st.stats().flush_site(st.storage(), &name);
        st.storage().stats(&name, first * 24, by)
    })
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return storage_error(&e),
    };

    #[derive(Serialize)]
    struct Row<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        day: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hour: Option<&'a str>,
        kind: &'a str,
        name: &'a str,
        calls: i64,
        errors: i64,
        total_ms: i64,
    }
    #[derive(Serialize)]
    struct Stats<'a> {
        from: String,
        to: String,
        rows: Vec<Row<'a>>,
    }
    let rows = rows
        .iter()
        .map(|r| Row {
            day: (by == By::Day).then_some(r.period.as_str()),
            hour: (by == By::Hour).then_some(r.period.as_str()),
            kind: &r.kind,
            name: &r.name,
            calls: r.calls,
            errors: r.errors,
            total_ms: r.total_ms,
        })
        .collect();
    respond(
        StatusCode::OK,
        &Stats {
            from: utc_date(first),
            to: utc_date(today),
            rows,
        },
    )
}

/// A response body as a JSON value (every type here serialises infallibly).
fn to_json<T: Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_state(sites: &Path) -> AppState {
        use std::ffi::OsString;
        let vars = [
            ("SINGLEPAGE_APP_TOKEN", OsString::from("t")),
            ("BASE_DOMAIN", OsString::from("localhost")),
            ("SINGLEPAGE_SITES_DIR", sites.as_os_str().to_owned()),
            ("SINGLEPAGE_MIN_FREE_DISK_BYTES", OsString::from("0")),
        ];
        let cfg = crate::config::Config::from_lookup(
            |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()),
            Path::new("/"),
        )
        .expect("config");
        AppState::new(cfg)
    }

    /// `preview reset --from-live` that fails while linking blobs leaves no
    /// preview at all (never one whose rows name missing blobs), and the
    /// old preview is gone either way; a reset that works carries the files.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_that_fails_part_way_leaves_no_preview() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("s/preview/public")).expect("dirs");
        let st = app_state(dir.path());
        let put = |key: &'static str| {
            st.files().put(
                "s",
                key,
                3,
                Body::from("abc"),
                crate::files::WriteOptions::default(),
            )
        };
        put("a.txt").await.expect("put");
        let (_, blob) = st
            .files()
            .row("s", "a.txt")
            .await
            .expect("row")
            .expect("found");
        let shard = dir.path().join("s/data/objects").join(blob.shard());

        // Linking can't read live's shard: the reset fails after the old
        // preview was taken away.
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let failed = reset_preview(&st, "s", true, true).await;
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(failed.is_err(), "{failed:?}");
        assert!(
            !dir.path().join("s/preview").exists(),
            "no half-built preview"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("ls")
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n != "s")
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging and the old preview removed: {leftovers:?}"
        );

        reset_preview(&st, "s", true, true).await.expect("reset");
        let got = st
            .files()
            .read("preview--s", "a.txt", 0, None, 16)
            .await
            .expect("read")
            .expect("found");
        assert_eq!(got.1, b"abc");
    }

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
        // One segment after `domains/` is always a domain, even "verify".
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
        for (method, path, action) in [
            (
                Method::DELETE,
                "/api/sites/demo/preview",
                PreviewAction::Delete,
            ),
            (
                Method::POST,
                "/api/sites/demo/preview/reset",
                PreviewAction::Reset,
            ),
            (
                Method::POST,
                "/api/sites/demo/preview/link",
                PreviewAction::Link,
            ),
        ] {
            assert_eq!(
                m(method, path),
                Some(ApiRoute::Preview {
                    name: name(),
                    action
                })
            );
        }
        assert_eq!(m(Method::GET, "/api/sites/demo/preview"), None);
        assert_eq!(m(Method::GET, "/api/sites/demo/preview/link"), None);
        for (method, path, action) in [
            (
                Method::POST,
                "/api/sites/demo/promote",
                ReleaseAction::Promote,
            ),
            (
                Method::POST,
                "/api/sites/demo/rollback",
                ReleaseAction::Rollback,
            ),
            (Method::GET, "/api/sites/demo/releases", ReleaseAction::List),
            (
                Method::POST,
                "/api/sites/demo/releases",
                ReleaseAction::Snapshot,
            ),
            (
                Method::GET,
                "/api/sites/demo/releases/7",
                ReleaseAction::Get("7".into()),
            ),
        ] {
            assert_eq!(
                m(method, path),
                Some(ApiRoute::Releases {
                    name: name(),
                    action
                })
            );
        }
        assert_eq!(
            m(Method::GET, "/api/sites/demo/stats"),
            Some(ApiRoute::Stats { name: name() })
        );
        assert_eq!(m(Method::POST, "/api/sites/demo/stats"), None);
        assert_eq!(
            m(Method::GET, "/api/sites/demo/logs"),
            Some(ApiRoute::Logs { name: name() })
        );
        assert_eq!(m(Method::DELETE, "/api/sites/demo/logs"), None);
        assert_eq!(
            m(Method::POST, "/api/sites/demo/eval"),
            Some(ApiRoute::Eval { name: name() })
        );
        assert_eq!(m(Method::GET, "/api/sites/demo/eval"), None);
        assert_eq!(m(Method::GET, "/api/sites/demo/promote"), None);
        assert_eq!(m(Method::DELETE, "/api/sites/demo/releases/7"), None);
        assert_eq!(m(Method::GET, "/api/nope"), None);
        assert_eq!(m(Method::DELETE, "/api/sites//files"), None);
    }

    #[test]
    fn slugs() {
        // Lower-cased; runs of anything but a-z and 0-9 become one `-`.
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
    fn unique_names_fit_a_preview_label() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_eq!(unique_site_name(root, "shop"), "shop");
        std::fs::create_dir(root.join("shop")).expect("mkdir");
        assert_eq!(unique_site_name(root, "shop"), "shop-1");
        let long = "a".repeat(60);
        let first = unique_site_name(root, &long);
        assert_eq!(first, "a".repeat(sites::MAX_SITE_NAME_LEN));
        std::fs::create_dir(root.join(&first)).expect("mkdir");
        let second = unique_site_name(root, &long);
        assert_eq!(
            second,
            format!("{}-1", "a".repeat(sites::MAX_SITE_NAME_LEN - 2))
        );
        // A cut that ends on `-` drops it.
        let dashed = format!("{}-b", "a".repeat(sites::MAX_SITE_NAME_LEN - 1));
        assert_eq!(
            unique_site_name(root, &dashed),
            "a".repeat(sites::MAX_SITE_NAME_LEN - 1)
        );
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
            "migrations/0001_init.sql",
            "migrations/2.sql",
        ] {
            assert_eq!(allowed_upload_path(ok), Some(ok), "{ok}");
        }
        for bad in [
            "data/site.sqlite",
            "data/kv.sqlite",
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
            "migrations/init.sql",
            "migrations/0001_init.txt",
            "migrations/sub/0001_init.sql",
            "migrations",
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
        assert_eq!(bearer(&h), None);
        for (value, token) in [
            ("Bearer tok", Some("tok")),
            ("bearer tok", Some("tok")),
            ("BEARER  tok ", Some("tok")),
            ("tok", None),
            ("Bearer ", None),
            ("Basic dG9rOg==", None),
        ] {
            h.insert(header::AUTHORIZATION, value.parse().expect("hv"));
            assert_eq!(bearer(&h), token, "{value:?}");
        }
        h.append(header::AUTHORIZATION, "Bearer other".parse().expect("hv"));
        assert_eq!(bearer(&h), None, "repeated header");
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
