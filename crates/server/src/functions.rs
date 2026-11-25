//! Server functions, `/__fn[/...]` (`src/server.ts`): a request to
//! `/__fn/<rest>` runs the default export of `sites/<site>/server/<rest>.js` in
//! the sandbox with a plain, pre-marshalled request object, and turns what it
//! returns into the response.
//!
//! Deliberate differences from the Bun server, all on paths no working site
//! uses:
//! - `/__fn` paths that normalise outside `server/` (e.g. `/__fn/..%2fcron%2fjob`,
//!   which Bun runs as `cron/job.js`) are a 404, and a NUL in the path is a 404
//!   rather than Bun's 500; malformed percent-encoding is a
//!   `400 {"error":"malformed percent-encoding in path"}` rather than Bun's
//!   500 error page. (See [`singlepage_sandbox::fn_relpath`].)
//! - A descriptor status of 101 is a 500 (Bun sends a bare `101 Switching
//!   protocols` that isn't one), and a header value containing a control
//!   character other than tab (DEL, `\x01`, ...) is a 500 (Bun sends the raw
//!   byte; hyper refuses to).

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use singlepage_sandbox::{FnPathError, RunOptions, RunResult, fn_relpath};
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
        return http::text(StatusCode::NOT_FOUND, "Unknown site");
    }
    let relpath = match fn_relpath(url.path()) {
        Ok(r) => r,
        Err(FnPathError::Malformed) => {
            return http::json(
                StatusCode::BAD_REQUEST,
                r#"{"error":"malformed percent-encoding in path"}"#.to_owned(),
            );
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
    response_for(result)
}

/// The response for a finished run (the tail of `handleServer`).
pub fn response_for(result: RunResult) -> Res {
    match result {
        RunResult::Ok(json) => to_response(&json),
        RunResult::NotFound => not_found(),
        RunResult::Timeout(msg) => error_json(StatusCode::GATEWAY_TIMEOUT, &msg),
        RunResult::Error(msg) => error_json(StatusCode::INTERNAL_SERVER_ERROR, &msg),
    }
}

fn not_found() -> Res {
    http::text(StatusCode::NOT_FOUND, "Not found")
}

/// `{ error }` as `application/json`.
fn error_json(status: StatusCode, msg: &str) -> Res {
    let body = JsonValue::Object(vec![(
        "error".to_owned(),
        JsonValue::String(msg.to_owned()),
    )]);
    http::json(status, body.stringify())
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

/// `toResponse`: the handler's return value (as JSON text) to a response.
///
/// An object with a `body` key is a `{ status?, headers?, body }` descriptor
/// (also what `ctx.json` / `ctx.text` / `ctx.html` and a returned `Response`
/// produce): `headers` is spread over a `text/plain; charset=utf-8` default
/// and a non-string body is JSON-encoded. Anything else is sent as JSON.
/// Where `new Response(...)` would throw (a status outside 200-599, a header
/// that isn't a valid name/value pair), the answer is Bun's 500 error page.
pub fn to_response(json: &str) -> Res {
    let Some(value) = JsonValue::parse(json) else {
        return http::internal_error(&format!("handler result is not JSON: {json}"));
    };
    let Some(body) = value.get("body") else {
        // Bare value -> JSON (the sandbox already serialised it).
        return http::json(StatusCode::OK, value.stringify());
    };
    match descriptor_response(&value, body) {
        Ok(res) => res,
        Err(why) => http::internal_error(&why),
    }
}

fn descriptor_response(value: &JsonValue, body: &JsonValue) -> Result<Res, String> {
    let status = match value.get("status") {
        None | Some(JsonValue::Null) => StatusCode::OK,
        Some(s) => response_status(s)?,
    };

    // `{ "content-type": default, ...v.headers }`, then `new Headers(record)`:
    // one append per property in JS key order, so a differently-cased
    // `Content-Type` is joined onto the default rather than replacing it.
    let mut record: Vec<(String, JsonValue)> = vec![(
        "content-type".to_owned(),
        JsonValue::String("text/plain; charset=utf-8".to_owned()),
    )];
    if let Some(h) = value.get("headers") {
        for (k, v) in h.own_entries() {
            match record.iter_mut().find(|(ek, _)| *ek == k) {
                Some(slot) => slot.1 = v,
                None => record.push((k, v)),
            }
        }
    }
    let record = JsonValue::Object(record).own_entries();

    let mut headers = HeaderMap::new();
    for (name, v) in &record {
        let (name, v) = header_pair(name, &v.to_js_string())?;
        // Bun computes the framing headers itself.
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        if name == header::SET_COOKIE {
            headers.append(name, v);
            continue;
        }
        // A Headers object keeps one comma-joined value per name.
        let joined = match headers.get(&name) {
            Some(prev) => {
                let mut b = prev.as_bytes().to_vec();
                b.extend_from_slice(b", ");
                b.extend_from_slice(v.as_bytes());
                HeaderValue::from_bytes(&b).map_err(|e| e.to_string())?
            }
            None => v,
        };
        headers.insert(name, joined);
    }

    let text = match body {
        JsonValue::String(s) => s.clone(),
        other => other.stringify(),
    };
    // A null-body status sends no body (Bun drops it rather than throwing).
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

/// `new Response(_, { status })` from a descriptor's `status`: WebIDL
/// `unsigned short` conversion (ToNumber, truncated) followed by Bun's range
/// check, which accepts 200-599 (and 101, refused here: see the module docs).
fn response_status(v: &JsonValue) -> Result<StatusCode, String> {
    let n = v.to_number();
    let t = n.trunc();
    if n.is_finite() && (200.0..=599.0).contains(&t) {
        // In range, so the cast is exact.
        StatusCode::from_u16(t as u16).map_err(|e| e.to_string())
    } else {
        Err(format!(
            "RangeError: The status provided ({}) must be 200-599",
            v.to_js_string()
        ))
    }
}

/// One `Headers#append(name, value)`: the value must be a ByteString (every
/// character U+00FF or below, sent as that byte) and is trimmed of HTTP
/// whitespace; the name must be a token.
fn header_pair(name: &str, value: &str) -> Result<(HeaderName, HeaderValue), String> {
    let invalid = || format!("TypeError: invalid header {name:?}: {value:?}");
    let mut bytes = Vec::with_capacity(value.len());
    for c in value.chars() {
        bytes.push(u8::try_from(u32::from(c)).map_err(|_| invalid())?);
    }
    let is_ws = |b: &u8| matches!(b, b'\t' | b'\n' | b'\r' | b' ');
    let start = bytes.iter().position(|b| !is_ws(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_ws(b))
        .map_or(start, |i| i + 1);
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
    let value = HeaderValue::from_bytes(&bytes[start..end]).map_err(|_| invalid())?;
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

    #[tokio::test]
    async fn bare_values_are_json() {
        for (json, body) in [
            (r#"{"a":[1,"two"]}"#, r#"{"a":[1,"two"]}"#),
            (r#""hello""#, r#""hello""#),
            ("42", "42"),
            ("false", "false"),
            ("null", "null"),
            (r#"["body"]"#, r#"["body"]"#),
            // body: undefined was dropped by the JSON round trip.
            (r#"{"status":202}"#, r#"{"status":202}"#),
        ] {
            let (status, h, b) = parts(to_response(json)).await;
            assert_eq!(status, 200, "{json}");
            assert_eq!(header(&h, "content-type"), ["application/json"], "{json}");
            assert_eq!(b, body, "{json}");
        }
    }

    #[tokio::test]
    async fn descriptors() {
        let (s, h, b) = parts(to_response(
            r#"{"status":203,"headers":{"x-b":"2","cache-control":"max-age=60"},"body":"raw"}"#,
        ))
        .await;
        assert_eq!((s, b.as_str()), (203, "raw"));
        assert_eq!(header(&h, "content-type"), ["text/plain; charset=utf-8"]);
        assert_eq!(header(&h, "x-b"), ["2"]);
        assert_eq!(header(&h, "cache-control"), ["max-age=60"]);

        for (json, body) in [
            (r#"{"body":{"a":1}}"#, r#"{"a":1}"#),
            (r#"{"body":5}"#, "5"),
            (r#"{"body":null}"#, "null"),
            (r#"{"body":1e21}"#, "1e+21"),
            (r#"{"body":[1,"a"]}"#, r#"[1,"a"]"#),
        ] {
            let (s, h, b) = parts(to_response(json)).await;
            assert_eq!(s, 200);
            assert_eq!(header(&h, "content-type"), ["text/plain; charset=utf-8"]);
            assert_eq!(b, body, "{json}");
        }
    }

    #[tokio::test]
    async fn descriptor_headers_follow_the_spread_and_headers_rules() {
        // Differently-cased names join onto the default; set-cookie stays separate.
        let (_, h, _) = parts(to_response(
            r#"{"headers":{"Content-Type":"a/b","X-A":"1","x-a":"2","Set-Cookie":"a=1","set-cookie":"b=2"},"body":"x"}"#,
        ))
        .await;
        assert_eq!(
            header(&h, "content-type"),
            ["text/plain; charset=utf-8, a/b"]
        );
        assert_eq!(header(&h, "x-a"), ["1, 2"]);
        assert_eq!(header(&h, "set-cookie"), ["a=1", "b=2"]);
        // The exact key replaces the default; values go through String().
        let (_, h, _) = parts(to_response(
            r#"{"headers":{"content-type":"a/b","x-n":1.5,"x-b":true,"x-nul":null,"x-o":{"a":1},"x-a":[1,null,2],"x-sp":"  pad  ","x-e":"","x-u":"é"},"body":"x"}"#,
        ))
        .await;
        assert_eq!(header(&h, "content-type"), ["a/b"]);
        for (k, v) in [
            ("x-n", "1.5"),
            ("x-b", "true"),
            ("x-nul", "null"),
            ("x-o", "[object Object]"),
            ("x-a", "1,,2"),
            ("x-sp", "pad"),
            ("x-e", ""),
        ] {
            assert_eq!(header(&h, k), [v], "{k}");
        }
        // Latin-1 characters go out as single bytes.
        let res = to_response(r#"{"headers":{"x-u":"é"},"body":"x"}"#);
        assert_eq!(res.headers()["x-u"].as_bytes(), [0xE9]);
        // Strings and arrays spread by index; other primitives add nothing.
        let (_, h, _) = parts(to_response(r#"{"headers":"ab","body":"x"}"#)).await;
        assert_eq!((header(&h, "0"), header(&h, "1")), (vec!["a"], vec!["b"]));
        let (_, h, _) = parts(to_response(r#"{"headers":["v1",["a","b"]],"body":"x"}"#)).await;
        assert_eq!(
            (header(&h, "0"), header(&h, "1")),
            (vec!["v1"], vec!["a,b"])
        );
        let (_, h, _) = parts(to_response(r#"{"headers":5,"body":"x"}"#)).await;
        assert_eq!(h.len(), 1);
        // Framing headers are the server's.
        let (_, h, b) = parts(to_response(
            r#"{"headers":{"content-length":"99","transfer-encoding":"chunked"},"body":"x"}"#,
        ))
        .await;
        assert_eq!(b, "x");
        assert!(header(&h, "content-length").is_empty());
        assert!(header(&h, "transfer-encoding").is_empty());
    }

    #[tokio::test]
    async fn invalid_headers_are_500() {
        for json in [
            r#"{"headers":{"bad name":"v"},"body":"x"}"#,
            r#"{"headers":{"":"v"},"body":"x"}"#,
            r#"{"headers":{"x-v":"a\nb"},"body":"x"}"#,
            r#"{"headers":{"x-v":"a\u0000b"},"body":"x"}"#,
            r#"{"headers":{"x-u":"€"},"body":"x"}"#,
        ] {
            let (s, h, b) = parts(to_response(json)).await;
            assert_eq!(s, 500, "{json}");
            assert_eq!(header(&h, "content-type"), ["text/plain"]);
            assert_eq!(b, "Something went wrong!");
        }
    }

    #[tokio::test]
    async fn statuses() {
        for (st, want) in [
            (r#""201""#, 201),
            ("201.9", 201),
            ("200.5", 200),
            ("599.99", 599),
            (r#""  201 ""#, 201),
            (r#""0x12C""#, 300),
            (r#""2e2""#, 200),
            ("[404]", 404),
            ("null", 200),
        ] {
            let (s, _, _) = parts(to_response(&format!(r#"{{"status":{st},"body":"x"}}"#))).await;
            assert_eq!(s, want, "{st}");
        }
        for st in [
            "0", "99", "100", "101", "102", "199", "600", "65737", "1e10", "-1", "true", "false",
            r#""abc""#, r#""""#, "[]", "{}", "999",
        ] {
            let (s, _, b) = parts(to_response(&format!(r#"{{"status":{st},"body":"x"}}"#))).await;
            assert_eq!((s, b.as_str()), (500, "Something went wrong!"), "{st}");
        }
        // Null-body statuses drop the body.
        for st in [204, 205, 304] {
            let (s, _, b) = parts(to_response(&format!(r#"{{"status":{st},"body":"x"}}"#))).await;
            assert_eq!((s, b.as_str()), (st, ""));
        }
    }

    #[tokio::test]
    async fn run_results() {
        let (s, h, b) = parts(response_for(RunResult::NotFound)).await;
        assert_eq!((s, b.as_str()), (404, "Not found"));
        assert_eq!(header(&h, "content-type"), [http::TEXT_PLAIN]);
        let (s, h, b) = parts(response_for(RunResult::Error("boom \"x\"".into()))).await;
        assert_eq!((s, b.as_str()), (500, r#"{"error":"boom \"x\""}"#));
        assert_eq!(header(&h, "content-type"), ["application/json"]);
        let (s, _, b) = parts(response_for(RunResult::Timeout("interrupted".into()))).await;
        assert_eq!((s, b.as_str()), (504, r#"{"error":"interrupted"}"#));
        let (s, _, b) = parts(response_for(RunResult::Ok(r#"{"a":1}"#.into()))).await;
        assert_eq!((s, b.as_str()), (200, r#"{"a":1}"#));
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
