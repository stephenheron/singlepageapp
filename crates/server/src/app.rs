//! Request dispatch: the `fetch` handler of `src/index.ts`, route for route and
//! in the same order. Everything goes through one fallback handler because Bun
//! routes on path and Host only (any method reaches any route).

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, Version, header};
use url::Url;

use crate::http::{self, Res};
use crate::identity::{self, Identity};
use crate::ratelimit::{self, Category};
use crate::reserved::{self, Reserved};
use crate::state::AppState;
use crate::{apex, api, events, functions, inject, kv_route, sites, static_files};

pub fn router(state: AppState) -> Router {
    // Body extractors added in later phases inherit the global cap (axum's own
    // default is 2 MB). Oversized declared lengths never get this far.
    let limit = usize::try_from(state.config().max_body_bytes).unwrap_or(usize::MAX);
    Router::new()
        .fallback(dispatch)
        .with_state(state)
        .layer(DefaultBodyLimit::max(limit))
}

async fn dispatch(State(state): State<AppState>, req: Request) -> Res {
    let is_head = req.method() == Method::HEAD;
    let res = route(&state, req).await;
    if is_head { http::finish_head(res) } else { res }
}

async fn route(state: &AppState, req: Request) -> Res {
    let (mut parts, body) = req.into_parts();
    // --- What Bun.serve rejects before the fetch handler runs. ---
    // maxRequestBodySize: a declared length over the cap is refused unread.
    // (A chunked body is only limited when a handler reads it.)
    if content_length(&parts.headers).is_some_and(|n| n > state.config().max_body_bytes) {
        return http::reject_and_close(StatusCode::PAYLOAD_TOO_LARGE);
    }
    // HTTP/1.1 requires Host; Bun's parser answers a bare 400.
    if parts.version == Version::HTTP_11 && !parts.headers.contains_key(header::HOST) {
        return http::reject_and_close(StatusCode::BAD_REQUEST);
    }
    // `*` and authority-form targets: likewise a parser-level 400 in Bun.
    let Some(target) = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .filter(|t| t.starts_with('/'))
    else {
        return http::reject_and_close(StatusCode::BAD_REQUEST);
    };
    // `new URL(req.url)` is the handler's first statement; when it throws (no
    // usable Host) every route, /up included, is a 500.
    let parsed = parts
        .headers
        .get(header::HOST)
        .and_then(|h| bun_host(h.as_bytes()))
        .and_then(|host| Some((host, Url::parse(&format!("http://{host}{target}")).ok()?)));
    let Some((host, url)) = parsed else {
        return http::internal_error(&format!("TypeError: Invalid URL ({target})"));
    };
    let method = &parts.method;
    let headers = &parts.headers;
    let pathname = url.path();

    // Liveness/readiness probe (kamal-proxy health check, uptime monitors).
    if pathname == "/up" {
        return http::text(StatusCode::OK, "ok");
    }

    // Management API, before host-based routing.
    if pathname.starts_with("/api/") {
        return api::handle_api(state, method, &url, headers, body).await;
    }

    // On-demand TLS gate for Caddy (`ask`): host-agnostic, so before site routing.
    if pathname == "/internal/allow_domain" {
        let domain = url
            .query_pairs()
            .find(|(k, _)| k == "domain")
            .map(|(_, v)| v.into_owned());
        return if sites::is_known_host(state, domain.as_deref()) {
            http::text(StatusCode::OK, "ok")
        } else {
            http::text(StatusCode::NOT_FOUND, "unknown host")
        };
    }

    let Some(site) = sites::site_from_host(state, Some(host)) else {
        // No subdomain: the apex listing page, or a host that isn't ours.
        let hostname = sites::strip_port(host);
        return if hostname == state.config().base_domain || hostname.is_empty() {
            apex::apex_response(state, headers).await
        } else {
            http::text(StatusCode::NOT_FOUND, "Unknown host")
        };
    };

    // The site has a primary custom domain and this isn't it: page loads go there.
    if let Some(redirect) = sites::canonical_redirect(state, method, &url, host, &site) {
        return redirect;
    }

    // Per-site event stream; answered before identity (an upgrade carries no
    // cookie). As in the TS there is no existence check: any site host upgrades.
    if pathname == events::EVENTS_PATH {
        return events_upgrade(state, &site, &mut parts).await;
    }

    // The visitor identity (signed `sp_uid` cookie), minted on first contact
    // and appended to whatever the routes below answer, including for a site
    // that doesn't exist.
    let identity = match identity::resolve_identity(&state.config().auth_secret, headers, &site) {
        Ok(i) => i,
        Err(e) => return http::internal_error(&format!("identity: {e}")),
    };
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(a)| *a);
    let res = site_route(state, &site, method, &url, headers, peer, body, &identity).await;
    identity::with_cookie(res, &identity)
}

/// The per-client token bucket for `category` (`rateLimited`): `Some(429)`
/// when this client IP has exhausted it on this site.
fn rate_limited(
    state: &AppState,
    category: Category,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    site: &str,
) -> Option<Res> {
    let limits = &state.config().rate_limits;
    let limit = match category {
        Category::Fn => limits.r#fn,
        Category::Write => limits.write,
    };
    let key = format!(
        "{}:{}:{site}",
        category.as_str(),
        ratelimit::client_ip(headers, peer)
    );
    (!state.rate_limiter().allow(&key, limit.rps, limit.burst)).then(ratelimit::limited_response)
}

/// Routes that answer on a resolved site host (`withCookie(...)` in the TS).
#[allow(clippy::too_many_arguments)]
async fn site_route(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    body: Body,
    identity: &Identity,
) -> Res {
    let pathname = url.path();
    // PUT/DELETE draw from the "write" bucket on the KV routes below.
    let is_write = method == Method::PUT || method == Method::DELETE;
    match reserved::classify(pathname) {
        Some(Reserved::Me) => {
            // `startsWith("/__me/kv")`, so `/__me/kvx` writes count too (as in the TS).
            if is_write
                && pathname.starts_with("/__me/kv")
                && let Some(limited) = rate_limited(state, Category::Write, headers, peer, site)
            {
                return limited;
            }
            identity::handle_me(state, site, &identity.id, method, headers, body, pathname).await
        }
        Some(Reserved::Kv) => {
            if is_write
                && let Some(limited) = rate_limited(state, Category::Write, headers, peer, site)
            {
                return limited;
            }
            let raw_key = pathname.strip_prefix("/__kv/");
            kv_route::handle_kv(state, site, method, headers, body, raw_key).await
        }
        _ if pathname == inject::INJECT_PATH => inject::serve_inject_script(method, headers),
        Some(Reserved::Fn) => {
            // Each request drives a sandbox run: every method is limited,
            // before the site's existence is checked.
            if let Some(limited) = rate_limited(state, Category::Fn, headers, peer, site) {
                return limited;
            }
            functions::handle_fn(state, site, method, url, headers, body, &identity.id).await
        }
        None => static_files::serve_static(state, site, method, headers, pathname).await,
    }
}

/// `/__events`: upgrade to a WebSocket, or Bun's 426 when the request isn't a
/// WebSocket handshake (`server.upgrade` declined).
async fn events_upgrade(state: &AppState, site: &str, parts: &mut Parts) -> Res {
    let Ok(ws) = WebSocketUpgrade::from_request_parts(parts, &()).await else {
        return http::text(StatusCode::UPGRADE_REQUIRED, "expected websocket");
    };
    // Registered before the 101 is sent, so a frame broadcast right after the
    // client sees the socket open is never missed. A failed upgrade drops the
    // registration (and with it the subscriber entry).
    let registration = state.events().register(site);
    ws.max_message_size(events::MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| events::run_socket(socket, registration))
}

/// A valid `Content-Length` (hyper has already rejected malformed ones).
fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// The Host header as Bun uses it to build `req.url`. Bun discards a Host
/// containing anything outside this set (measured byte by byte against Bun
/// 1.4), which makes `new URL` throw; everything kept is then validated by the
/// WHATWG parser (port range, brackets, percent-escapes).
fn bun_host(raw: &[u8]) -> Option<&str> {
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || b"!$&'()*+,-.;=_~:[]%".contains(b);
    if raw.is_empty() || !raw.iter().all(allowed) {
        return None;
    }
    std::str::from_utf8(raw).ok()
}
