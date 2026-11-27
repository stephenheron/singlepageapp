//! Who may see a preview (`preview--<name>.<BASE_DOMAIN>`).
//!
//! A preview is unfinished work whose server code runs with the live site's
//! `.env`, so it is not public. Its owner mints a link
//! (`POST /api/sites/<name>/preview/link`); the [`LinkGate`] turns it into a
//! cookie and refuses everyone else with a 401. Every preview response, the
//! 401 included, carries `X-Robots-Tag: noindex`.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use url::Url;

use crate::http::{self, Res};
use crate::link_gate::{LinkGate, Verdict};
use crate::state::AppState;

/// The preview's link gate. The cookie is `sp_preview` (`__Host-sp_preview`
/// on HTTPS) and the token parameter `__preview`.
pub static GATE: LinkGate = LinkGate {
    tag: "preview",
    param: "__preview",
    cookie: "sp_preview",
    secure_cookie: "__Host-sp_preview",
    generation_meta: "preview_generation",
    accepts_bearer: false,
};

fn denied() -> Res {
    let mut res = http::error(
        StatusCode::UNAUTHORIZED,
        "this preview is private: open it with the link from `singlepage preview url`",
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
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
    match GATE.check(state, name, url, headers, https).await {
        Verdict::Allow => None,
        Verdict::Respond(res) => Some(res),
        Verdict::Deny => Some(denied()),
    }
}
