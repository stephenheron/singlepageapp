//! A gate that lets in only holders of a link: what keeps a preview
//! ([`crate::preview`]) and a private site ([`crate::access`]) private.
//!
//! ```text
//! GET /any/path?<param>=<token>  -> 303 to /any/path, Set-Cookie: <cookie>=<token>
//! any request with a valid cookie -> served as usual
//! anything else                   -> denied (each gate words its own refusal)
//! ```
//!
//! The token is `base64url(HMAC-SHA256(auth_secret, "<tag>\0<name>\0<generation>"))`,
//! where the generation is a counter in the site's meta. Nothing secret is
//! stored, and bumping the counter (`rotate`) invalidates every earlier link
//! and cookie at once. The cookie holds the token itself: host-only,
//! `HttpOnly`, `SameSite=Lax`, and on HTTPS `__Host-` prefixed and `Secure`
//! (as for [`crate::identity`], so no sibling site can set it).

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

/// How long a gate cookie lasts.
pub const COOKIE_MAX_AGE_SECONDS: i64 = 30 * 24 * 60 * 60;

/// One kind of link: its token's domain tag, where the token travels, and
/// where its generation is kept.
pub struct LinkGate {
    /// Domain-separates this gate's tokens from every other HMAC of the secret.
    pub tag: &'static str,
    /// The query parameter a link carries its token in.
    pub param: &'static str,
    /// The cookie's name over plain HTTP.
    pub cookie: &'static str,
    /// The cookie's name over HTTPS.
    pub secure_cookie: &'static str,
    /// Meta key (on the live site) holding the token generation.
    pub generation_meta: &'static str,
    /// Whether `Authorization: Bearer <token>` also gets in (for scripts).
    pub accepts_bearer: bool,
}

/// What [`LinkGate::check`] decided.
pub enum Verdict {
    /// Let the request through.
    Allow,
    /// Send this instead: the redirect that sets the cookie, or a 500.
    Respond(Res),
    /// No valid token: the caller sends its refusal.
    Deny,
}

impl LinkGate {
    pub fn cookie_name(&self, https: bool) -> &'static str {
        if https {
            self.secure_cookie
        } else {
            self.cookie
        }
    }

    /// The token for `name` at `generation`.
    pub fn token(&self, secret: &str, name: &str, generation: u64) -> String {
        // HMAC accepts keys of any length, so this cannot fail.
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
            return String::new();
        };
        mac.update(self.tag.as_bytes());
        mac.update(b"\0");
        mac.update(name.as_bytes());
        mac.update(b"\0");
        mac.update(generation.to_string().as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    /// The site's current generation (0 until the first rotation).
    pub fn generation(&self, storage: &Storage, name: &str) -> Result<u64, StorageError> {
        Ok(storage
            .meta_get(name, self.generation_meta)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Bump the generation: every earlier link and cookie stops working.
    pub fn rotate(&self, storage: &Storage, name: &str) -> Result<u64, StorageError> {
        let g = self.generation(storage, name)? + 1;
        storage.meta_set(name, self.generation_meta, &g.to_string())?;
        Ok(g)
    }

    /// The current token, after rotating if `rotate`.
    pub fn current_token(
        &self,
        storage: &Storage,
        secret: &str,
        name: &str,
        rotate: bool,
    ) -> Result<String, StorageError> {
        let g = if rotate {
            self.rotate(storage, name)?
        } else {
            self.generation(storage, name)?
        };
        Ok(self.token(secret, name, g))
    }

    /// Gate a request to `name`'s site.
    pub async fn check(
        &'static self,
        state: &AppState,
        name: &str,
        url: &Url,
        headers: &HeaderMap,
        https: bool,
    ) -> Verdict {
        let expected = {
            let (storage, secret, n) = (
                state.storage().clone(),
                state.config().auth_secret.clone(),
                name.to_owned(),
            );
            match blocking(move || {
                self.generation(&storage, &n)
                    .map(|g| self.token(&secret, &n, g))
            })
            .await
            {
                Ok(t) => t,
                Err(e) => {
                    return Verdict::Respond(http::internal_error(&format!("{}: {e}", self.tag)));
                }
            }
        };
        let valid = |t: &str| !t.is_empty() && secret_equals(t, &expected);

        let offered = url
            .query_pairs()
            .find(|(k, _)| k == self.param)
            .map(|(_, v)| v.into_owned());
        if let Some(offered) = offered {
            if !valid(&offered) {
                return Verdict::Deny;
            }
            return Verdict::Respond(self.set_cookie_redirect(url, &offered, https));
        }

        if self.accepts_bearer && crate::api::bearer(headers).is_some_and(valid) {
            return Verdict::Allow;
        }
        let cookies = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok());
        match read_cookie(cookies, self.cookie_name(https)) {
            Some(t) if valid(t) => Verdict::Allow,
            _ => Verdict::Deny,
        }
    }

    /// 303 to the same URL without the token, setting the cookie.
    fn set_cookie_redirect(&self, url: &Url, token: &str, https: bool) -> Res {
        let cookie = Cookie::build((self.cookie_name(https), token.to_owned()))
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(https)
            .path("/")
            .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECONDS))
            .to_string();
        let mut res = http::text(StatusCode::SEE_OTHER, "");
        let headers = res.headers_mut();
        if let (Ok(loc), Ok(c)) = (
            HeaderValue::from_str(&without_param(url, self.param)),
            HeaderValue::from_str(&cookie),
        ) {
            headers.insert(header::LOCATION, loc);
            headers.insert(header::SET_COOKIE, c);
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        res
    }
}

/// Add `X-Robots-Tag: noindex`.
pub fn noindex(mut res: Res) -> Res {
    res.headers_mut()
        .insert("x-robots-tag", HeaderValue::from_static("noindex"));
    res
}

/// The URL without its `param`, as an origin-form target.
fn without_param(url: &Url, param: &str) -> String {
    let rest: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != param)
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

#[cfg(test)]
mod tests {
    use super::*;

    const A: LinkGate = LinkGate {
        tag: "a",
        param: "__a",
        cookie: "a",
        secure_cookie: "__Host-a",
        generation_meta: "a_generation",
        accepts_bearer: false,
    };
    const B: LinkGate = LinkGate { tag: "b", ..A };

    #[test]
    fn tokens_are_bound_to_tag_site_and_generation() {
        let t = A.token("s", "shop", 0);
        assert_eq!(t.len(), 43);
        assert_eq!(t, A.token("s", "shop", 0));
        assert_ne!(t, A.token("s", "shop", 1));
        assert_ne!(t, A.token("s", "shoe", 0));
        assert_ne!(t, A.token("other", "shop", 0));
        assert_ne!(t, B.token("s", "shop", 0));
    }

    #[test]
    fn redirect_target_drops_only_the_token() {
        let u = |s: &str| Url::parse(s).expect("url");
        assert_eq!(without_param(&u("http://h/a/b?__p=x"), "__p"), "/a/b");
        assert_eq!(
            without_param(&u("http://h/?a=1&__p=x&b=two%20words"), "__p"),
            "/?a=1&b=two+words"
        );
        assert_eq!(without_param(&u("http://h/p?__p"), "__p"), "/p");
    }
}
