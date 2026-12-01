//! Server functions, `/__fn[/...]`: a request to `/__fn/<rest>` runs the
//! default export of `sites/<site>/server/<rest>.js` in the sandbox with a
//! plain request object, and turns what it returns into the response.
//!
//! A route in the site's `singlepage.json` can put a function at one of the
//! site's own paths as well ([`handle_route`]).
//!
//! Paths that normalise outside `server/` and paths containing a NUL are a
//! 404; malformed percent-encoding is a 400 (see
//! [`singlepage_sandbox::fn_relpath`]).

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use serde_json::value::RawValue;
use singlepage_sandbox::{FnPathError, Reply, RunOptions, RunResult, fn_relpath};
use url::Url;

use crate::http::{self, Res};
use crate::inject::INJECT_PATH;
use crate::kv_route::read_body_capped;
use crate::state::AppState;
use crate::static_files::inject_client;
use crate::stats::Kind;

/// Wall-clock budget per request (`SERVER_DEADLINE_MS`): allows slow outbound fetches.
pub const SERVER_DEADLINE: Duration = Duration::from_secs(60);

/// Run the site's handler for this `/__fn` request. `user_id`
/// is the verified visitor id (`ctx.user.id`); the `fn` rate limit has already
/// been applied.
///
/// A call to an existing module is counted ([`crate::stats`]) with the time
/// `run_module` took (waiting for a context, the run and its fetches; not
/// reading the body) and as an error when the response is a 5xx.
pub async fn handle_fn(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    user_id: &str,
) -> Res {
    let relpath = match fn_relpath(url.path()) {
        Ok(r) => r,
        Err(FnPathError::Malformed) => {
            return http::error(
                StatusCode::BAD_REQUEST,
                "malformed percent-encoding in path",
            );
        }
        Err(FnPathError::OutsideServerDir) => return not_found(),
    };
    run(
        state, site, &relpath, method, url, headers, body, user_id, false,
    )
    .await
}

/// Run the function a route names (`script`, e.g. `server/feed.js`) for a
/// request to one of the site's own paths; the caller has applied the `fn`
/// rate limit. The handler sees the request as it came (`req.path` is the
/// path asked for). Counted like a `/__fn` call.
///
/// Its answer is a page of the site, so an HTML document (one with a
/// `</body>`) gets the client tag, unless it already loads the client.
#[allow(clippy::too_many_arguments)]
pub async fn handle_route(
    state: &AppState,
    site: &str,
    script: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    user_id: &str,
) -> Res {
    run(
        state, site, script, method, url, headers, body, user_id, true,
    )
    .await
}

/// Insert the client tag into an HTML document.
async fn with_client(res: Res) -> Res {
    let is_html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"));
    if !is_html {
        return res;
    }
    let (parts, body) = res.into_parts();
    // The body was built from bytes in memory (`descriptor_response`).
    let Ok(html) = axum::body::to_bytes(body, usize::MAX).await else {
        return http::internal_error(&"reading a function's response");
    };
    let contains = |needle: &[u8]| {
        html.windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    };
    let page = if contains(b"</body>") && !contains(INJECT_PATH.as_bytes()) {
        Body::from(inject_client(&html))
    } else {
        Body::from(html)
    };
    Res::from_parts(parts, page)
}

/// Run `relpath` (a site-relative script) for this request and answer with
/// what it returns. `page`: the answer is one of the site's pages, so an
/// HTML document gets the client tag (never a stored file's bytes).
#[allow(clippy::too_many_arguments)]
async fn run(
    state: &AppState,
    site: &str,
    relpath: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    user_id: &str,
    page: bool,
) -> Res {
    let body = read_body(method, body, state.config().max_body_bytes).await;
    let request = marshal_request(method, url, headers);

    let opts = RunOptions {
        deadline: SERVER_DEADLINE,
        source: Some(relpath.to_owned()),
        user: Some(user_id.to_owned()),
        body: Some(body),
    };
    let started = Instant::now();
    let result = state
        .sandbox()
        .run_module(site, relpath, &request, opts)
        .await;
    let elapsed = started.elapsed();
    let counted = !matches!(result, RunResult::NotFound);
    let res = match result {
        // `ctx.files.response(...)`: the server streams the object.
        RunResult::Ok(reply) if reply.file => {
            match crate::files_route::file_reply(state, site, method, headers, &reply.json).await {
                Ok(res) => res,
                Err(why) => {
                    if let Err(e) = state.storage().append_log(site, relpath, "error", &why) {
                        eprintln!("log append failed for {site}: {e}");
                    }
                    http::error(StatusCode::INTERNAL_SERVER_ERROR, &why)
                }
            }
        }
        other if page => with_client(response_for(state, site, relpath, other)).await,
        other => response_for(state, site, relpath, other),
    };
    if counted {
        let failed = res.status().is_server_error();
        state
            .stats()
            .record(site, Kind::Fn, relpath, elapsed, failed);
    }
    res
}

/// The response for a finished run. A handler result that can't be turned
/// into a response (an invalid status or header) is a 500 whose message says
/// why; it is also written to the site's logs under `source`.
pub fn response_for(state: &AppState, site: &str, source: &str, result: RunResult) -> Res {
    match result {
        RunResult::Ok(reply) => match to_response(reply) {
            Ok(res) => res,
            Err(why) => {
                if let Err(e) = state.storage().append_log(site, source, "error", &why) {
                    eprintln!("log append failed for {site}: {e}");
                }
                http::error(StatusCode::INTERNAL_SERVER_ERROR, &why)
            }
        },
        other => run_error(other),
    }
}

/// The response for a run that produced no result.
fn run_error(result: RunResult) -> Res {
    match result {
        RunResult::Ok(_) | RunResult::NotFound => not_found(),
        RunResult::Timeout(msg) => http::error(StatusCode::GATEWAY_TIMEOUT, &msg),
        RunResult::Error(msg) => http::error(StatusCode::INTERNAL_SERVER_ERROR, &msg),
    }
}

fn not_found() -> Res {
    http::error(StatusCode::NOT_FOUND, "not found")
}

/// The request body's bytes; never read for GET and HEAD. A body over the
/// global cap (only possible when chunked: a declared length over it was
/// refused up front) or one that fails mid-read is empty. The handler sees it
/// as `req.bytes` and, decoded as UTF-8, `req.body` (see the sandbox's
/// `RunOptions::body`).
async fn read_body(method: &Method, body: Body, cap: u64) -> Vec<u8> {
    if method == Method::GET || method == Method::HEAD {
        return Vec::new();
    }
    match read_body_capped(body, cap, cap).await {
        Ok(Some(bytes)) => bytes.to_vec(),
        _ => Vec::new(),
    }
}

/// The `req` object handed to user code, without its body (the sandbox adds
/// `body` and `bytes` from [`RunOptions::body`]).
#[derive(serde::Serialize)]
struct Request<'a> {
    method: &'a str,
    /// The still-encoded pathname.
    path: &'a str,
    /// Decoded query parameters; for a repeated name the last value wins.
    query: BTreeMap<String, String>,
    /// Lower-cased names; a header sent more than once has its values joined
    /// with `", "` (`"; "` for `cookie`). Values are decoded as UTF-8.
    headers: BTreeMap<String, String>,
}

/// The JSON text of the `req` object for this request.
pub fn marshal_request(method: &Method, url: &Url, headers: &HeaderMap) -> String {
    let query = url.query_pairs().into_owned().collect();
    let mut hdrs: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        let sep = if name == header::COOKIE { "; " } else { ", " };
        hdrs.entry(name.as_str().to_owned())
            .and_modify(|v| {
                v.push_str(sep);
                v.push_str(&value);
            })
            .or_insert_with(|| value.into_owned());
    }
    let req = Request {
        method: method.as_str(),
        path: url.path(),
        query,
        headers: hdrs,
    };
    serde_json::to_string(&req).unwrap_or_default()
}

const DEFAULT_TEXT_TYPE: &str = "text/plain; charset=utf-8";
const JSON_TYPE: &str = "application/json";
const BYTES_TYPE: &str = "application/octet-stream";

/// A `{ status?, headers?, body }` descriptor as the sandbox driver hands it
/// over (from `ctx.json` / `ctx.text` / `ctx.html`, a returned `Response`, or
/// a plain object with a `body` property).
#[derive(serde::Deserialize)]
struct Descriptor<'a> {
    #[serde(default)]
    status: Option<serde_json::Value>,
    #[serde(default)]
    headers: Option<serde_json::Value>,
    #[serde(borrow)]
    body: &'a RawValue,
}

/// What the handler returned to a response.
///
/// An object with a `body` property is a descriptor:
/// - `status` is an integer from 200 to 599 (default 200);
/// - `headers` is an object (`name: value`, or `name: [values]` for a header
///   sent more than once) or a list of `[name, value]` pairs; values are
///   strings or numbers; names are case-insensitive and replace the default
///   Content-Type;
/// - a string `body` is sent as is (default `text/plain; charset=utf-8`), a
///   binary one (the reply's `body` bytes, from a `Response`, an
///   `ArrayBuffer` or a typed array) is sent exactly (default
///   `application/octet-stream`), any other JSON value is sent as JSON
///   (default `application/json`), `null` is an empty body; 204, 205 and 304
///   never carry a body.
///
/// Anything else is sent unchanged as JSON. `Err` says what was invalid.
pub fn to_response(reply: Reply) -> Result<Res, String> {
    let Reply { json, body, .. } = reply;
    let is_descriptor = serde_json::from_str::<HashMap<String, &RawValue>>(&json)
        .is_ok_and(|fields| fields.contains_key("body"));
    if !is_descriptor {
        return Ok(http::json(StatusCode::OK, json));
    }
    let d: Descriptor =
        serde_json::from_str(&json).map_err(|e| format!("invalid response: {e}"))?;
    descriptor_response(d, body)
}

fn descriptor_response(d: Descriptor, bytes: Option<Vec<u8>>) -> Result<Res, String> {
    let status = match &d.status {
        None | Some(serde_json::Value::Null) => StatusCode::OK,
        Some(s) => response_status(s)?,
    };
    let mut headers = HeaderMap::new();
    for (name, value) in header_pairs(d.headers.as_ref())? {
        let (name, value) = header_pair(&name, &value)?;
        // Framing is the server's.
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        headers.append(name, value);
    }

    let raw = d.body.get();
    let (body, default_type): (Vec<u8>, _) = match bytes {
        Some(b) => (b, Some(BYTES_TYPE)),
        None => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(serde_json::Value::String(s)) => (s.into_bytes(), Some(DEFAULT_TEXT_TYPE)),
            Ok(serde_json::Value::Null) => (Vec::new(), None),
            _ => (raw.as_bytes().to_vec(), Some(JSON_TYPE)),
        },
    };
    if let Some(ct) = default_type
        && !headers.contains_key(header::CONTENT_TYPE)
    {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    }

    let null_body = matches!(status.as_u16(), 204 | 205 | 304);
    let mut res = axum::http::Response::new(if null_body {
        Body::empty()
    } else {
        Body::from(body)
    });
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    Ok(res)
}

/// A descriptor's `status`: an integer from 200 to 599.
pub(crate) fn response_status(v: &serde_json::Value) -> Result<StatusCode, String> {
    v.as_u64()
        .filter(|n| (200..=599).contains(n))
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok())
        .ok_or_else(|| format!("invalid response status {v}: must be an integer from 200 to 599"))
}

/// A descriptor's `headers` as `(name, value)` pairs, in order.
pub(crate) fn header_pairs(
    headers: Option<&serde_json::Value>,
) -> Result<Vec<(String, String)>, String> {
    use serde_json::Value;
    let scalar = |name: &str, v: &Value| match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(format!(
            "invalid value for response header {name:?}: {other} (must be a string or number)"
        )),
    };
    let mut out = Vec::new();
    match headers {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (name, v) in map {
                match v {
                    Value::Array(items) => {
                        for item in items {
                            out.push((name.clone(), scalar(name, item)?));
                        }
                    }
                    v => out.push((name.clone(), scalar(name, v)?)),
                }
            }
        }
        Some(Value::Array(pairs)) => {
            for pair in pairs {
                match pair.as_array().map(Vec::as_slice) {
                    Some([Value::String(name), v]) => out.push((name.clone(), scalar(name, v)?)),
                    _ => {
                        return Err(format!(
                            "invalid response header {pair}: must be a [name, value] pair"
                        ));
                    }
                }
            }
        }
        Some(other) => {
            return Err(format!(
                "invalid response headers {other}: must be an object or a list of [name, value] pairs"
            ));
        }
    }
    Ok(out)
}

/// One header: the name must be an HTTP token, the value (trimmed of spaces
/// and tabs) must not contain control characters.
pub(crate) fn header_pair(name: &str, value: &str) -> Result<(HeaderName, HeaderValue), String> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| format!("invalid response header name {name:?}"))?;
    let value =
        HeaderValue::from_bytes(value.trim_matches([' ', '\t']).as_bytes()).map_err(|_| {
            format!(
                "invalid value for response header {:?}: {value:?}",
                name.as_str()
            )
        })?;
    Ok((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn parts(res: Res) -> (u16, Vec<(String, String)>, String) {
        let status = res.status().as_u16();
        let headers = res
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = res.into_body().collect().await.expect("body").to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn header<'a>(h: &'a [(String, String)], name: &str) -> Vec<&'a str> {
        h.iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn ok(json: &str) -> Res {
        to_response(json.into()).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    fn ok_bytes(json: &str, body: &[u8]) -> Res {
        let reply = Reply {
            json: json.to_owned(),
            body: Some(body.to_vec()),
            file: false,
        };
        to_response(reply).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    #[tokio::test]
    async fn bare_values_are_sent_unchanged_as_json() {
        for json in [
            r#"{"b":[1,"two"],"a":1.50}"#,
            r#""hello""#,
            "42",
            "false",
            "null",
            r#"["body"]"#,
            r#"{"status":202}"#,
        ] {
            let (status, h, b) = parts(ok(json)).await;
            assert_eq!(status, 200, "{json}");
            assert_eq!(header(&h, "content-type"), ["application/json"], "{json}");
            assert_eq!(b, json);
        }
    }

    #[tokio::test]
    async fn descriptor_bodies_and_default_types() {
        let (s, h, b) = parts(ok(
            r#"{"status":203,"headers":{"x-b":"2","cache-control":"max-age=60"},"body":"raw"}"#,
        ))
        .await;
        assert_eq!((s, b.as_str()), (203, "raw"));
        assert_eq!(header(&h, "content-type"), ["text/plain; charset=utf-8"]);
        assert_eq!(header(&h, "x-b"), ["2"]);
        assert_eq!(header(&h, "cache-control"), ["max-age=60"]);

        // Non-string bodies are JSON, sent as the handler serialised them.
        for (json, body) in [
            (r#"{"body":{"b":1,"a":2}}"#, r#"{"b":1,"a":2}"#),
            (r#"{"body":5}"#, "5"),
            (r#"{"body":[1,"a"]}"#, r#"[1,"a"]"#),
            (r#"{"body":true}"#, "true"),
        ] {
            let (s, h, b) = parts(ok(json)).await;
            assert_eq!(s, 200);
            assert_eq!(header(&h, "content-type"), ["application/json"], "{json}");
            assert_eq!(b, body, "{json}");
        }
        // A null body is empty and has no default type.
        let (s, h, b) = parts(ok(r#"{"status":201,"body":null}"#)).await;
        assert_eq!((s, b.as_str()), (201, ""));
        assert!(header(&h, "content-type").is_empty());
    }

    #[tokio::test]
    async fn descriptor_headers() {
        // Names are case-insensitive: a user Content-Type replaces the default.
        let (_, h, _) = parts(ok(
            r#"{"headers":{"Content-Type":"a/b","X-N":1.5,"x-sp":"  pad  ","x-e":"","x-u":"é"},"body":{"a":1}}"#,
        ))
        .await;
        assert_eq!(header(&h, "content-type"), ["a/b"]);
        assert_eq!(header(&h, "x-n"), ["1.5"]);
        assert_eq!(header(&h, "x-sp"), ["pad"]);
        assert_eq!(header(&h, "x-e"), [""]);
        assert_eq!(header(&h, "x-u"), ["é"]);
        // A list of values, or repeated pairs, sends the header more than once.
        let (_, h, _) = parts(ok(
            r#"{"headers":{"set-cookie":["a=1","b=2"],"x-a":["1",2]},"body":"x"}"#,
        ))
        .await;
        assert_eq!(header(&h, "set-cookie"), ["a=1", "b=2"]);
        assert_eq!(header(&h, "x-a"), ["1", "2"]);
        let (_, h, _) = parts(ok(
            r#"{"headers":[["content-type","text/html"],["Set-Cookie","a=1"],["set-cookie","b=2"]],"body":"x"}"#,
        ))
        .await;
        assert_eq!(header(&h, "content-type"), ["text/html"]);
        assert_eq!(header(&h, "set-cookie"), ["a=1", "b=2"]);
        // Framing headers are the server's.
        let (_, h, b) = parts(ok(
            r#"{"headers":{"content-length":"99","transfer-encoding":"chunked"},"body":"x"}"#,
        ))
        .await;
        assert_eq!(b, "x");
        assert!(header(&h, "content-length").is_empty());
        assert!(header(&h, "transfer-encoding").is_empty());
    }

    #[test]
    fn invalid_descriptors_say_why() {
        for (json, why) in [
            (
                r#"{"headers":{"bad name":"v"},"body":"x"}"#,
                r#"invalid response header name "bad name""#,
            ),
            (
                r#"{"headers":{"":"v"},"body":"x"}"#,
                r#"invalid response header name """#,
            ),
            (
                r#"{"headers":{"x-v":"a\nb"},"body":"x"}"#,
                r#"invalid value for response header "x-v": "a\nb""#,
            ),
            (
                r#"{"headers":{"x-v":"a\u0000b"},"body":"x"}"#,
                r#"invalid value for response header "x-v": "a\0b""#,
            ),
            (
                r#"{"headers":{"x-b":true},"body":"x"}"#,
                r#"invalid value for response header "x-b": true (must be a string or number)"#,
            ),
            (
                r#"{"headers":{"x-o":{"a":1}},"body":"x"}"#,
                r#"invalid value for response header "x-o": {"a":1} (must be a string or number)"#,
            ),
            (
                r#"{"headers":[["x"]],"body":"x"}"#,
                r#"invalid response header ["x"]: must be a [name, value] pair"#,
            ),
            (
                r#"{"headers":"ab","body":"x"}"#,
                r#"invalid response headers "ab": must be an object or a list of [name, value] pairs"#,
            ),
        ] {
            assert_eq!(
                to_response(json.into()).err().as_deref(),
                Some(why),
                "{json}"
            );
        }
    }

    #[tokio::test]
    async fn statuses() {
        for (st, want) in [("201", 201), ("599", 599), ("200", 200), ("null", 200)] {
            let (s, _, _) = parts(ok(&format!(r#"{{"status":{st},"body":"x"}}"#))).await;
            assert_eq!(s, want, "{st}");
        }
        for st in [
            "0", "99", "100", "101", "199", "600", "999", "201.5", "-1", "true", r#""201""#, "[]",
            "{}",
        ] {
            let err = to_response(format!(r#"{{"status":{st},"body":"x"}}"#).as_str().into())
                .expect_err(st);
            assert_eq!(
                err,
                format!("invalid response status {st}: must be an integer from 200 to 599")
            );
        }
        // Null-body statuses drop the body.
        for st in [204, 205, 304] {
            let (s, _, b) = parts(ok(&format!(r#"{{"status":{st},"body":"x"}}"#))).await;
            assert_eq!((s, b.as_str()), (st, ""));
        }
    }

    #[tokio::test]
    async fn run_errors() {
        let (s, h, b) = parts(run_error(RunResult::NotFound)).await;
        assert_eq!((s, b.as_str()), (404, r#"{"error":"not found"}"#));
        assert_eq!(header(&h, "content-type"), ["application/json"]);
        let (s, h, b) = parts(run_error(RunResult::Error("boom \"x\"".into()))).await;
        assert_eq!((s, b.as_str()), (500, r#"{"error":"boom \"x\""}"#));
        assert_eq!(header(&h, "content-type"), ["application/json"]);
        let (s, _, b) = parts(run_error(RunResult::Timeout("interrupted".into()))).await;
        assert_eq!((s, b.as_str()), (504, r#"{"error":"interrupted"}"#));
    }

    #[tokio::test]
    async fn routed_html_documents_get_the_client() {
        let tag = crate::static_files::INJECT_TAG;
        let page = |json: &str| with_client(ok(json));
        let html =
            r#"{"headers":{"content-type":"Text/HTML; charset=utf-8"},"body":"<body>x</BODY>"}"#;
        let (s, _, b) = parts(page(html).await).await;
        assert_eq!((s, b), (200, format!("<body>x{tag}\n</BODY>")));
        // A fragment, a page that already loads the client and other types
        // are sent as they are.
        for (json, body) in [
            (
                r#"{"headers":{"content-type":"text/html"},"body":"<p>x</p>"}"#,
                "<p>x</p>",
            ),
            (
                r#"{"headers":{"content-type":"text/html"},"body":"<script src='/__inject.js'></script></body>"}"#,
                "<script src='/__inject.js'></script></body>",
            ),
            (r#"{"body":"<body></body>"}"#, "<body></body>"),
            (
                r#"{"headers":{"content-type":"text/htmlx"},"body":"</body>"}"#,
                "</body>",
            ),
        ] {
            let (_, _, b) = parts(page(json).await).await;
            assert_eq!(b, body, "{json}");
        }
    }

    #[test]
    fn marshalling() {
        let url =
            Url::parse("http://s.localhost/__fn/sp%20ace?b=1&a=2&a=3&c&%zz=%e9&+x=a+b&empty=")
                .expect("url");
        let mut h = HeaderMap::new();
        h.append("host", HeaderValue::from_static("s.localhost"));
        h.append("x-dup", HeaderValue::from_static("1"));
        h.append("x-dup", HeaderValue::from_static("2"));
        h.append("cookie", HeaderValue::from_static("a=1"));
        h.append("cookie", HeaderValue::from_static("b=2"));
        h.append(
            "x-utf8",
            HeaderValue::from_bytes("café".as_bytes()).expect("hv"),
        );
        let req: serde_json::Value =
            serde_json::from_str(&marshal_request(&Method::POST, &url, &h)).expect("json");
        assert_eq!(
            req,
            serde_json::json!({
                "method": "POST",
                "path": "/__fn/sp%20ace",
                "query": { "b": "1", "a": "3", "c": "", "%zz": "\u{fffd}", " x": "a b", "empty": "" },
                "headers": { "host": "s.localhost", "x-dup": "1, 2", "cookie": "a=1; b=2", "x-utf8": "café" },
            })
        );
        let json = marshal_request(
            &Method::GET,
            &Url::parse("http://s.localhost/__fn").expect("url"),
            &HeaderMap::new(),
        );
        assert_eq!(
            json,
            r#"{"method":"GET","path":"/__fn","query":{},"headers":{}}"#
        );
    }

    #[tokio::test]
    async fn bodies_are_read_as_bytes_except_for_get_and_head() {
        assert_eq!(read_body(&Method::GET, Body::from("x"), 10).await, b"");
        assert_eq!(read_body(&Method::HEAD, Body::from("x"), 10).await, b"");
        assert_eq!(
            read_body(&Method::POST, Body::from("\u{feff}bom body"), 100).await,
            "\u{feff}bom body".as_bytes()
        );
        assert_eq!(
            read_body(&Method::DELETE, Body::from(vec![0x68, 0x69, 0xff]), 100).await,
            [0x68, 0x69, 0xff]
        );
        // Over the cap: as if reading threw.
        assert_eq!(
            read_body(&Method::PUT, Body::from("0123456789x"), 10).await,
            b""
        );
    }

    #[tokio::test]
    async fn binary_bodies_are_sent_exactly() {
        let bytes = [0u8, 0xff, 0x80, b'\n', 0xc3];
        let res = ok_bytes(r#"{"status":201,"headers":[],"body":null}"#, &bytes);
        assert_eq!(res.status(), 201);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .map(HeaderValue::as_bytes),
            Some(&b"application/octet-stream"[..])
        );
        let body = res.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(&body[..], bytes);
        // A given content-type wins; null-body statuses still drop the bytes.
        let (_, h, b) = parts(ok_bytes(
            r#"{"headers":{"content-type":"image/png"},"body":null}"#,
            b"\x89PNG",
        ))
        .await;
        assert_eq!(header(&h, "content-type"), ["image/png"]);
        assert_eq!(b, "\u{fffd}PNG");
        let (s, _, b) = parts(ok_bytes(r#"{"status":204,"body":null}"#, b"x")).await;
        assert_eq!((s, b.as_str()), (204, ""));
    }
}
