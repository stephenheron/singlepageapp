//! Who may see a preview (`preview--<name>.<BASE_DOMAIN>`).
//!
//! A preview is unfinished work whose server code runs with the live site's
//! `.env`, so it is not public. Its owner mints a link
//! (`POST /api/sites/<name>/preview/link`) carrying an access token:
//!
//! ```text
//! GET /any/path?__preview=<token>  -> 303 to /any/path, Set-Cookie: sp_preview=<token>
//! any request with a valid cookie  -> served as usual
//! anything else                    -> 401
//! ```
//!
//! The token is `base64url(HMAC-SHA256(auth_secret, "preview\0<name>\0<generation>"))`,
//! where the generation is a counter in the site's meta. Nothing secret is
//! stored, and bumping the counter (`rotate`) invalidates every earlier link
//! and cookie at once. The cookie holds the token itself: host-only,
//! `HttpOnly`, `SameSite=Lax`, and on HTTPS `__Host-sp_preview` and `Secure`
//! (as for [`crate::identity`], so no sibling site can set it).
//!
//! Every preview response, the 401 included, carries `X-Robots-Tag: noindex`.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use base64::Engine;
use cookie::{Cookie, SameSite};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use url::Url;

use crate::api::secret_equals;
use crate::http::{self, Res};
use crate::identity::read_cookie;
use crate::kv_route::blocking;
use crate::state::AppState;
use crate::storage::{Storage, StorageError};

/// The query parameter a preview link carries its token in.
pub const TOKEN_PARAM: &str = "__preview";
/// The cookie's name over plain HTTP.
pub const COOKIE_NAME: &str = "sp_preview";
/// The cookie's name over HTTPS.
pub const SECURE_COOKIE_NAME: &str = "__Host-sp_preview";
/// How long a preview cookie lasts.
pub const COOKIE_MAX_AGE_SECONDS: i64 = 30 * 24 * 60 * 60;
/// Meta key (on the live site) holding the token generation.
pub const GENERATION_META: &str = "preview_generation";

fn cookie_name(https: bool) -> &'static str {
    if https { SECURE_COOKIE_NAME } else { COOKIE_NAME }
}

/// The access token for `name`'s preview at `generation`.
pub fn token(secret: &str, name: &str, generation: u64) -> String {
    // HMAC accepts keys of any length, so this cannot fail.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(b"preview\0");
    mac.update(name.as_bytes());
    mac.update(b"\0");
    mac.update(generation.to_string().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The site's current token generation (0 until the first rotation).
pub fn generation(storage: &Storage, name: &str) -> Result<u64, StorageError> {
    Ok(storage
        .meta_get(name, GENERATION_META)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// The current token, after bumping the generation if `rotate`.
pub fn current_token(
    storage: &Storage,
    secret: &str,
    name: &str,
    rotate: bool,
) -> Result<String, StorageError> {
    let mut g = generation(storage, name)?;
    if rotate {
        g += 1;
        storage.meta_set(name, GENERATION_META, &g.to_string())?;
    }
    Ok(token(secret, name, g))
}

/// Add `X-Robots-Tag: noindex` to a preview response.
pub fn noindex(mut res: Res) -> Res {
    res.headers_mut()
        .insert("x-robots-tag", HeaderValue::from_static("noindex"));
    res
}

fn denied() -> Res {
    let mut res = http::error(
        StatusCode::UNAUTHORIZED,
        "this preview is private: open it with the link from `singlepage preview url`",
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The URL without its [`TOKEN_PARAM`], as an origin-form target.
fn without_token(url: &Url) -> String {
    let rest: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != TOKEN_PARAM)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut target = url.path().to_owned();
    if !rest.is_empty() {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(rest)
            .finish();
        target.push('?');
        target.push_str(&query);
    }
    target
}

/// Gate a request to `name`'s preview: `None` lets it through, `Some` is the
/// response to send instead (the redirect that sets the cookie, or a 401).
pub async fn gate(
    state: &AppState,
    name: &str,
    url: &Url,
    headers: &HeaderMap,
    https: bool,
) -> Option<Res> {
    let expected = {
        let (storage, secret, n) = (
            state.storage().clone(),
            state.config().auth_secret.clone(),
            name.to_owned(),
        );
        match blocking(move || generation(&storage, &n).map(|g| token(&secret, &n, g))).await {
            Ok(t) => t,
            Err(e) => return Some(http::internal_error(&format!("preview: {e}"))),
        }
    };
    let valid = |t: &str| !t.is_empty() && secret_equals(t, &expected);

    let offered = url
        .query_pairs()
        .find(|(k, _)| k == TOKEN_PARAM)
        .map(|(_, v)| v.into_owned());
    if let Some(offered) = offered {
        if !valid(&offered) {
            return Some(denied());
        }
        let cookie = Cookie::build((cookie_name(https), offered))
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(https)
            .path("/")
            .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECONDS))
            .to_string();
        let mut res = http::text(StatusCode::SEE_OTHER, "");
        let headers = res.headers_mut();
        if let (Ok(loc), Ok(c)) = (
            HeaderValue::from_str(&without_token(url)),
            HeaderValue::from_str(&cookie),
        ) {
            headers.insert(header::LOCATION, loc);
            headers.insert(header::SET_COOKIE, c);
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        return Some(res);
    }

    let cookies = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok());
    match read_cookie(cookies, cookie_name(https)) {
        Some(t) if valid(t) => None,
        _ => Some(denied()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_bound_to_site_and_generation() {
        let t = token("s", "shop", 0);
        assert_eq!(t.len(), 43);
        assert_eq!(t, token("s", "shop", 0));
        assert_ne!(t, token("s", "shop", 1));
        assert_ne!(t, token("s", "shoe", 0));
        assert_ne!(t, token("other", "shop", 0));
    }

    #[test]
    fn redirect_target_drops_only_the_token() {
        let u = |s: &str| Url::parse(s).expect("url");
        assert_eq!(without_token(&u("http://h/a/b?__preview=x")), "/a/b");
        assert_eq!(
            without_token(&u("http://h/?a=1&__preview=x&b=two%20words")),
            "/?a=1&b=two+words"
        );
        assert_eq!(without_token(&u("http://h/p?__preview")), "/p");
    }
}
