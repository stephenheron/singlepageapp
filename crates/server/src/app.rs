//! Request dispatch. Everything goes through one fallback handler that routes
//! on the Host header and path; each route checks its own methods.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, Version, header};
use url::Url;

use crate::access::{self, Mode};
use crate::events::Refused;
use crate::http::{self, Res};
use crate::identity::{self, Identity};
use crate::proxy::{self, Client};
use crate::ratelimit::{self, Category};
use crate::reserved::{self, Reserved};
use crate::routes::Target;
use crate::state::AppState;
use crate::{
    apex, api, events, functions, inject, kv_route, link_gate, preview, sites, static_files,
};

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
    route(&state, req).await
}

async fn route(state: &AppState, req: Request) -> Res {
    let (parts, body) = req.into_parts();
    // HTTP/1.1 requires Host.
    if parts.version == Version::HTTP_11 && !parts.headers.contains_key(header::HOST) {
        return http::reject_and_close(StatusCode::BAD_REQUEST, "missing Host header");
    }
    // Only origin-form targets (`/path?query`); not `*` or absolute/authority forms.
    let Some(target) = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .filter(|t| t.starts_with('/'))
    else {
        return http::reject_and_close(StatusCode::BAD_REQUEST, "unsupported request target");
    };
    // The URL normalises the path (dot segments) and splits the query; the
    // Host must be a plain `host[:port]`.
    let parsed = parts
        .headers
        .get(header::HOST)
        .and_then(|h| valid_host(h.as_bytes()))
        .and_then(|host| Some((host, Url::parse(&format!("http://{host}{target}")).ok()?)));
    let Some((host, url)) = parsed.map(|(h, u)| (h.to_owned(), u)) else {
        return http::error(StatusCode::BAD_REQUEST, "invalid Host header");
    };
    let host = host.as_str();
    // A declared length over the cap is refused unread (a chunked body is
    // limited when a handler reads it), except for an object upload, whose
    // handler enforces the per-object cap. Checked on the normalised path.
    let uncapped = url.path().starts_with("/api/")
        && api::match_route(&parts.method, url.path())
            .is_some_and(|r| r.uncapped_body(&parts.method));
    if !uncapped
        && content_length(&parts.headers).is_some_and(|n| n > state.config().max_body_bytes)
    {
        return http::reject_and_close(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
    }
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(a)| *a);
    let client = proxy::client(&parts.headers, peer, &state.config().trusted_proxies);
    let method = &parts.method;
    let headers = &parts.headers;
    let pathname = url.path();

    // Liveness/readiness probe (kamal-proxy health check, uptime monitors).
    if pathname == "/up" {
        if method != Method::GET && method != Method::HEAD {
            return http::get_or_head_only();
        }
        return http::text(StatusCode::OK, "ok");
    }

    // Management API, before host-based routing.
    if pathname.starts_with("/api/") {
        return api::handle_api(state, method, &url, headers, client.https, body).await;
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
            http::error(StatusCode::NOT_FOUND, "unknown host")
        };
    }

    let Some(site) = sites::site_from_host(state, Some(host)) else {
        // No subdomain: the apex listing page, or a host that isn't ours.
        let hostname = sites::strip_port(host);
        return if hostname == state.config().base_domain || hostname.is_empty() {
            apex::apex_response(state, headers, client.https).await
        } else {
            http::error(StatusCode::NOT_FOUND, "unknown host")
        };
    };

    // A subdomain with no site behind it: nothing below applies, and no
    // identity is minted for it.
    if !sites::site_exists(state, &site) {
        return http::error(StatusCode::NOT_FOUND, "unknown site");
    }

    // The site has a primary custom domain and this isn't it: page loads go
    // there. Before the gates, so a link opened on the subdomain arrives at
    // the primary domain with its token, and the cookie lands on the host the
    // visitor stays on.
    if let Some(redirect) = sites::canonical_redirect(state, method, &url, host, &site) {
        return redirect;
    }

    // A preview: only holders of its link get in, and nothing of it is indexed.
    let key = sites::SiteKey::parse(&site);
    if key.preview {
        if let Some(res) = preview::gate(state, key.name, &url, headers, client.https).await {
            return link_gate::noindex(res);
        }
        let res = serve_site(state, &site, &url, client, parts, body).await;
        return link_gate::noindex(res);
    }
    // A private site: the same, with its own link.
    if state.access().mode(&site) == Mode::Link {
        if let Some(res) = access::gate(state, &site, &url, headers, client.https).await {
            return access::mark_private(res);
        }
        let res = serve_site(state, &site, &url, client, parts, body).await;
        return access::mark_private(res);
    }
    serve_site(state, &site, &url, client, parts, body).await
}

/// Everything an existing site's host answers, once it may be served.
async fn serve_site(
    state: &AppState,
    site: &str,
    url: &Url,
    client: Client,
    mut parts: Parts,
    body: Body,
) -> Res {
    let method = &parts.method;
    let headers = &parts.headers;
    let pathname = url.path();
    let site = site.to_owned();

    // Per-site event stream; answered before identity (the socket needs no
    // cookie).
    if pathname == events::EVENTS_PATH {
        return events_upgrade(state, &site, client, &mut parts).await;
    }

    // The visitor identity (signed `sp_uid` cookie): a visitor without a
    // valid one gets a new id, and its cookie goes on whatever the site's
    // routes answer, errors included.
    let secret = &state.config().auth_secret;
    let identity = match identity::resolve_identity(secret, headers, &site, client.https) {
        Ok(i) => i,
        Err(e) => return http::internal_error(&format!("identity: {e}")),
    };
    let res = site_route(state, &site, method, url, headers, client, body, &identity).await;
    identity::with_cookie(res, &identity)
}

/// The per-client token bucket for `category`: `Some(429)` when this client
/// IP has exhausted it on this site.
fn rate_limited(state: &AppState, category: Category, client: Client, site: &str) -> Option<Res> {
    let limits = &state.config().rate_limits;
    let limit = match category {
        Category::Fn => limits.r#fn,
        Category::Write => limits.write,
    };
    let ip = client
        .ip
        .map_or_else(|| "unknown".to_owned(), |ip| ip.to_string());
    let key = format!("{}:{ip}:{site}", category.as_str());
    (!state.rate_limiter().allow(&key, limit)).then(ratelimit::limited_response)
}

/// Routes that answer on an existing site's host.
#[allow(clippy::too_many_arguments)]
async fn site_route(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    client: Client,
    body: Body,
    identity: &Identity,
) -> Res {
    let pathname = url.path();
    // PUT/DELETE draw from the "write" bucket on the KV routes below.
    let is_write = method == Method::PUT || method == Method::DELETE;
    match reserved::classify(pathname) {
        Some(Reserved::Me) => {
            // Writes anywhere under `/__me/kv` draw from the write bucket.
            if is_write
                && pathname.starts_with("/__me/kv")
                && let Some(limited) = rate_limited(state, Category::Write, client, site)
            {
                return limited;
            }
            identity::handle_me(state, site, &identity.id, method, headers, body, pathname).await
        }
        Some(Reserved::Kv) => {
            if is_write && let Some(limited) = rate_limited(state, Category::Write, client, site) {
                return limited;
            }
            let raw_key = pathname.strip_prefix("/__kv/");
            kv_route::handle_kv(state, site, method, headers, body, raw_key).await
        }
        _ if pathname == inject::INJECT_PATH => inject::serve_inject_script(method, headers),
        Some(Reserved::Files) => {
            crate::files_route::handle_files(state, site, method, url, headers).await
        }
        Some(Reserved::Fn) => {
            // Each request drives a sandbox run: every method is limited,
            // before the site's existence is checked.
            if let Some(limited) = rate_limited(state, Category::Fn, client, site) {
                return limited;
            }
            functions::handle_fn(state, site, method, url, headers, body, &identity.id).await
        }
        None => {
            site_path(
                state,
                site,
                method,
                url,
                headers,
                client,
                body,
                &identity.id,
            )
            .await
        }
    }
}

/// One of the site's own paths: a file in `public/` (GET and HEAD), else the
/// site's route for the path (a file, a server function or a redirect), else
/// its `404.html`.
#[allow(clippy::too_many_arguments)]
async fn site_path(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    client: Client,
    body: Body,
    user_id: &str,
) -> Res {
    let reads = method == Method::GET || method == Method::HEAD;
    if reads && let Some(res) = static_files::serve_static(state, site, method, headers, url).await
    {
        return res;
    }
    let routes = state.routes().get(site, &state.site_dir(site)).await;
    match routes.find(url.path()) {
        Some(Target::Redirect { location, status }) => {
            let mut res = Res::new(Body::empty());
            *res.status_mut() = *status;
            res.headers_mut().insert(header::LOCATION, location.clone());
            return res;
        }
        Some(Target::Function(script)) => {
            if let Some(limited) = rate_limited(state, Category::Fn, client, site) {
                return limited;
            }
            return functions::handle_route(
                state, site, script, method, url, headers, body, user_id,
            )
            .await;
        }
        Some(Target::File(rel)) if reads => {
            if let Some(res) =
                static_files::serve_public_file(state, site, rel, method, headers).await
            {
                return res;
            }
        }
        _ => {}
    }
    if !reads {
        return http::get_or_head_only();
    }
    match static_files::not_found_page(state, site, method).await {
        Some(page) => page,
        None => http::error(StatusCode::NOT_FOUND, "not found"),
    }
}

/// `/__events`: upgrade to a WebSocket. 426 when the request isn't a
/// WebSocket handshake, 403 from a page of another origin, 429 / 503 over the
/// per-address / per-site socket caps.
async fn events_upgrade(state: &AppState, site: &str, client: Client, parts: &mut Parts) -> Res {
    let Ok(ws) = WebSocketUpgrade::from_request_parts(parts, &()).await else {
        let mut res = http::error(StatusCode::UPGRADE_REQUIRED, "expected a WebSocket upgrade");
        res.headers_mut().insert(
            header::UPGRADE,
            axum::http::HeaderValue::from_static("websocket"),
        );
        return res;
    };
    if !origin_allowed(state, site, &parts.headers) {
        return http::error(StatusCode::FORBIDDEN, "origin not allowed");
    }
    // Registered before the 101 is sent, so a frame broadcast right after the
    // client sees the socket open is never missed. A failed upgrade drops the
    // registration (and with it the subscriber entry).
    let registration = match state.events().register(site, client.ip) {
        Ok(r) => r,
        Err(Refused::TooManyFromAddress) => {
            return http::error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many event connections from this address",
            );
        }
        Err(Refused::SiteFull) => {
            return http::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many event connections for this site",
            );
        }
    };
    ws.max_message_size(events::MAX_TRANSPORT_MESSAGE_BYTES)
        .max_frame_size(events::MAX_TRANSPORT_MESSAGE_BYTES)
        .on_upgrade(move |socket| events::run_socket(socket, registration))
}

/// A browser sends `Origin` with every WebSocket handshake; it must be a page
/// of this same site: one of its hosts (`<site>.<BASE_DOMAIN>` on any port, or
/// an active custom domain) over http or https. Without `Origin` the client
/// is not a browser page (no cross-site risk) and is allowed.
fn origin_allowed(state: &AppState, site: &str, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(url) = origin.to_str().ok().and_then(|o| Url::parse(o).ok()) else {
        return false; // includes the opaque origin `null`
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    sites::site_from_host(state, Some(host)).as_deref() == Some(site)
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

/// The Host header if it is a non-empty `host[:port]` authority with no
/// userinfo (the URL parser then checks the host and port range).
fn valid_host(raw: &[u8]) -> Option<&str> {
    let host = std::str::from_utf8(raw)
        .ok()
        .filter(|h| !h.is_empty() && !h.contains('@'))?;
    host.parse::<axum::http::uri::Authority>().ok()?;
    Some(host)
}
