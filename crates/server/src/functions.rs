//! Server functions, `/__fn[/...]`: a request to `/__fn/<rest>` runs the
//! default export of `sites/<site>/server/<rest>.js` in the sandbox with a
//! plain request object, and turns what it returns into the response.
//!
//! Paths that normalise outside `server/` and paths containing a NUL are a
//! 404; malformed percent-encoding is a 400 (see
//! [`singlepage_sandbox::fn_relpath`]).

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use singlepage_sandbox::{FnPathError, RunOptions, RunResult, fn_relpath};
use serde_json::value::RawValue;
use url::Url;

use crate::http::{self, Res};
use crate::js::JsonValue;
use crate::kv_route::read_body_capped;
use crate::state::AppState;
use crate::static_files::decode_text;

/// Wall-clock budget per request (`SERVER_DEADLINE_MS`): allows slow outbound fetches.
pub const SERVER_DEADLINE: Duration = Duration::from_secs(60);

/// `handleServer`: run the site's handler for this `/__fn` request. `user_id`
/// is the verified visitor id (`ctx.user.id`); the `fn` rate limit has already
/// been applied.
pub async fn handle_fn(
    state: &AppState,
    site: &str,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Body,
    user_id: &str,
) -> Res {
    if !state.site_dir(site).exists() {
        return http::error(StatusCode::NOT_FOUND, "unknown site");
    }
    let relpath = match fn_relpath(url.path()) {
        Ok(r) => r,
        Err(FnPathError::Malformed) => {
            return http::error(StatusCode::BAD_REQUEST, "malformed percent-encoding in path");
        }
        Err(FnPathError::OutsideServerDir) => return not_found(),
    };
    let body = read_text_body(method, body, state.config().max_body_bytes).await;
    let request = marshal_request(method, url, headers, body);

    let opts = RunOptions {
        deadline: SERVER_DEADLINE,
        source: Some(relpath.clone()),
        user: Some(user_id.to_owned()),
    };
    let result = state
        .sandbox()
        .run_module(site, &relpath, &request, opts)
        .await;
    response_for(state, site, &relpath, result)
}

/// The response for a finished run. A handler result that can't be turned
/// into a response (an invalid status or header) is a 500 whose message says
/// why; it is also written to the site's logs under `source`.
pub fn response_for(state: &AppState, site: &str, source: &str, result: RunResult) -> Res {
    match result {
        RunResult::Ok(json) => match to_response(&json) {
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

/// The body as `req.text()` gives it (UTF-8, BOM dropped, invalid sequences
/// replaced); never read for GET and HEAD. A body over the global cap (only
/// possible when chunked: a declared length over it was refused up front) or
/// one that fails mid-read is `""`, as the TS's `catch` makes it.
async fn read_text_body(method: &Method, body: Body, cap: u64) -> String {
    if method == Method::GET || method == Method::HEAD {
        return String::new();
    }
    match read_body_capped(body, cap, cap).await {
        Ok(Some(bytes)) => decode_text(&bytes),
        _ => String::new(),
    }
}

/// `marshalRequest`: the JSON text of the plain request object handed to user
/// code, `{ method, path, query, headers, body }`.
///
/// - `path` is the still-encoded pathname.
/// - `query` is the parsed search params; for a repeated name the last value
///   wins, in the position of the first.
/// - `headers` is what `req.headers.forEach` yields: lower-cased names in
///   sorted order, repeated headers joined with `", "`, except `set-cookie`,
///   which comes last and keeps only its last value. Bun decodes header bytes
///   as Latin-1.
pub fn marshal_request(method: &Method, url: &Url, headers: &HeaderMap, body: String) -> String {
    let mut query: Vec<(String, JsonValue)> = Vec::new();
    for (k, v) in url.query_pairs() {
        let v = JsonValue::String(v.into_owned());
        match query.iter_mut().find(|(ek, _)| *ek == k) {
            Some(slot) => slot.1 = v,
            None => query.push((k.into_owned(), v)),
        }
    }

    let mut names: Vec<&str> = headers.keys().map(HeaderName::as_str).collect();
    names.sort_unstable();
    names.dedup();
    let latin1 = |v: &HeaderValue| {
        v.as_bytes()
            .iter()
            .map(|&b| char::from(b))
            .collect::<String>()
    };
    let mut hdrs: Vec<(String, JsonValue)> = Vec::new();
    for name in names.iter().filter(|n| **n != "set-cookie") {
        let joined = headers
            .get_all(*name)
            .iter()
            .map(latin1)
            .collect::<Vec<_>>()
            .join(", ");
        hdrs.push(((*name).to_owned(), JsonValue::String(joined)));
    }
    if let Some(last) = headers.get_all(header::SET_COOKIE).iter().next_back() {
        hdrs.push(("set-cookie".to_owned(), JsonValue::String(latin1(last))));
    }

    JsonValue::Object(vec![
        (
            "method".to_owned(),
            JsonValue::String(method.as_str().to_owned()),
        ),
        ("path".to_owned(), JsonValue::String(url.path().to_owned())),
        ("query".to_owned(), JsonValue::Object(query)),
        ("headers".to_owned(), JsonValue::Object(hdrs)),
        ("body".to_owned(), JsonValue::String(body)),
    ])
    .stringify()
}

const DEFAULT_TEXT_TYPE: &str = "text/plain; charset=utf-8";
const JSON_TYPE: &str = "application/json";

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

/// The handler's return value (as JSON text) to a response.
///
/// An object with a `body` property is a descriptor:
/// - `status` is an integer from 200 to 599 (default 200);
/// - `headers` is an object (`name: value`, or `name: [values]` for a header
///   sent more than once) or a list of `[name, value]` pairs; values are
///   strings or numbers; names are case-insensitive and replace the default
///   Content-Type;
/// - a string `body` is sent as is (default `text/plain; charset=utf-8`), any
///   other JSON value is sent as JSON (default `application/json`), `null` is
///   an empty body; 204, 205 and 304 never carry a body.
///
/// Anything else is sent unchanged as JSON. `Err` says what was invalid.
pub fn to_response(json: &str) -> Result<Res, String> {
    let is_descriptor = serde_json::from_str::<HashMap<String, &RawValue>>(json)
        .is_ok_and(|fields| fields.contains_key("body"));
    if !is_descriptor {
        return Ok(http::json(StatusCode::OK, json.to_owned()));
    }
    let d: Descriptor = serde_json::from_str(json).map_err(|e| format!("invalid response: {e}"))?;
    descriptor_response(d)
}

fn descriptor_response(d: Descriptor) -> Result<Res, String> {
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
    let (text, default_type) = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::String(s)) => (s, Some(DEFAULT_TEXT_TYPE)),
        Ok(serde_json::Value::Null) => (String::new(), None),
        _ => (raw.to_owned(), Some(JSON_TYPE)),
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
        Body::from(text)
    });
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    Ok(res)
}

/// A descriptor's `status`: an integer from 200 to 599.
fn response_status(v: &serde_json::Value) -> Result<StatusCode, String> {
    v.as_u64()
        .filter(|n| (200..=599).contains(n))
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok())
        .ok_or_else(|| format!("invalid response status {v}: must be an integer from 200 to 599"))
}

/// A descriptor's `headers` as `(name, value)` pairs, in order.
fn header_pairs(headers: Option<&serde_json::Value>) -> Result<Vec<(String, String)>, String> {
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
fn header_pair(name: &str, value: &str) -> Result<(HeaderName, HeaderValue), String> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| format!("invalid response header name {name:?}"))?;
    let value = HeaderValue::from_bytes(value.trim_matches([' ', '\t']).as_bytes())
        .map_err(|_| format!("invalid value for response header {:?}: {value:?}", name.as_str()))?;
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
        to_response(json).unwrap_or_else(|e| panic!("{json}: {e}"))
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
            (r#"{"headers":{"bad name":"v"},"body":"x"}"#, r#"invalid response header name "bad name""#),
            (r#"{"headers":{"":"v"},"body":"x"}"#, r#"invalid response header name """#),
            (r#"{"headers":{"x-v":"a\nb"},"body":"x"}"#, r#"invalid value for response header "x-v": "a\nb""#),
            (r#"{"headers":{"x-v":"a\u0000b"},"body":"x"}"#, r#"invalid value for response header "x-v": "a\0b""#),
            (r#"{"headers":{"x-b":true},"body":"x"}"#, r#"invalid value for response header "x-b": true (must be a string or number)"#),
            (r#"{"headers":{"x-o":{"a":1}},"body":"x"}"#, r#"invalid value for response header "x-o": {"a":1} (must be a string or number)"#),
            (r#"{"headers":[["x"]],"body":"x"}"#, r#"invalid response header ["x"]: must be a [name, value] pair"#),
            (r#"{"headers":"ab","body":"x"}"#, r#"invalid response headers "ab": must be an object or a list of [name, value] pairs"#),
        ] {
            assert_eq!(to_response(json).err().as_deref(), Some(why), "{json}");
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
            let err = to_response(&format!(r#"{{"status":{st},"body":"x"}}"#)).expect_err(st);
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

    #[test]
    fn marshalling() {
        let url = Url::parse(
            "http://s.localhost/__fn/sp%20ace?b=1&a=2&2=x&1=y&a=3&c&%zz=%e9&+x=a+b&empty=",
        )
        .expect("url");
        let mut h = HeaderMap::new();
        h.append("host", HeaderValue::from_static("s.localhost"));
        h.append("x-dup", HeaderValue::from_static("1"));
        h.append("x-dup", HeaderValue::from_static("2"));
        h.append("set-cookie", HeaderValue::from_static("a"));
        h.append("set-cookie", HeaderValue::from_static("b"));
        h.append(
            "x-lat",
            HeaderValue::from_bytes("café".as_bytes()).expect("hv"),
        );
        h.append("10", HeaderValue::from_static("ten"));
        h.append("9", HeaderValue::from_static("nine"));
        h.append("connection", HeaderValue::from_static("close"));
        let json = marshal_request(&Method::POST, &url, &h, "hi".to_owned());
        assert_eq!(
            json,
            concat!(
                r#"{"method":"POST","path":"/__fn/sp%20ace","#,
                r#""query":{"1":"y","2":"x","b":"1","a":"3","c":"","%zz":"�"," x":"a b","empty":""},"#,
                r#""headers":{"9":"nine","10":"ten","connection":"close","host":"s.localhost","x-dup":"1, 2","x-lat":"cafÃ©","set-cookie":"b"},"#,
                r#""body":"hi"}"#
            )
            .replace("\\ufffd", "\u{fffd}")
        );
        // Key order is fixed and nothing is added.
        let json = marshal_request(
            &Method::GET,
            &Url::parse("http://s.localhost/__fn").expect("url"),
            &HeaderMap::new(),
            String::new(),
        );
        assert_eq!(
            json,
            r#"{"method":"GET","path":"/__fn","query":{},"headers":{},"body":""}"#
        );
    }

    #[tokio::test]
    async fn bodies_are_read_as_text_except_for_get_and_head() {
        assert_eq!(read_text_body(&Method::GET, Body::from("x"), 10).await, "");
        assert_eq!(read_text_body(&Method::HEAD, Body::from("x"), 10).await, "");
        assert_eq!(
            read_text_body(&Method::POST, Body::from("\u{feff}bom body"), 100).await,
            "bom body"
        );
        assert_eq!(
            read_text_body(&Method::DELETE, Body::from(vec![0x68, 0x69, 0xff]), 100).await,
            "hi\u{fffd}"
        );
        // Over the cap: as if reading threw.
        assert_eq!(
            read_text_body(&Method::PUT, Body::from("0123456789x"), 10).await,
            ""
        );
    }
}
