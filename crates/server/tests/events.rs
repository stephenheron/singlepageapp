//! End-to-end tests of `/__events`, identity and rate limiting over real
//! sockets: frames, subscriptions, teardown, and what happens when a client
//! stops reading.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use singlepage_server::{AppState, Config, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Server {
    addr: SocketAddr,
    state: AppState,
    _stop: oneshot::Sender<()>,
    _sites: tempfile::TempDir,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

impl Server {
    async fn start(env: &[(&str, &str)]) -> Server {
        let sites = tempfile::tempdir().expect("tempdir");
        let mut vars: Vec<(String, OsString)> = vec![
            ("SINGLEPAGE_APP_TOKEN".into(), "secret".into()),
            (
                "SINGLEPAGE_SITES_DIR".into(),
                sites.path().as_os_str().to_owned(),
            ),
        ];
        vars.extend(
            env.iter()
                .map(|(k, v)| ((*k).to_owned(), OsString::from(v))),
        );
        let config = Config::from_lookup(
            |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
            Path::new("/"),
        )
        .expect("config");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = AppState::new(config);
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(serve(listener, state.clone(), async {
            let _ = rx.await;
        }));
        Server {
            addr,
            state,
            _stop: tx,
            _sites: sites,
        }
    }

    async fn send(
        &self,
        method: &str,
        host: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Resp {
        let mut r = format!(
            "{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in headers {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        r.push_str("\r\n");
        let mut bytes = r.into_bytes();
        bytes.extend_from_slice(body);
        let mut s = TcpStream::connect(self.addr).await.expect("connect");
        s.write_all(&bytes).await.expect("write");
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut buf))
            .await
            .expect("response in time")
            .expect("read");
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("head");
        let head = String::from_utf8_lossy(&buf[..split]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .expect("status");
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&buf[split + 4..]).into_owned(),
        }
    }

    async fn create_site(&self, name: &str) -> String {
        let r = self
            .send(
                "POST",
                "localhost",
                "/api/sites",
                &[("Authorization", "Bearer secret")],
                format!(r#"{{"name":"{name}"}}"#).as_bytes(),
            )
            .await;
        assert_eq!(r.status, 201, "{}", r.body);
        let v: serde_json::Value = serde_json::from_str(&r.body).expect("json");
        v["deployKey"].as_str().expect("key").to_owned()
    }

    async fn upload(&self, site: &str, key: &str, path: &str, body: &[u8]) {
        let auth = format!("Bearer {key}");
        let r = self
            .send(
                "PUT",
                "localhost",
                &format!("/api/sites/{site}/files?path={}", path.replace('/', "%2F")),
                &[("Authorization", &auth)],
                body,
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }

    async fn kv_put(&self, site: &str, key: &str, value: &[u8]) -> Resp {
        self.send(
            "PUT",
            &format!("{site}.localhost"),
            &format!("/__kv/{key}"),
            &[],
            value,
        )
        .await
    }

    async fn ws(&self, site: &str) -> Ws {
        let mut req = format!("ws://{}/__events", self.addr)
            .into_client_request()
            .expect("request");
        req.headers_mut()
            .insert("host", format!("{site}.localhost").parse().expect("hv"));
        let (ws, resp) = tokio_tungstenite::connect_async(req)
            .await
            .expect("upgrade");
        assert_eq!(resp.status(), 101);
        assert!(resp.headers().get("set-cookie").is_none());
        ws
    }
}

/// The next text frame within 5 s.
async fn next_text(ws: &mut Ws) -> String {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("frame in time")
            .expect("open")
            .expect("ok");
        match m {
            Message::Text(t) => return t.to_string(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Subscribe and wait until the server has applied it (via a sentinel key).
async fn subscribe(s: &Server, ws: &mut Ws, site: &str, patterns: &[&str]) {
    let mut all: Vec<String> = patterns.iter().map(|p| format!("\"{p}\"")).collect();
    all.push("\"__sync\"".into());
    ws.send(Message::text(format!(
        r#"{{"type":"sub","patterns":[{}]}}"#,
        all.join(",")
    )))
    .await
    .expect("send");
    for n in 0.. {
        let tag = format!("\"t{n}\"");
        assert_eq!(s.kv_put(site, "__sync", tag.as_bytes()).await.status, 200);
        let got = tokio::time::timeout(Duration::from_millis(250), next_text(ws)).await;
        if let Ok(f) = got
            && f.contains(&format!(r#""value":"t{n}""#))
        {
            return;
        }
        assert!(n < 40, "subscription never applied");
    }
}

#[tokio::test]
async fn frames_subscriptions_and_teardown() {
    let s = Server::start(&[]).await;
    let key = s.create_site("ev").await;
    let mut ws = s.ws("ev").await;

    // Registered before the 101: an upload straight after open is seen.
    s.upload("ev", &key, "public/styles/main.css", b"body{}")
        .await;
    assert_eq!(
        next_text(&mut ws).await,
        r#"{"type":"change","data":"/styles/main.css"}"#
    );

    subscribe(&s, &mut ws, "ev", &["room:*"]).await;
    s.kv_put("ev", "other", b"1").await;
    s.kv_put("ev", "room:1", br#"{"b":1,"2":[1.0]}"#).await;
    // Per-user values are private: never broadcast.
    let r = s
        .send("PUT", "ev.localhost", "/__me/kv/room:x", &[], b"1")
        .await;
    assert_eq!(r.status, 200);
    assert!(
        r.header("set-cookie")
            .is_some_and(|c| c.starts_with("sp_uid="))
    );
    s.send("DELETE", "ev.localhost", "/__kv/room:1", &[], b"")
        .await;
    assert_eq!(
        next_text(&mut ws).await,
        r#"{"type":"kv","data":{"key":"room:1","action":"set","value":{"b":1,"2":[1.0]}}}"#
    );
    assert_eq!(
        next_text(&mut ws).await,
        r#"{"type":"kv","data":{"key":"room:1","action":"delete"}}"#
    );

    // Unknown messages are ignored and don't close the socket.
    ws.send(Message::text("not json")).await.expect("send");
    ws.send(Message::binary(b"{}".to_vec()))
        .await
        .expect("send");
    s.kv_put("ev", "room:2", b"2").await;
    assert!(next_text(&mut ws).await.contains(r#""key":"room:2""#));

    // Deleting the site closes its sockets with 4000.
    let mut other = s.ws("ev").await;
    assert_eq!(s.state.events().socket_count("ev"), 2);
    let r = s
        .send(
            "DELETE",
            "localhost",
            "/api/sites/ev",
            &[("Authorization", "Bearer secret")],
            b"",
        )
        .await;
    assert_eq!(r.status, 200);
    for w in [&mut ws, &mut other] {
        let close = loop {
            match tokio::time::timeout(Duration::from_secs(5), w.next())
                .await
                .expect("close in time")
            {
                Some(Ok(Message::Close(c))) => break c.expect("close frame"),
                Some(Ok(_)) => continue,
                other => panic!("expected a close frame, got {other:?}"),
            }
        };
        assert_eq!(
            (u16::from(close.code), close.reason.as_str()),
            (4000, "site deleted")
        );
    }
    assert_eq!(s.state.events().socket_count("ev"), 0);
}

#[tokio::test]
async fn a_client_that_stops_reading_never_blocks_writers() {
    let s = Server::start(&[
        ("SINGLEPAGE_RL_WRITE_RPS", "100000"),
        ("SINGLEPAGE_RL_WRITE_BURST", "100000"),
    ])
    .await;
    s.create_site("slow").await;
    let mut ws = s.ws("slow").await;
    subscribe(&s, &mut ws, "slow", &["*"]).await;
    // A healthy socket alongside, to show the slow one doesn't hold others up.
    let mut fast = s.ws("slow").await;
    subscribe(&s, &mut fast, "slow", &["big"]).await;

    // ~25 MB of frames at a socket that reads nothing: far beyond its queue
    // plus the kernel's socket buffers.
    let value = format!("\"{}\"", "x".repeat(200 * 1024));
    let t0 = Instant::now();
    for i in 0..125 {
        assert_eq!(
            s.kv_put("slow", "big", value.as_bytes()).await.status,
            200,
            "write {i}"
        );
        // Keep the healthy socket drained.
        assert!(next_text(&mut fast).await.contains(r#""key":"big""#));
    }
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "writers were held up: {:?}",
        t0.elapsed()
    );
    // The slow socket was dropped from the site...
    assert_eq!(s.state.events().socket_count("slow"), 1);
    // ...and, once it reads again, finds a 1013 close after what was queued.
    let mut frames = 0;
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("progress")
        {
            Some(Ok(Message::Text(_))) => frames += 1,
            Some(Ok(Message::Close(c))) => break c.expect("close frame"),
            Some(Ok(_)) => {}
            other => panic!("expected frames then a close, got {other:?}"),
        }
    };
    assert_eq!(
        (u16::from(close.code), close.reason.as_str()),
        (1013, "too slow")
    );
    assert!(
        frames < 125,
        "every frame was delivered; the queue never overflowed"
    );
}

#[tokio::test]
async fn unknown_sites_refuse_and_non_upgrades_are_426() {
    let s = Server::start(&[]).await;
    // No site, no socket: the handshake is refused with the JSON 404.
    let mut req = format!("ws://{}/__events", s.addr)
        .into_client_request()
        .expect("request");
    req.headers_mut()
        .insert("host", "nosuch.localhost".parse().expect("hv"));
    match tokio_tungstenite::connect_async(req).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 404);
            assert!(resp.headers().get("set-cookie").is_none());
        }
        other => panic!("expected a refused handshake, got {other:?}"),
    }
    assert_eq!(s.state.events().socket_count("nosuch"), 0);

    s.create_site("ev").await;
    let mut ws = s.ws("ev").await;
    ws.send(Message::text(r#"{"type":"sub","patterns":["*"]}"#))
        .await
        .expect("send");
    assert_eq!(s.state.events().socket_count("ev"), 1);
    let r = s.send("GET", "ev.localhost", "/__events", &[], b"").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (426, r#"{"error":"expected a WebSocket upgrade"}"#)
    );
    drop(ws);
    for _ in 0..100 {
        if s.state.events().socket_count("ev") == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("a closed client was never deregistered");
}

#[tokio::test]
async fn rate_limits_fall_back_to_the_peer_address() {
    let s = Server::start(&[
        ("SINGLEPAGE_RL_WRITE_RPS", "0.0001"),
        ("SINGLEPAGE_RL_WRITE_BURST", "2"),
        ("SINGLEPAGE_RL_FN_RPS", "0.0001"),
        ("SINGLEPAGE_RL_FN_BURST", "1"),
    ])
    .await;
    s.create_site("rl").await;
    assert_eq!(s.kv_put("rl", "a", b"1").await.status, 200);
    assert_eq!(s.kv_put("rl", "a", b"1").await.status, 200);
    let r = s.kv_put("rl", "a", b"1").await;
    assert_eq!(r.status, 429);
    assert_eq!(r.header("retry-after"), Some("1"));
    assert_eq!(r.body, r#"{"error":"rate limited"}"#);
    assert!(
        r.header("set-cookie")
            .is_some_and(|c| c.starts_with("sp_uid="))
    );
    // Another client IP (via the proxy header) has its own bucket.
    let r = s
        .send(
            "PUT",
            "rl.localhost",
            "/__kv/a",
            &[("X-Forwarded-For", "203.0.113.9")],
            b"1",
        )
        .await;
    assert_eq!(r.status, 200);
    // The fn bucket is separate.
    assert_eq!(
        s.send("GET", "rl.localhost", "/__fn/x", &[], b"")
            .await
            .status,
        404
    );
    assert_eq!(
        s.send("GET", "rl.localhost", "/__fn/x", &[], b"")
            .await
            .status,
        429
    );
    // An unknown site is a 404 before any limiting.
    for _ in 0..3 {
        assert_eq!(
            s.send("GET", "nope.localhost", "/__fn/x", &[], b"")
                .await
                .status,
            404
        );
    }
}
