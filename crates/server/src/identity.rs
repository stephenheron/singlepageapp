//! Anonymous end-user identity: the signed `sp_uid` cookie,
//! `/__me` and the per-user KV store `/__me/kv`.
//!
//! Every visitor of a site host gets a stable, unforgeable id with no
//! interaction: a random UUID signed as `HMAC-SHA256(secret, "<site>:<uuid>")`
//! and set as the HttpOnly cookie `sp_uid=<uuid>.<base64url signature>`.
//! Binding the signature to the site stops an id minted on one host being
//! replayed on another. The key is [`crate::Config::auth_secret`].
//!
//! Every site is a subdomain of the same base domain, so site code on one
//! site can set cookies for all of them (`Domain=<base>`). The signature stops
//! a forged id, but not a *planted* one: an attacker's own valid cookie for
//! site A, set from site B, would put a visitor of A into the attacker's
//! namespace. So:
//! - On HTTPS the cookie is `__Host-sp_uid`. Browsers refuse a `__Host-`
//!   cookie that has a `Domain` (or isn't `Secure` with `Path=/`), so no other
//!   site can set it.
//! - A request carrying the cookie more than once is treated as having none:
//!   one of them was planted, and the server can't tell which. Over plain
//!   HTTP (local development) this is the only defence, so a sibling site can
//!   still reset a visitor's identity there, but can't take it over.
//!
//! Per-user data lives in the site's KV table under `user:<id>:<key>`, always
//! stored `private` (never broadcast, never visible over `/__kv`). The id comes
//! from the verified cookie, so a visitor can only reach its own namespace.
//!
//! ```text
//! GET    /__me            -> { id }
//! GET    /__me/kv         -> ["key", ...]   (namespace stripped)
//! GET    /__me/kv/<key>   -> stored value (404 "null" if absent)
//! PUT    /__me/kv/<key>   -> store the body (400 if not JSON, 413 over 256 KB, 507 over quota)
//! DELETE /__me/kv/<key>   -> remove the key
//! ```
//!
//! A malformed `%` escape in a `/__me/kv/` key is a 400 (as for `/__kv`).

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use base64::Engine;
use cookie::{Cookie, SameSite};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::config::MAX_KV_VALUE_BYTES;
use crate::http::{self, Res};
use crate::storage::{KvClass, StorageError};
use crate::kv_route::{blocking, read_limited_body};
use crate::state::AppState;

/// The cookie's name over plain HTTP.
pub const COOKIE_NAME: &str = "sp_uid";
/// The cookie's name over HTTPS (see the module docs).
pub const SECURE_COOKIE_NAME: &str = "__Host-sp_uid";

/// The cookie name for a client on HTTPS or not.
pub fn cookie_name(https: bool) -> &'static str {
    if https { SECURE_COOKIE_NAME } else { COOKIE_NAME }
}
/// Browsers clamp cookie lifetime to 400 days (RFC 6265bis), so that is the
/// practical maximum.
pub const COOKIE_MAX_AGE_SECONDS: i64 = 400 * 24 * 60 * 60;
/// Reserved KV namespace for per-user data.
pub const USER_KEY_PREFIX: &str = "user:";

/// base64url (unpadded) HMAC-SHA256 of `"<site>:<uuid>"` under `secret`.
pub fn signature(secret: &str, site: &str, uuid: &str) -> String {
    // HMAC accepts keys of any length, so this cannot fail; an empty MAC on the
    // impossible error path would simply never verify.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(site.as_bytes());
    mac.update(b":");
    mac.update(uuid.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The cookie value `<uuid>.<signature>`.
pub fn sign(secret: &str, site: &str, uuid: &str) -> String {
    format!("{uuid}.{}", signature(secret, site, uuid))
}

/// The id from a cookie value, or `None` if it is malformed, tampered with,
/// or signed for another site. The last `.` separates id and signature
/// (base64url has no dots); an empty id is rejected.
pub fn verify(secret: &str, site: &str, cookie_value: &str) -> Option<String> {
    let dot = cookie_value.rfind('.').filter(|&d| d > 0)?;
    let (uuid, sig) = (&cookie_value[..dot], &cookie_value[dot + 1..]);
    let expected = signature(secret, site, uuid);
    let ok = sig.len() == expected.len() && bool::from(sig.as_bytes().ct_eq(expected.as_bytes()));
    ok.then(|| uuid.to_owned())
}

/// The value of the one cookie called `name` across `headers` (the values of
/// every `Cookie` header). `None` for no such cookie or more than one: a
/// duplicate means another site planted one (see the module docs). Pairs the
/// `cookie` crate can't parse (no `=`, an empty name) are skipped.
pub fn read_cookie<'a>(
    headers: impl IntoIterator<Item = &'a str>,
    name: &str,
) -> Option<&'a str> {
    let mut values = headers
        .into_iter()
        .flat_map(Cookie::split_parse)
        .filter_map(Result::ok)
        .filter(|c| c.name() == name)
        // Parsed from a borrowed header, so the raw value is always there.
        .filter_map(|c| c.value_raw());
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

/// The values of the request's `Cookie` headers (any that aren't visible
/// ASCII are ignored).
fn cookie_headers(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
}

/// The `Set-Cookie` value for a signed id. On HTTPS
/// ([`crate::proxy::Client::https`]) it is `__Host-sp_uid` and `Secure`.
pub fn build_set_cookie(value: &str, https: bool) -> String {
    Cookie::build((cookie_name(https), value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(https)
        .path("/")
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECONDS))
        .to_string()
}

/// A random (version 4) UUID, lowercase and hyphenated.
pub fn random_uuid() -> Result<String, getrandom::Error> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// The caller's identity on a site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The verified (or freshly minted) user id.
    pub id: String,
    /// A `Set-Cookie` value when a new id was minted; `None` when the request's
    /// cookie was already valid.
    pub set_cookie: Option<String>,
}

/// Verify the request's identity cookie (`sp_uid`, or `__Host-sp_uid` on
/// HTTPS), or mint a new id when it is missing, sent more than once, tampered
/// with or signed for another site.
pub fn resolve_identity(
    secret: &str,
    headers: &HeaderMap,
    site: &str,
    https: bool,
) -> Result<Identity, getrandom::Error> {
    if let Some(raw) = read_cookie(cookie_headers(headers), cookie_name(https)).filter(|v| !v.is_empty())
        && let Some(id) = verify(secret, site, raw)
    {
        return Ok(Identity {
            id,
            set_cookie: None,
        });
    }
    let id = random_uuid()?;
    let set_cookie = Some(build_set_cookie(&sign(secret, site, &id), https));
    Ok(Identity { id, set_cookie })
}

/// Append the minted cookie, if any, to a response.
pub fn with_cookie(mut res: Res, identity: &Identity) -> Res {
    if let Some(c) = &identity.set_cookie
        && let Ok(v) = HeaderValue::from_str(c)
    {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

// --- /__me -------------------------------------------------------------------

fn absent() -> Res {
    http::typed(StatusCode::NOT_FOUND, "application/json", "null")
}

fn method_not_allowed() -> Res {
    http::json(
        StatusCode::METHOD_NOT_ALLOWED,
        r#"{"error":"method not allowed"}"#.to_owned(),
    )
}

fn storage_error(e: &StorageError) -> Res {
    match e {
        // Deleted while the request was in flight.
        StorageError::NoSite => http::error(StatusCode::NOT_FOUND, "unknown site"),
        e => http::internal_error(&format!("me: {e}")),
    }
}

/// `/__me[/...]` on `site` for the verified user `id`.
pub async fn handle_me(
    state: &AppState,
    site: &str,
    id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    pathname: &str,
) -> Res {

    if pathname == "/__me" || pathname == "/__me/" {
        if method != Method::GET {
            return method_not_allowed();
        }
        #[derive(serde::Serialize)]
        struct Me<'a> {
            id: &'a str,
        }
        return match serde_json::to_string(&Me { id }) {
            Ok(b) => http::json(StatusCode::OK, b),
            Err(e) => http::internal_error(&e),
        };
    }

    let raw_key = if pathname == "/__me/kv" {
        Some("")
    } else {
        pathname.strip_prefix("/__me/kv/")
    };
    let Some(raw_key) = raw_key else {
        return http::error(StatusCode::NOT_FOUND, "not found");
    };
    let key = if raw_key.is_empty() {
        None
    } else {
        match http::percent_decode(raw_key) {
            Ok(k) => Some(k),
            Err(_) => {
                return http::json(
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"malformed key encoding"}"#.to_owned(),
                );
            }
        }
    };
    let ns = format!("{USER_KEY_PREFIX}{id}:");
    let storage = state.storage().clone();
    let site = site.to_owned();

    let Some(key) = key else {
        if method != Method::GET {
            return method_not_allowed();
        }
        let listed = blocking(move || {
            Ok(storage
                .kv_keys(&site)?
                .into_iter()
                .filter_map(|k| k.strip_prefix(&ns).map(str::to_owned))
                .collect::<Vec<_>>())
        })
        .await;
        return match listed {
            Ok(keys) => match serde_json::to_string(&keys) {
                Ok(b) => http::json(StatusCode::OK, b),
                Err(e) => http::internal_error(&e),
            },
            Err(e) => storage_error(&e),
        };
    };

    let full_key = ns + &key;
    match *method {
        Method::GET => match blocking(move || storage.kv_get(&site, &full_key)).await {
            Ok(Some(v)) => http::typed(StatusCode::OK, "application/json", v),
            Ok(None) => absent(),
            Err(e) => storage_error(&e),
        },
        Method::PUT => {
            let drain = state.config().max_body_bytes;
            let value = match read_limited_body(headers, body, MAX_KV_VALUE_BYTES, drain).await {
                Ok(v) => v,
                Err(res) => return *res,
            };
            // Always private: per-user values never broadcast or show over /__kv.
            let set =
                blocking(move || storage.kv_set(&site, &full_key, &value, Some(KvClass::Private)))
                    .await;
            match set {
                Ok(()) => http::json(StatusCode::OK, r#"{"ok":true}"#.to_owned()),
                Err(StorageError::Quota(_)) => http::json(
                    StatusCode::INSUFFICIENT_STORAGE,
                    r#"{"error":"storage quota exceeded"}"#.to_owned(),
                ),
                Err(StorageError::NotJson) => http::error(StatusCode::BAD_REQUEST, "value must be JSON"),
                Err(e) => storage_error(&e),
            }
        }
        Method::DELETE => match blocking(move || storage.kv_remove(&site, &full_key)).await {
            Ok(()) => http::json(StatusCode::OK, r#"{"ok":true}"#.to_owned()),
            Err(e) => storage_error(&e),
        },
        _ => method_not_allowed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Known-answer cookies, signed by an independent HMAC-SHA256
    // implementation with SINGLEPAGE_APP_TOKEN=fixture-admin-token and no
    // SINGLEPAGE_AUTH_SECRET.
    const DERIVED: [(&str, &str); 2] = [
        (
            "demo",
            "4c8075a4-a9ac-47ac-bfa9-31d2c1d85d07.k7L1NLIL5xKhBTmeZXQ4irGK0yd-27kitTw5M73wuJU",
        ),
        (
            "my-site-2",
            "91db090d-426c-4d8c-974e-cfad27817df4.s3J3AjPm5kO7WI5d_BfzS1AAsn_k2BEm2HaCP_M8vws",
        ),
    ];
    // ...and with SINGLEPAGE_AUTH_SECRET=fixture-explicit-secret.
    const EXPLICIT: (&str, &str) = (
        "demo",
        "8d8e703f-e29b-4aec-8500-86dbb83582db.y-E82kD917hE5NseBvtQl9KEAtMSzgwfPjRp3b5zeHM",
    );

    fn derived() -> String {
        crate::config::auth_secret(None, "fixture-admin-token")
    }

    #[test]
    fn known_cookies_verify_and_sign_identically() {
        let secret = derived();
        for (site, cookie) in DERIVED {
            let (uuid, _) = cookie.split_once('.').expect("dot");
            assert_eq!(verify(&secret, site, cookie).as_deref(), Some(uuid));
            assert_eq!(sign(&secret, site, uuid), cookie);
        }
        let explicit =
            crate::config::auth_secret(Some("fixture-explicit-secret"), "fixture-admin-token");
        let (site, cookie) = EXPLICIT;
        assert!(verify(&explicit, site, cookie).is_some());
        assert_eq!(verify(&secret, site, cookie), None);
        // Bound to the site.
        assert_eq!(verify(&secret, "my-site-2", DERIVED[0].1), None);
    }

    #[test]
    fn verify_rejects_malformed() {
        let secret = derived();
        let (site, good) = DERIVED[0];
        let (uuid, sig) = good.split_once('.').expect("dot");
        for bad in [
            "".to_owned(),
            uuid.to_owned(),
            format!(".{sig}"),
            format!("{good}.extra"),
            format!("{uuid}.{}", &sig[1..]),
            format!("{uuid}.{sig}="),
            format!("{}.{sig}", uuid.replace('4', "5")),
            good.to_uppercase(),
        ] {
            assert_eq!(verify(&secret, site, &bad), None, "{bad:?}");
        }
        // Any correctly signed string is an id (dots included, split at the last).
        assert_eq!(
            verify(&secret, site, &sign(&secret, site, "a.b")).as_deref(),
            Some("a.b")
        );
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(read_cookie(Some("sp_uid=abc"), "sp_uid"), Some("abc"));
        assert_eq!(
            read_cookie(Some("a=1;  sp_uid = x.y ; b=2"), "sp_uid"),
            Some("x.y")
        );
        assert_eq!(
            read_cookie(Some("sp_uidx=1; sp_uid=2"), "sp_uid"),
            Some("2")
        );
        // Sent twice (one planted by another site): neither is trusted.
        assert_eq!(read_cookie(Some("sp_uid=1; sp_uid=2"), "sp_uid"), None);
        assert_eq!(read_cookie(Some("sp_uid=1; a=2; sp_uid=1"), "sp_uid"), None);
        assert_eq!(read_cookie(Some("sp_uid"), "sp_uid"), None);
        assert_eq!(read_cookie(Some("a=b=c"), "a"), Some("b=c"));
        assert_eq!(read_cookie(Some(""), "sp_uid"), None);
        assert_eq!(read_cookie(None, "sp_uid"), None);
        // Across several Cookie headers, a duplicate is still a duplicate.
        assert_eq!(read_cookie(["a=1", "sp_uid=2"], "sp_uid"), Some("2"));
        assert_eq!(read_cookie(["sp_uid=1", "sp_uid=2"], "sp_uid"), None);
    }

    #[test]
    fn resolve_mints_and_keeps() {
        let secret = derived();
        let mut h = HeaderMap::new();
        let fresh = resolve_identity(&secret, &h, "demo", false).expect("rng");
        let c = fresh.set_cookie.clone().expect("minted");
        assert_eq!(
            c,
            format!(
                "sp_uid={}; HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000",
                sign(&secret, "demo", &fresh.id)
            )
        );
        let uuid_shape = |s: &str| {
            s.len() == 36
                && s.as_bytes()[14] == b'4'
                && b"89ab".contains(&s.as_bytes()[19])
                && s.split('-').map(str::len).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        };
        assert!(uuid_shape(&fresh.id), "{}", fresh.id);

        // Two Cookie headers are joined with "; ", so either order is found.
        h.append(header::COOKIE, HeaderValue::from_static("a=1"));
        h.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("sp_uid={}", DERIVED[0].1)).expect("hv"),
        );
        let kept = resolve_identity(&secret, &h, "demo", false).expect("rng");
        assert_eq!(kept.set_cookie, None);
        assert_eq!(kept.id, "4c8075a4-a9ac-47ac-bfa9-31d2c1d85d07");
        // On another site the same cookie is replaced.
        let other = resolve_identity(&secret, &h, "my-site-2", false).expect("rng");
        assert!(other.set_cookie.is_some());
        assert_ne!(other.id, kept.id);
    }

    #[test]
    fn secure_attribute_and_host_prefix() {
        assert_eq!(
            build_set_cookie("v", true),
            "__Host-sp_uid=v; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=34560000"
        );
        assert_eq!(
            build_set_cookie("v", false),
            "sp_uid=v; HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000"
        );
    }

    #[test]
    fn a_planted_cookie_is_not_trusted() {
        let secret = derived();
        let cookies = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::COOKIE, HeaderValue::from_str(v).expect("hv"));
            h
        };
        let valid = sign(&secret, "demo", "victim");
        let planted = sign(&secret, "demo", "attacker");

        // HTTPS reads only the `__Host-` cookie, which no other site can set.
        let h = cookies(&format!("sp_uid={planted}; __Host-sp_uid={valid}"));
        assert_eq!(resolve_identity(&secret, &h, "demo", true).expect("rng").id, "victim");
        let h = cookies(&format!("sp_uid={planted}"));
        assert_ne!(resolve_identity(&secret, &h, "demo", true).expect("rng").id, "attacker");

        // A duplicate (a domain-wide cookie beside the site's own) is ignored:
        // the visitor gets a fresh id, never the planted one.
        let h = cookies(&format!("sp_uid={planted}; sp_uid={valid}"));
        let got = resolve_identity(&secret, &h, "demo", false).expect("rng");
        assert!(got.set_cookie.is_some());
        assert!(got.id != "attacker" && got.id != "victim", "{}", got.id);
    }
}
