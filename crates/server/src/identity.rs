//! Anonymous end-user identity (`src/identity.ts`): the signed `sp_uid` cookie,
//! `/__me` and the per-user KV store `/__me/kv`.
//!
//! Every visitor of a site host gets a stable, unforgeable id with no
//! interaction: a random UUID signed as `HMAC-SHA256(secret, "<site>:<uuid>")`
//! and set as the HttpOnly cookie `sp_uid=<uuid>.<base64url signature>`.
//! Binding the signature to the site stops an id minted on one host being
//! replayed on another. The key is [`crate::Config::auth_secret`], so cookies
//! minted by the Bun server verify here and vice versa.
//!
//! Per-user data lives in the site's KV table under `user:<id>:<key>`, always
//! stored `private` (never broadcast, never visible over `/__kv`). The id comes
//! from the verified cookie, so a visitor can only reach its own namespace.
//!
//! ```text
//! GET    /__me            -> { id }
//! GET    /__me/kv         -> ["key", ...]   (namespace stripped)
//! GET    /__me/kv/<key>   -> stored value (404 "null" if absent)
//! PUT    /__me/kv/<key>   -> store the body (413 over 256 KB, 507 over quota)
//! DELETE /__me/kv/<key>   -> remove the key
//! ```
//!
//! Deliberate difference: a malformed `%` escape in a `/__me/kv/` key is a 400
//! (as for `/__kv`), not the TS's unhandled `URIError` 500.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::config::MAX_KV_VALUE_BYTES;
use crate::http::{self, Res};
use crate::js;
use crate::kv::{KvClass, KvError};
use crate::kv_route::{blocking, read_limited_body};
use crate::state::AppState;

pub const COOKIE_NAME: &str = "sp_uid";
/// Browsers clamp cookie lifetime to 400 days (RFC 6265bis), so that is the
/// practical maximum.
pub const COOKIE_MAX_AGE_SECONDS: u64 = 400 * 24 * 60 * 60;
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

/// `verify`: the id from a cookie value, or `None` if it is malformed, tampered
/// with, or signed for another site. The last `.` separates id and signature
/// (base64url has no dots); an empty id is rejected. Any correctly signed
/// string is accepted as the id, as in the TS.
pub fn verify(secret: &str, site: &str, cookie_value: &str) -> Option<String> {
    let dot = cookie_value.rfind('.').filter(|&d| d > 0)?;
    let (uuid, sig) = (&cookie_value[..dot], &cookie_value[dot + 1..]);
    let expected = signature(secret, site, uuid);
    let ok = sig.len() == expected.len() && bool::from(sig.as_bytes().ct_eq(expected.as_bytes()));
    ok.then(|| uuid.to_owned())
}

/// A header as the Fetch `Headers` object returns it: bytes as Latin-1,
/// repeated headers joined with `sep` (`"; "` for Cookie, `", "` otherwise).
fn header_joined(headers: &HeaderMap, name: header::HeaderName, sep: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter().peekable();
    values.peek()?;
    Some(
        values
            .map(|v| {
                v.as_bytes()
                    .iter()
                    .map(|&b| char::from(b))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(sep),
    )
}

/// `readCookie`: the first `name=value` pair whose trimmed name is `name`
/// (value trimmed). `None` for no header or no such cookie.
pub fn read_cookie<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    let header = header.filter(|h| !h.is_empty())?;
    header.split(';').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        (js::trim(k) == name).then(|| js::trim(v))
    })
}

/// `isHttps`: the first `x-forwarded-proto` entry is exactly `https`. (Without
/// the header, `new URL(req.url).protocol` is always `http:` here: TLS ends at
/// the proxy.)
pub fn is_https(headers: &HeaderMap) -> bool {
    header_joined(
        headers,
        header::HeaderName::from_static("x-forwarded-proto"),
        ", ",
    )
    .is_some_and(|v| js::trim(v.split(',').next().unwrap_or("")) == "https")
}

/// `buildSetCookie`.
pub fn build_set_cookie(headers: &HeaderMap, value: &str) -> String {
    let secure = if is_https(headers) { "; Secure" } else { "" };
    format!(
        "{COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={COOKIE_MAX_AGE_SECONDS}{secure}"
    )
}

/// A random (version 4) UUID, lowercase hyphenated like `crypto.randomUUID()`.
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

/// `resolveIdentity`: verify the request's `sp_uid`, or mint a new id when it
/// is missing, tampered with or signed for another site.
pub fn resolve_identity(
    secret: &str,
    headers: &HeaderMap,
    site: &str,
) -> Result<Identity, getrandom::Error> {
    let cookies = header_joined(headers, header::COOKIE, "; ");
    if let Some(raw) = read_cookie(cookies.as_deref(), COOKIE_NAME).filter(|v| !v.is_empty())
        && let Some(id) = verify(secret, site, raw)
    {
        return Ok(Identity {
            id,
            set_cookie: None,
        });
    }
    let id = random_uuid()?;
    let set_cookie = Some(build_set_cookie(headers, &sign(secret, site, &id)));
    Ok(Identity { id, set_cookie })
}

/// `withCookie`: append the minted cookie, if any, to a response. Not to Bun's
/// error page: a throw skips `withCookie`.
pub fn with_cookie(mut res: Res, identity: &Identity) -> Res {
    if res.extensions().get::<http::Thrown>().is_some() {
        return res;
    }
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

fn storage_error(e: &KvError) -> Res {
    http::internal_error(&format!("me: {e}"))
}

/// `handleMe`: `/__me[/...]` on `site` for the verified user `id`.
pub async fn handle_me(
    state: &AppState,
    site: &str,
    id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
    pathname: &str,
) -> Res {
    if !state.site_dir(site).exists() {
        return http::text(StatusCode::NOT_FOUND, "Unknown site");
    }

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
        return http::text(StatusCode::NOT_FOUND, "Not found");
    };
    let key = if raw_key.is_empty() {
        None
    } else {
        match js::decode_uri_component(raw_key) {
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
                Err(KvError::Quota(_)) => http::json(
                    StatusCode::INSUFFICIENT_STORAGE,
                    r#"{"error":"storage quota exceeded"}"#.to_owned(),
                ),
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

    // Minted by the Bun server (src/index.ts, Bun 1.4) with
    // SINGLEPAGE_APP_TOKEN=fixture-admin-token and no SINGLEPAGE_AUTH_SECRET.
    const BUN_DERIVED: [(&str, &str); 2] = [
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
    const BUN_EXPLICIT: (&str, &str) = (
        "demo",
        "8d8e703f-e29b-4aec-8500-86dbb83582db.y-E82kD917hE5NseBvtQl9KEAtMSzgwfPjRp3b5zeHM",
    );

    fn derived() -> String {
        crate::config::auth_secret(None, "fixture-admin-token")
    }

    #[test]
    fn bun_cookies_verify_and_we_sign_identically() {
        let secret = derived();
        for (site, cookie) in BUN_DERIVED {
            let (uuid, _) = cookie.split_once('.').expect("dot");
            assert_eq!(verify(&secret, site, cookie).as_deref(), Some(uuid));
            assert_eq!(sign(&secret, site, uuid), cookie);
        }
        let explicit =
            crate::config::auth_secret(Some("fixture-explicit-secret"), "fixture-admin-token");
        let (site, cookie) = BUN_EXPLICIT;
        assert!(verify(&explicit, site, cookie).is_some());
        assert_eq!(verify(&secret, site, cookie), None);
        // Bound to the site.
        assert_eq!(verify(&secret, "my-site-2", BUN_DERIVED[0].1), None);
    }

    #[test]
    fn verify_rejects_malformed() {
        let secret = derived();
        let (site, good) = BUN_DERIVED[0];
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
        assert_eq!(read_cookie(Some("sp_uid=1; sp_uid=2"), "sp_uid"), Some("1"));
        assert_eq!(read_cookie(Some("sp_uid"), "sp_uid"), None);
        assert_eq!(read_cookie(Some("a=b=c"), "a"), Some("b=c"));
        assert_eq!(read_cookie(Some(""), "sp_uid"), None);
        assert_eq!(read_cookie(None, "sp_uid"), None);
    }

    #[test]
    fn resolve_mints_and_keeps() {
        let secret = derived();
        let mut h = HeaderMap::new();
        let fresh = resolve_identity(&secret, &h, "demo").expect("rng");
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
            HeaderValue::from_str(&format!("sp_uid={}", BUN_DERIVED[0].1)).expect("hv"),
        );
        let kept = resolve_identity(&secret, &h, "demo").expect("rng");
        assert_eq!(kept.set_cookie, None);
        assert_eq!(kept.id, "4c8075a4-a9ac-47ac-bfa9-31d2c1d85d07");
        // On another site the same cookie is replaced.
        let other = resolve_identity(&secret, &h, "my-site-2").expect("rng");
        assert!(other.set_cookie.is_some());
        assert_ne!(other.id, kept.id);
    }

    #[test]
    fn secure_attribute() {
        let mut h = HeaderMap::new();
        assert!(!is_https(&h));
        for (v, secure) in [
            ("https", true),
            (" https , http", true),
            ("http", false),
            ("HTTPS", false),
            ("", false),
            (",https", false),
        ] {
            h.insert("x-forwarded-proto", HeaderValue::from_str(v).expect("hv"));
            assert_eq!(is_https(&h), secure, "{v:?}");
            assert_eq!(build_set_cookie(&h, "v").ends_with("; Secure"), secure);
        }
    }
}
