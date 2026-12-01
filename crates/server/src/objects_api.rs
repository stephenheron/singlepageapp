//! The management API for stored files (`docs/file-storage.md`):
//!
//! | Method & path | |
//! | --- | --- |
//! | `GET /api/sites/<name>/objects?prefix=&delimiter=&after=&limit=` | a listing page |
//! | `GET /api/sites/<name>/objects/usage` | the slot's use and caps |
//! | `PUT /api/sites/<name>/objects/object?key=&public=` | store the body |
//! | `GET` / `HEAD …/objects/object?key=` | the bytes |
//! | `PATCH …/objects/object?key=` `{ public?, contentType? }` | change the flag or type |
//! | `DELETE …/objects/object?key=` | `{ ok, deleted }` |
//!
//! All take the deploy key and `?slot=live|preview` (default live). Keys
//! travel in `?key=`: in the path, the URL parser would collapse `.` and `..`
//! segments (even percent-encoded ones). The object `PUT` is exempt from the
//! global body cap (`app.rs`); [`FileStore::put`] reads its frames itself and
//! enforces the per-object cap.

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use base64::Engine;
use serde::Serialize;
use singlepage_sandbox::{ListQuery, ObjectInfo};
use url::Url;

use crate::api::{self, ObjectsAction};
use crate::files::{FileError, WriteOptions};
use crate::files_route::{self, Serve};
use crate::http::{self, Res};
use crate::sites;
use crate::state::AppState;
use crate::storage::files_db::{MAX_LIST_LIMIT, Preconditions};

/// An object's info as JSON.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info<'a> {
    key: &'a str,
    size: u64,
    sha256: &'a str,
    content_type: &'a str,
    public: bool,
    modified: i64,
}

impl<'a> From<&'a ObjectInfo> for Info<'a> {
    fn from(i: &'a ObjectInfo) -> Self {
        Info {
            key: &i.key,
            size: i.size,
            sha256: &i.sha256,
            content_type: &i.content_type,
            public: i.public,
            modified: i.modified,
        }
    }
}

fn respond(status: StatusCode, body: &impl Serialize) -> Res {
    match serde_json::to_string(body) {
        Ok(s) => http::json(status, s),
        Err(e) => http::internal_error(&e),
    }
}

/// The status and message for a file store failure.
pub fn file_error(e: &FileError) -> Res {
    let status = match e {
        FileError::BadKey(_) | FileError::BadRequest(_) => StatusCode::BAD_REQUEST,
        FileError::NoSite | FileError::NotFound => StatusCode::NOT_FOUND,
        FileError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        FileError::Precondition => StatusCode::PRECONDITION_FAILED,
        FileError::Quota(_) | FileError::DiskFull => StatusCode::INSUFFICIENT_STORAGE,
        FileError::Busy => StatusCode::SERVICE_UNAVAILABLE,
        FileError::Stalled => StatusCode::REQUEST_TIMEOUT,
        FileError::Internal(m) => return http::internal_error(m),
    };
    let mut res = http::error(status, &e.to_string());
    if status == StatusCode::SERVICE_UNAVAILABLE {
        res.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("5"),
        );
    }
    res
}

/// Handle `…/objects…` for the site `raw_name`.
pub async fn objects_route(
    state: &AppState,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    raw_name: &str,
    action: ObjectsAction,
) -> Res {
    let name = match api::deploy_auth(state, headers, raw_name).await {
        Ok(n) => n,
        Err(res) => return *res,
    };
    let param = |p: &str| {
        url.query_pairs()
            .find(|(k, _)| k == p)
            .map(|(_, v)| v.into_owned())
    };
    let slot = match param("slot").as_deref() {
        None | Some("live") => name.clone(),
        Some("preview") => sites::preview_key(&name),
        Some(_) => {
            return http::error(StatusCode::BAD_REQUEST, "'slot' must be live or preview");
        }
    };
    // Objects routes never create a preview: one made here would have no
    // code, and promoting it would empty live.
    if slot != name && !state.site_dir(&slot).is_dir() {
        return no_preview(method);
    }
    match action {
        ObjectsAction::List => list(state, &slot, &param).await,
        ObjectsAction::Usage => match state.files().usage(&slot).await {
            Ok(u) => respond(
                StatusCode::OK,
                &serde_json::json!({
                    "bytes": u.bytes,
                    "objects": u.objects,
                    "garbageBytes": u.garbage_bytes,
                    "maxBytes": u.limits.bytes,
                    "maxObjects": u.limits.objects,
                    "maxObjectBytes": u.limits.object_bytes,
                    "maxGarbageBytes": state.files().garbage_allowance(),
                }),
            ),
            Err(e) => file_error(&e),
        },
        ObjectsAction::Object => {
            let Some(key) = param("key") else {
                return http::error(StatusCode::BAD_REQUEST, "'key' is required");
            };
            if let Some(why) = crate::files::key_problem(&key) {
                return http::error(StatusCode::BAD_REQUEST, &why);
            }
            match *method {
                Method::PUT => put(state, &name, &slot, &key, &param, headers, body).await,
                Method::GET | Method::HEAD => match state.files().row(&slot, &key).await {
                    Ok(Some((info, blob))) => {
                        let serve = Serve {
                            api: true,
                            ..Serve::default()
                        };
                        files_route::respond(state, &slot, &info, &blob, method, headers, serve)
                            .await
                    }
                    Ok(None) => file_error(&FileError::NotFound),
                    Err(e) => file_error(&e),
                },
                Method::PATCH => patch(state, &slot, &key, body).await,
                Method::DELETE => match state.files().delete(&slot, &key).await {
                    Ok(deleted) => respond(
                        StatusCode::OK,
                        &serde_json::json!({ "ok": true, "deleted": deleted }),
                    ),
                    Err(e) => file_error(&e),
                },
                _ => http::error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
            }
        }
    }
}

async fn list(state: &AppState, slot: &str, param: &impl Fn(&str) -> Option<String>) -> Res {
    let limit = match param("limit") {
        None => MAX_LIST_LIMIT,
        Some(l) => match l.parse::<usize>() {
            Ok(n) if (1..=MAX_LIST_LIMIT).contains(&n) => n,
            _ => {
                return http::error(
                    StatusCode::BAD_REQUEST,
                    &format!("'limit' must be an integer from 1 to {MAX_LIST_LIMIT}"),
                );
            }
        },
    };
    let q = ListQuery {
        prefix: param("prefix").unwrap_or_default(),
        delimiter: param("delimiter").unwrap_or_default(),
        after: param("after"),
        limit,
    };
    match state.files().list(slot, q).await {
        Ok(page) => {
            let objects: Vec<Info> = page.objects.iter().map(Info::from).collect();
            respond(
                StatusCode::OK,
                &serde_json::json!({
                    "objects": objects,
                    "prefixes": page.prefixes,
                    "next": page.next,
                }),
            )
        }
        Err(e) => file_error(&e),
    }
}

/// `Content-Digest: sha-256=:<base64>:` (RFC 9530): the SHA-256 it names,
/// `None` when it names none (another algorithm, or no header), or `Err`
/// when it is malformed.
fn content_digest(headers: &HeaderMap) -> Result<Option<[u8; 32]>, ()> {
    let Some(v) = headers.get("content-digest") else {
        return Ok(None);
    };
    let v = v.to_str().map_err(|_| ())?;
    for member in v.split(',') {
        let Some((alg, value)) = member.trim().split_once('=') else {
            return Err(());
        };
        if !alg.trim().eq_ignore_ascii_case("sha-256") {
            continue;
        }
        let b64 = value
            .trim()
            .strip_prefix(':')
            .and_then(|s| s.strip_suffix(':'))
            .ok_or(())?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| ())?;
        return <[u8; 32]>::try_from(bytes).map(Some).map_err(|_| ());
    }
    Ok(None)
}

/// 409 for `slot=preview` on a site without a preview (the wording
/// `logs` and `eval` use). A PUT's body is unread: close the connection.
fn no_preview(method: &Method) -> Res {
    const MSG: &str = "the site has no preview yet: `singlepage watch` creates it";
    if *method == Method::PUT {
        http::reject_and_close(StatusCode::CONFLICT, MSG)
    } else {
        http::error(StatusCode::CONFLICT, MSG)
    }
}

/// A store-side error answered on a PUT: the body may be unread, so the
/// connection closes rather than drain it.
fn put_error(e: &FileError) -> Res {
    let mut res = file_error(e);
    if !matches!(e, FileError::Internal(_) | FileError::Precondition) {
        let retry = res.headers_mut().remove(header::RETRY_AFTER);
        res = http::reject_and_close(res.status(), &e.to_string());
        if let Some(v) = retry {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    res
}

async fn put(
    state: &AppState,
    name: &str,
    slot: &str,
    key: &str,
    param: &impl Fn(&str) -> Option<String>,
    headers: &HeaderMap,
    body: Body,
) -> Res {
    let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return http::reject_and_close(StatusCode::LENGTH_REQUIRED, "Content-Length required");
    };
    let public = match param("public").as_deref() {
        None => None,
        Some("true") => Some(true),
        Some("false") => Some(false),
        Some(_) => return http::error(StatusCode::BAD_REQUEST, "'public' must be true or false"),
    };
    let digest = match content_digest(headers) {
        Ok(d) => d,
        Err(()) => {
            return http::reject_and_close(StatusCode::BAD_REQUEST, "invalid Content-Digest");
        }
    };
    let text = |h: header::HeaderName| {
        headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let opts = WriteOptions {
        // Absent: an overwrite keeps the stored type, a new key gets a guess.
        content_type: text(header::CONTENT_TYPE),
        default_type: None,
        public,
        preconditions: Preconditions {
            if_match: text(header::IF_MATCH),
            if_none_match: text(header::IF_NONE_MATCH),
        },
        digest,
    };
    match state.files().put(slot, key, len, body, opts).await {
        Ok(info) => respond(StatusCode::OK, &Info::from(&info)),
        // The preview went away while the body arrived.
        Err(FileError::NoSite) if slot != name && state.site_dir(name).is_dir() => {
            no_preview(&Method::PUT)
        }
        Err(e) => put_error(&e),
    }
}

async fn patch(state: &AppState, slot: &str, key: &str, body: Body) -> Res {
    let body = match api::json_body(state, body).await {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let Some(obj) = body.as_object() else {
        return http::error(StatusCode::BAD_REQUEST, "the body must be a JSON object");
    };
    let public = match obj.get("public") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Bool(b)) => Some(*b),
        Some(_) => return http::error(StatusCode::BAD_REQUEST, "'public' must be a boolean"),
    };
    let content_type = match obj.get("contentType") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(_) => return http::error(StatusCode::BAD_REQUEST, "'contentType' must be a string"),
    };
    match state.files().update(slot, key, public, content_type).await {
        Ok(info) => respond(StatusCode::OK, &Info::from(&info)),
        Err(e) => file_error(&e),
    }
}
