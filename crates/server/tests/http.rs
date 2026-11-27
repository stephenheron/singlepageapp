//! End-to-end tests: start the server on an ephemeral port over a temp sites
//! dir and talk raw HTTP/1.1 to it (exact control over the request bytes,
//! no client-side normalisation of paths or headers).

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use singlepage_server::{AppState, Config, inject, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct Server {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
    sites: tempfile::TempDir,
}

impl Server {
    async fn start(setup: impl FnOnce(&Path), env: &[(&str, &str)]) -> Server {
        let sites = tempfile::tempdir().expect("tempdir");
        setup(sites.path());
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
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve(listener, AppState::new(config), async {
            let _ = rx.await;
        }));
        Server {
            addr,
            stop: Some(tx),
            task,
            sites,
        }
    }

    /// Send raw request bytes (the caller includes `Connection: close`).
    async fn raw(&self, request: &[u8]) -> Response {
        let mut s = TcpStream::connect(self.addr).await.expect("connect");
        s.write_all(request).await.expect("write");
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf))
            .await
            .expect("response within 5s")
            .expect("read");
        Response::parse(&buf)
    }

    async fn req(
        &self,
        method: &str,
        host: &str,
        target: &str,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut r = format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for (k, v) in headers {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        r.push_str("\r\n");
        self.raw(r.as_bytes()).await
    }

    async fn get(&self, host: &str, target: &str) -> Response {
        self.req("GET", host, target, &[]).await
    }

    /// A request with a body (Content-Length set from it).
    async fn send(
        &self,
        method: &str,
        host: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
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
        self.raw(&bytes).await
    }

    /// `POST /api/sites` with the admin token: (name, deployKey).
    async fn create_site(&self, name: &str) -> (String, String) {
        let r = self
            .send(
                "POST",
                "localhost",
                "/api/sites",
                &[("Authorization", "Bearer secret")],
                format!(r#"{{"name":"{name}"}}"#).as_bytes(),
            )
            .await;
        assert_eq!(r.status, 201, "{}", r.text());
        let v: serde_json::Value = serde_json::from_slice(&r.body).expect("json");
        (
            v["name"].as_str().expect("name").to_owned(),
            v["deployKey"].as_str().expect("key").to_owned(),
        )
    }

    async fn put_file(&self, site: &str, key: &str, path: &str, body: &[u8]) -> Response {
        let auth = format!("Bearer {key}");
        self.send(
            "PUT",
            "localhost",
            &format!("/api/sites/{site}/files?path={}", encode(path)),
            &[("Authorization", &auth)],
            body,
        )
        .await
    }

    async fn delete_file(&self, site: &str, key: &str, path: &str) -> Response {
        let auth = format!("Bearer {key}");
        self.send(
            "DELETE",
            "localhost",
            &format!("/api/sites/{site}/files?path={}", encode(path)),
            &[("Authorization", &auth)],
            b"",
        )
        .await
    }
}

/// `encodeURIComponent` for the ASCII test paths used here.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn parse(raw: &[u8]) -> Response {
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status = status_line
            .split(' ')
            .nth(1)
            .expect("status")
            .parse()
            .expect("numeric status");
        let headers = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        Response {
            status,
            headers,
            body: raw[split + 4..].to_vec(),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn demo_site(root: &Path) {
    let public = root.join("demo/public");
    std::fs::create_dir_all(public.join("sub")).expect("mkdir");
    std::fs::write(
        public.join("index.html"),
        "<html><head><title> Demo </title></head><body>hi</body></html>",
    )
    .expect("write");
    std::fs::write(public.join("sub/index.html"), "<p>sub</p>").expect("write");
    std::fs::write(public.join("style.css"), "body{}").expect("write");
    std::fs::write(public.join("range.txt"), "0123456789abcdefghij").expect("write");
    std::fs::write(public.join("blob.bin"), [0u8, 1, 2, 3]).expect("write");
    std::fs::write(root.join("demo/.env"), "SECRET=1").expect("write");
}

const TAG: &str = r#"<script type="module" src="/__inject.js"></script>"#;

#[tokio::test]
async fn up_and_head_semantics() {
    let s = Server::start(|_| {}, &[]).await;
    let r = s.get("anything.example", "/up").await;
    assert_eq!((r.status, r.text().as_str()), (200, "ok"));
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));

    // HEAD has GET's headers and no body.
    let r = s.req("HEAD", "localhost", "/up", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.header("content-length"), Some("2"));
    assert!(r.body.is_empty());

    // Other methods are refused.
    let r = s.send("POST", "localhost", "/up", &[], b"").await;
    assert_eq!(
        (r.status, r.text().as_str(), r.header("allow")),
        (405, r#"{"error":"method not allowed"}"#, Some("GET, HEAD"))
    );
}

#[tokio::test]
async fn static_files_and_injection() {
    let s = Server::start(demo_site, &[]).await;
    let r = s.get("demo.localhost:3000", "/").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(
        r.text(),
        format!("<html><head><title> Demo </title></head><body>hi{TAG}\n</body></html>")
    );

    let r = s.get("DEMO.localhost.", "/sub/").await;
    assert_eq!(r.text(), format!("<p>sub</p>{TAG}"));

    let r = s.get("demo.localhost", "/style.css?v=2").await;
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, Some("text/css; charset=utf-8"))
    );
    assert_eq!(r.header("content-disposition"), None);
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert!(r.header("last-modified").is_some());
    let etag = r.header("etag").expect("etag").to_owned();

    // Revalidation: the same ETag or a date at/after Last-Modified is a 304.
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/style.css",
            &[("If-None-Match", &etag)],
        )
        .await;
    assert_eq!((r.status, r.body.len()), (304, 0));
    assert_eq!(r.header("etag"), Some(etag.as_str()));
    let lm = s.get("demo.localhost", "/style.css").await;
    let lm = lm
        .header("last-modified")
        .expect("last-modified")
        .to_owned();
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/style.css",
            &[("If-Modified-Since", &lm)],
        )
        .await;
    assert_eq!(r.status, 304);
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/style.css",
            &[("If-None-Match", "\"other\"")],
        )
        .await;
    assert_eq!(r.status, 200);

    let r = s.get("demo.localhost", "/blob.bin").await;
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(r.header("content-disposition"), None);
    assert_eq!(r.body, [0, 1, 2, 3]);

    let r = s.req("HEAD", "demo.localhost", "/style.css", &[]).await;
    assert_eq!(r.header("content-type"), Some("text/css; charset=utf-8"));
    assert_eq!(r.header("content-length"), Some("6"));
    assert!(r.body.is_empty());

    // An injected page's ETag and length describe the page as served.
    let page = s.get("demo.localhost", "/").await;
    let etag = page.header("etag").expect("etag").to_owned();
    assert_eq!(
        page.header("content-length"),
        Some(page.body.len().to_string().as_str())
    );
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/index.html",
            &[("If-None-Match", &etag)],
        )
        .await;
    assert_eq!(r.status, 304);

    // Only GET and HEAD.
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let r = s
            .send(method, "demo.localhost", "/style.css", &[], b"x")
            .await;
        assert_eq!(r.status, 405, "{method}");
        assert_eq!(r.header("allow"), Some("GET, HEAD"));
        assert_eq!(r.text(), r#"{"error":"method not allowed"}"#);
    }

    // A directory without its slash redirects when it has an index.
    let r = s.get("demo.localhost", "/sub?x=1").await;
    assert_eq!((r.status, r.header("location")), (301, Some("/sub/?x=1")));
}

#[tokio::test]
async fn not_found_forbidden_and_errors() {
    let s = Server::start(demo_site, &[]).await;
    let not_found = r#"{"error":"not found"}"#;
    let forbidden = r#"{"error":"forbidden"}"#;
    for (target, status, body) in [
        ("/nope.txt", 404, not_found),
        ("/../.env", 404, not_found), // dot segments resolve in the URL first
        ("/%2e%2e/.env", 404, not_found), // ...encoded ones too
        ("/..%2F.env", 403, forbidden), // but %2F only after decoding
        ("/sub%2F..%2F..%2F.env", 403, forbidden),
        (
            "/%zz",
            400,
            r#"{"error":"malformed percent-encoding in path"}"#,
        ),
        ("/a%00b", 400, r#"{"error":"path contains a NUL byte"}"#),
    ] {
        let r = s.get("demo.localhost", target).await;
        assert_eq!((r.status, r.text().as_str()), (status, body), "{target}");
        assert_eq!(
            r.header("content-type"),
            Some("application/json"),
            "{target}"
        );
    }
    let r = s.get("missing.localhost", "/").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (404, r#"{"error":"unknown site"}"#)
    );
    let r = s.get("example.com", "/").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (404, r#"{"error":"unknown host"}"#)
    );
    let r = s.get("LOCALHOST", "/").await; // the apex check is case-sensitive
    assert_eq!(
        (r.status, r.text().as_str()),
        (404, r#"{"error":"unknown host"}"#)
    );
}

#[tokio::test]
async fn ranges() {
    let s = Server::start(demo_site, &[]).await;
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=2-5")],
        )
        .await;
    assert_eq!((r.status, r.text().as_str()), (206, "2345"));
    assert_eq!(r.header("content-range"), Some("bytes 2-5/20"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=-3")],
        )
        .await;
    assert_eq!((r.status, r.text().as_str()), (206, "hij"));
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=40-")],
        )
        .await;
    assert_eq!(
        (r.status, r.header("content-range")),
        (416, Some("bytes */20"))
    );
    assert!(r.body.is_empty());
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=0-1,4-5")],
        )
        .await;
    assert_eq!(r.status, 200);
    // Only GET honours Range.
    let r = s
        .req(
            "HEAD",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=2-5")],
        )
        .await;
    assert_eq!((r.status, r.header("content-length")), (200, Some("20")));
    // HTML pages are ranged as served.
    let r = s
        .req("GET", "demo.localhost", "/", &[("Range", "bytes=0-5")])
        .await;
    assert_eq!((r.status, r.text().as_str()), (206, "<html>"));
    // If-Range with a stale validator sends the whole body.
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/range.txt",
            &[("Range", "bytes=2-5"), ("If-Range", "\"stale\"")],
        )
        .await;
    assert_eq!((r.status, r.body.len()), (200, 20));
}

#[tokio::test]
async fn host_validation() {
    let s = Server::start(demo_site, &[]).await;
    // Every route needs a usable `host[:port]`.
    for host in [
        "",
        "a b",
        "localhost:99999",
        "user@demo.localhost",
        "[::1",
        "a/b",
    ] {
        let r = s.get(host, "/up").await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (400, r#"{"error":"invalid Host header"}"#),
            "{host:?}"
        );
        assert_eq!(r.header("content-type"), Some("application/json"));
    }
    // HTTP/1.1 requires Host.
    let r = s
        .raw(b"GET /up HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (400, r#"{"error":"missing Host header"}"#)
    );
    let r = s
        .raw(b"OPTIONS * HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn allow_domain_gate() {
    let s = Server::start(demo_site, &[]).await;
    for (domain, ok) in [
        ("localhost", true),
        ("LOCALHOST:443", true),
        ("demo.localhost", true),
        ("demo.localhost.", true),
        ("missing.localhost", false),
        ("localhost.", false),
        ("", false),
    ] {
        let r = s
            .get(
                "whatever",
                &format!("/internal/allow_domain?domain={domain}"),
            )
            .await;
        let expected = if ok {
            (200, "ok")
        } else {
            (404, r#"{"error":"unknown host"}"#)
        };
        assert_eq!((r.status, r.text().as_str()), expected, "{domain:?}");
    }
    let r = s.get("localhost", "/internal/allow_domain").await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn reserved_routes() {
    let s = Server::start(demo_site, &[]).await;
    let r = s.get("demo.localhost", "/__inject.js").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert_eq!(r.body, inject::INJECT_JS.as_bytes());
    // Not on a subdomain without a site.
    let r = s.get("missing.localhost", "/__inject.js").await;
    assert_eq!((r.status, r.header("set-cookie")), (404, None));

    let r = s.get("demo.localhost", "/__events").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (426, r#"{"error":"expected a WebSocket upgrade"}"#)
    );
    // An incomplete handshake is not an upgrade either.
    let r = s
        .req(
            "GET",
            "demo.localhost",
            "/__events",
            &[("Upgrade", "websocket")],
        )
        .await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (426, r#"{"error":"expected a WebSocket upgrade"}"#)
    );
    assert_eq!(r.header("set-cookie"), None);
    for path in ["/__fn", "/__fn/hello"] {
        let r = s.get("demo.localhost", path).await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (404, r#"{"error":"not found"}"#),
            "{path}"
        );
        assert!(
            r.header("set-cookie")
                .is_some_and(|c| c.starts_with("sp_uid="))
        );
    }
    for path in ["/", "/__fn/hello", "/__kv", "/__me", "/__events"] {
        let r = s.get("missing.localhost", path).await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (404, r#"{"error":"unknown site"}"#),
            "{path}"
        );
        assert_eq!(r.header("set-cookie"), None, "{path}");
    }
    // Look-alikes are plain static paths.
    assert_eq!(s.get("demo.localhost", "/__kvx").await.status, 404);
}

#[tokio::test]
async fn api_is_host_agnostic() {
    let s = Server::start(demo_site, &[]).await;
    for host in ["demo.localhost", "example.com"] {
        let r = s.get(host, "/api/nope").await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (404, r#"{"error":"not found"}"#)
        );
        assert_eq!(r.header("content-type"), Some("application/json"));
        let r = s
            .req("POST", host, "/api/sites", &[("Content-Length", "0")])
            .await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (401, r#"{"error":"unauthorized"}"#)
        );
        let r = s.get(host, "/api/sites/demo/domains").await;
        assert_eq!(r.status, 401);
    }
    // `/api` without the slash is not the API.
    assert_eq!(
        s.get("demo.localhost", "/api").await.text(),
        r#"{"error":"not found"}"#
    );
}

#[tokio::test]
async fn apex_listing() {
    let s = Server::start(
        |root| {
            demo_site(root);
            std::fs::create_dir_all(root.join("other/public")).expect("mkdir");
            std::fs::write(root.join("stray-file"), "").expect("write");
        },
        &[],
    )
    .await;
    let r = s
        .req(
            "GET",
            "localhost:8080",
            "/",
            &[("X-Forwarded-Proto", "https")],
        )
        .await;
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, Some("text/html; charset=utf-8"))
    );
    let page = r.text();
    assert!(page.starts_with("<!doctype html>"));
    assert!(page.contains(r#"<a class="card" href="https://demo.localhost:8080/">"#));
    assert!(page.contains(r#"<span class="title">Demo</span>"#));
    assert!(page.contains(r#"<span class="title">other</span>"#)); // no index.html: name
    assert!(page.contains(r#"<span class="sub">other.localhost</span>"#));
    assert!(!page.contains("stray-file"));
    assert!(page.contains("Deployed just now"));
    // Listing sites never creates their databases.
    assert!(!s.sites.path().join("demo/data").exists());
    assert!(!s.sites.path().join("other/data").exists());
    // Any path on the apex host is the listing.
    assert_eq!(
        s.get("localhost", "/whatever").await.text(),
        s.get("localhost", "/").await.text()
    );

    let empty = Server::start(|_| {}, &[]).await;
    assert!(
        empty
            .get("localhost", "/")
            .await
            .text()
            .contains("No sites found in <code>./sites</code> yet.")
    );
}

#[tokio::test]
async fn body_cap() {
    let s = Server::start(demo_site, &[("SINGLEPAGE_MAX_BODY_BYTES", "10")]).await;
    // At the cap the request is routed (and /up refuses POST); over it, it isn't.
    let ok = s.raw(b"POST /up HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789").await;
    assert_eq!(ok.status, 405);
    let over = s
        .raw(b"POST /up HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\n\r\n01234567890")
        .await;
    assert_eq!(over.status, 413);
    assert_eq!(over.header("connection"), Some("close"));
    assert_eq!(over.text(), r#"{"error":"request body too large"}"#);
}

#[tokio::test]
async fn graceful_shutdown() {
    let mut s = Server::start(demo_site, &[]).await;
    assert_eq!(s.get("localhost", "/up").await.status, 200);
    if let Some(stop) = s.stop.take() {
        let _ = stop.send(());
    }
    let res = tokio::time::timeout(Duration::from_secs(5), &mut s.task).await;
    assert!(
        matches!(res, Ok(Ok(Ok(())))),
        "server stops cleanly: {res:?}"
    );
    assert!(TcpStream::connect(s.addr).await.is_err(), "listener closed");
}

#[tokio::test]
async fn site_lifecycle() {
    let s = Server::start(|_| {}, &[]).await;
    let sites = s.sites.path().to_owned();
    let (name, key) = s.create_site("  My Cool Site!  ").await;
    assert_eq!(name, "my-cool-site");
    assert!(key.starts_with("sp_") && key.len() == 46);
    assert!(sites.join("my-cool-site/data/site.sqlite").is_file());
    assert!(sites.join("my-cool-site/data/kv.sqlite").is_file());
    assert_eq!(s.create_site("my cool site").await.0, "my-cool-site-1");

    // Response shape and origin.
    let r = s
        .send(
            "POST",
            "example.com",
            "/api/sites",
            &[
                ("Authorization", "Bearer secret"),
                ("X-Forwarded-Proto", "https"),
            ],
            b"\xEF\xBB\xBF{\"name\":\"bom\"}",
        )
        .await;
    assert_eq!(r.status, 201);
    let body = r.text();
    assert!(
        body.starts_with(r#"{"name":"bom","url":"https://bom.localhost/","deployKey":"sp_"#),
        "{body}"
    );

    // Uploads are scoped to the site's own key.
    let r = s.put_file(&name, &key, "public/hello.txt", b"hi").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, r#"{"ok":true,"path":"public/hello.txt"}"#)
    );
    assert_eq!(
        s.get("my-cool-site.localhost", "/hello.txt").await.text(),
        "hi"
    );
    assert_eq!(
        s.put_file(&name, "secret", "public/x", b"x").await.status,
        401
    );
    let other_key = s.create_site("other").await.1;
    assert_eq!(
        s.put_file(&name, &other_key, "public/x", b"x").await.status,
        401
    );

    // Rotation invalidates the old key.
    let r = s
        .send(
            "POST",
            "localhost",
            &format!("/api/sites/{name}/deploy-key"),
            &[("Authorization", "Bearer secret")],
            b"",
        )
        .await;
    assert_eq!(r.status, 200);
    let v: serde_json::Value = serde_json::from_slice(&r.body).expect("json");
    let new_key = v["deployKey"].as_str().expect("key").to_owned();
    assert_eq!(s.put_file(&name, &key, "public/a", b"a").await.status, 401);
    assert_eq!(
        s.put_file(&name, &new_key, "public/a", b"a").await.status,
        200
    );

    // Delete: soft file delete, then the whole site.
    let r = s.delete_file(&name, &new_key, "public/a").await;
    assert_eq!(r.text(), r#"{"ok":true,"path":"public/a","deleted":true}"#);
    assert!(!sites.join("my-cool-site/public/a").exists());
    let host = "my-cool-site.localhost";
    assert_eq!(
        s.send("PUT", host, "/__kv/k", &[], b"\"old\"").await.status,
        200
    );
    let r = s
        .send(
            "DELETE",
            "localhost",
            "/api/sites/my-cool-site",
            &[("Authorization", "Bearer secret")],
            b"",
        )
        .await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, r#"{"ok":true,"name":"my-cool-site","deleted":true}"#)
    );
    assert!(!sites.join("my-cool-site").exists());
    // Nothing is left beside it (the directory was renamed aside, then removed).
    let mut left: Vec<String> = std::fs::read_dir(&sites)
        .expect("ls")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
        .collect();
    left.sort();
    assert_eq!(left, ["bom", "my-cool-site-1", "other"]);
    assert_eq!(
        s.get(host, "/__kv/k").await.text(),
        r#"{"error":"unknown site"}"#
    );
    assert_eq!(s.get(host, "/hello.txt").await.status, 404);
    let r = s.put_file(&name, &new_key, "public/x", b"x").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (404, r#"{"error":"unknown site"}"#)
    );
    assert!(!sites.join("my-cool-site").exists(), "not recreated");
    let r = s
        .get("x", "/internal/allow_domain?domain=my-cool-site.localhost")
        .await;
    assert_eq!(r.status, 404);

    // A recreated site of the same name starts fresh.
    let (again, again_key) = s.create_site("my-cool-site").await;
    assert_eq!(again, "my-cool-site");
    assert_eq!(s.get(host, "/__kv/k").await.status, 404);
    assert_eq!(s.get(host, "/__kv").await.text(), "[]");
    assert_eq!(
        s.put_file(&again, &new_key, "public/x", b"x").await.status,
        401
    );
    assert_eq!(
        s.put_file(&again, &again_key, "public/x", b"x")
            .await
            .status,
        200
    );

    // Name validation on delete.
    for (target, status, body) in [
        (
            "/api/sites/Bad_Name",
            400,
            r#"{"error":"invalid site name"}"#,
        ),
        ("/api/sites/..", 404, r#"{"error":"not found"}"#), // normalised away by URL parsing
        (
            "/api/sites/%2E%2E%2Fx",
            400,
            r#"{"error":"invalid site name"}"#,
        ),
        ("/api/sites/nope", 404, r#"{"error":"unknown site"}"#),
    ] {
        let r = s
            .send(
                "DELETE",
                "localhost",
                target,
                &[("Authorization", "Bearer secret")],
                b"",
            )
            .await;
        assert_eq!((r.status, r.text().as_str()), (status, body), "{target}");
    }
}

#[tokio::test]
async fn an_upload_finishing_after_its_site_is_deleted_does_not_recreate_it() {
    let s = Server::start(|_| {}, &[]).await;
    let sites = s.sites.path().to_owned();
    let (name, key) = s.create_site("ghost").await;

    // Start the upload: headers (authorised) and half the body.
    let mut up = TcpStream::connect(s.addr).await.expect("connect");
    let head = format!(
        "PUT /api/sites/{name}/files?path=public/late.html HTTP/1.1\r\nHost: localhost\r\n\
         Connection: close\r\nAuthorization: Bearer {key}\r\nContent-Length: 4\r\n\r\nla"
    );
    up.write_all(head.as_bytes()).await.expect("write");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Delete the site while the body is still arriving, then finish it.
    let r = s
        .send(
            "DELETE",
            "localhost",
            &format!("/api/sites/{name}"),
            &[("Authorization", "Bearer secret")],
            b"",
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    up.write_all(b"te").await.expect("write");
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), up.read_to_end(&mut buf))
        .await
        .expect("response within 5s")
        .expect("read");
    let r = Response::parse(&buf);
    assert_eq!(
        (r.status, r.text().as_str()),
        (404, r#"{"error":"unknown site"}"#)
    );
    assert!(!sites.join(&name).exists());
}

#[tokio::test]
async fn upload_paths_are_validated() {
    let s = Server::start(|_| {}, &[]).await;
    let sites = s.sites.path().to_owned();
    let (name, key) = s.create_site("paths").await;
    for path in [
        "public/a/b/c.bin",
        "server/fn.js",
        "cron/job.js",
        "singlepage.json",
        ".env",
    ] {
        let r = s.put_file(&name, &key, path, &[0, 1, 250, 255]).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(
            std::fs::read(sites.join("paths").join(path)).expect("read"),
            [0, 1, 250, 255]
        );
    }
    for path in [
        "public/../data/site.sqlite",
        "public/../server/x.js",
        "/public/x",
        "public/./x",
        "public//x",
        "public/",
        "public\\x",
        "data/kv.sqlite",
        "../other/public/x",
    ] {
        let r = s.put_file(&name, &key, path, b"x").await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (400, r#"{"error":"path not allowed"}"#),
            "{path:?}"
        );
        let r = s.delete_file(&name, &key, path).await;
        assert_eq!(r.status, 400, "delete {path:?}");
    }
    assert!(sites.join("paths/data/site.sqlite").is_file());
    let r = s.put_file(&name, &key, "public/a", b"x").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (400, r#"{"error":"path is a directory"}"#)
    );
    let r = s.put_file(&name, &key, "public/a/b/c.bin/d", b"x").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (400, r#"{"error":"path conflicts with an existing file"}"#)
    );
    let r = s.delete_file(&name, &key, "public/a").await;
    assert_eq!(r.status, 400);
    let r = s
        .send(
            "PUT",
            "localhost",
            &format!("/api/sites/{name}/files"),
            &[("Authorization", &format!("Bearer {key}"))],
            b"x",
        )
        .await;
    assert_eq!(r.text(), r#"{"error":"'path' query param is required"}"#);
    // deployed_at is recorded.
    let c = rusqlite::Connection::open(sites.join("paths/data/site.sqlite")).expect("open");
    let at: String = c
        .query_row(
            "SELECT value FROM meta WHERE key = 'deployed_at'",
            [],
            |r| r.get(0),
        )
        .expect("deployed_at");
    assert!(at.parse::<u64>().expect("number") > 1_700_000_000_000);
}

#[tokio::test]
async fn kv_over_http() {
    let s = Server::start(|_| {}, &[("SINGLEPAGE_MAX_SITE_KV_ROWS", "3")]).await;
    let (name, _) = s.create_site("kv").await;
    let host = format!("{name}.localhost");
    let h = host.as_str();
    assert_eq!(s.get(h, "/__kv").await.text(), "[]");
    let r = s
        .send("PUT", h, "/__kv/a%2Fb%20c", &[], b"{ \"x\": 1 }")
        .await;
    assert_eq!((r.status, r.text().as_str()), (200, r#"{"ok":true}"#));
    let r = s.get(h, "/__kv/a/b%20c").await;
    assert_eq!(r.text(), "{ \"x\": 1 }");
    assert_eq!(r.header("content-type"), Some("application/json"));
    // A BOM is dropped and invalid UTF-8 replaced.
    s.send("PUT", h, "/__kv/t", &[], b"\xEF\xBB\xBF\"a\xFFb\"")
        .await;
    assert_eq!(s.get(h, "/__kv/t").await.text(), "\"a\u{FFFD}b\"");
    // Values must be JSON.
    for bad in [&b"plain text"[..], b"", b"{", b"1 2"] {
        let r = s.send("PUT", h, "/__kv/bad", &[], bad).await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (400, r#"{"error":"value must be JSON"}"#)
        );
    }
    let r = s.get(h, "/__kv/missing").await;
    assert_eq!((r.status, r.text().as_str()), (404, "null"));
    let r = s.get(h, "/__kv/user:x:k").await;
    assert_eq!((r.status, r.text().as_str()), (404, "null"));
    let r = s.get(h, "/__kv/%E0%A4%A").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (400, r#"{"error":"malformed key encoding"}"#)
    );
    let r = s.send("POST", h, "/__kv/x", &[], b"1").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (405, r#"{"error":"method not allowed"}"#)
    );
    assert_eq!(s.req("HEAD", h, "/__kv", &[]).await.status, 405);
    // Value cap: exactly 256 KB is fine, one more byte is 413.
    let mut max = vec![b'a'; 256 * 1024];
    (max[0], max[256 * 1024 - 1]) = (b'"', b'"');
    assert_eq!(s.send("PUT", h, "/__kv/max", &[], &max).await.status, 200);
    let mut over = max.clone();
    over.insert(1, b'a');
    let r = s.send("PUT", h, "/__kv/over", &[], &over).await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (413, r#"{"error":"value too large"}"#)
    );
    // Row quota (3): a, t, max exist.
    let r = s.send("PUT", h, "/__kv/fourth", &[], b"1").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (507, r#"{"error":"storage quota exceeded"}"#)
    );
    let r = s.send("DELETE", h, "/__kv/t", &[], b"").await;
    assert_eq!(r.text(), r#"{"ok":true}"#);
    assert_eq!(
        s.send("PUT", h, "/__kv/fourth", &[], b"1").await.status,
        200
    );
    assert_eq!(
        s.get(h, "/__kv").await.text(),
        r#"["a/b c","fourth","max"]"#
    );
    // Unknown sites.
    assert_eq!(
        s.get("nosuch.localhost", "/__kv").await.text(),
        r#"{"error":"unknown site"}"#
    );
}

#[tokio::test]
async fn refuses_a_database_with_an_unknown_schema_version() {
    let s = Server::start(
        |root| {
            std::fs::create_dir_all(root.join("future/public")).expect("mkdir");
            std::fs::create_dir_all(root.join("future/data")).expect("mkdir");
            let c = rusqlite::Connection::open(root.join("future/data/kv.sqlite")).expect("open");
            c.execute_batch(
                "PRAGMA application_id = 0x53506b76; PRAGMA user_version = 2; CREATE TABLE kv (k);",
            )
            .expect("seed");
        },
        &[],
    )
    .await;
    let h = "future.localhost";
    let r = s.get(h, "/__kv/k").await;
    assert_eq!(r.status, 500);
    // The file is left as it was.
    let c = rusqlite::Connection::open(s.sites.path().join("future/data/kv.sqlite")).expect("open");
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(version, 2);
    // Static files don't touch the databases.
    assert_eq!(s.get(h, "/").await.status, 404);
}

/// Poll `f` every 50 ms for up to `secs` seconds.
async fn eventually<F, Fut>(secs: u64, mut f: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if f().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_functions_end_to_end() {
    let s = Server::start(|_| {}, &[]).await;
    let (site, key) = s.create_site("fns").await;
    let host = format!("{site}.localhost");
    assert_eq!(
        s.put_file(
            &site,
            &key,
            "server/echo.js",
            br#"export default (req, ctx) => { ctx.kv.set("seen", req.query.n); return { req, user: ctx.user.id, env: ctx.env }; };"#,
        )
        .await
        .status,
        200
    );
    s.put_file(&site, &key, ".env", b"A=1\n").await;
    let r = s
        .send("POST", &host, "/__fn/echo?n=7", &[("X-A", "b")], b"payload")
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.header("content-type"), Some("application/json"));
    let v: serde_json::Value = serde_json::from_slice(&r.body).expect("json");
    assert_eq!(v["req"]["method"], "POST");
    assert_eq!(v["req"]["path"], "/__fn/echo");
    assert_eq!(v["req"]["query"]["n"], "7");
    assert_eq!(v["req"]["headers"]["x-a"], "b");
    assert_eq!(v["req"]["body"], "payload");
    assert_eq!(v["env"]["A"], "1");
    // ctx.user.id is the id the minted cookie carries.
    let cookie = r.header("set-cookie").expect("cookie");
    let id = v["user"].as_str().expect("user id");
    assert!(cookie.starts_with(&format!("sp_uid={id}.")), "{cookie}");
    // The KV write went through storage: readable over /__kv.
    assert_eq!(s.get(&host, "/__kv/seen").await.text(), r#""7""#);

    // Re-uploading invalidates the cached context.
    s.put_file(
        &site,
        &key,
        "server/v.js",
        b"let n = 0; export default () => ++n;",
    )
    .await;
    assert_eq!(s.get(&host, "/__fn/v").await.text(), "1");
    assert_eq!(s.get(&host, "/__fn/v").await.text(), "2");
    s.put_file(
        &site,
        &key,
        "server/v.js",
        b"let n = 10; export default () => ++n;",
    )
    .await;
    assert_eq!(s.get(&host, "/__fn/v").await.text(), "11");
    s.delete_file(&site, &key, "server/v.js").await;
    assert_eq!(s.get(&host, "/__fn/v").await.status, 404);

    // Errors and path rules.
    s.put_file(
        &site,
        &key,
        "server/boom.js",
        b"export default () => { throw new Error('boom'); };",
    )
    .await;
    let r = s.get(&host, "/__fn/boom").await;
    assert_eq!((r.status, r.text().as_str()), (500, r#"{"error":"boom"}"#));
    assert_eq!(s.get(&host, "/__fn/..%2fcron%2fx").await.status, 404);
    let r = s.get(&host, "/__fn/%E0%A4%A").await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (400, r#"{"error":"malformed percent-encoding in path"}"#)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cron_runs_reschedules_and_stops_on_delete() {
    let s = Server::start(|_| {}, &[]).await;
    let (site, key) = s.create_site("crons").await;
    let host = format!("{site}.localhost");
    let job = br#"export default (e, ctx) => ctx.kv.set("tick", { job: e.job, n: (ctx.kv.get("tick")?.n ?? 0) + 1 });"#;
    s.put_file(&site, &key, "cron/t.js", job).await;
    s.put_file(
        &site,
        &key,
        "singlepage.json",
        br#"{"cron":{"t":"* * * * * *","bad":"nope"}}"#,
    )
    .await;
    let ticked = eventually(4, || async {
        s.get(&host, "/__kv/tick")
            .await
            .text()
            .contains(r#""job":"t""#)
    })
    .await;
    assert!(ticked, "the job ran");
    // The invalid entry was logged under source "cron".
    let db = s.sites.path().join(&site).join("data/site.sqlite");
    let logged: String = rusqlite::Connection::open(&db)
        .expect("db")
        .query_row("SELECT message FROM logs WHERE source = 'cron'", [], |r| {
            r.get(0)
        })
        .expect("log row");
    assert!(
        logged.starts_with(r#"invalid cron expression for "bad": "#),
        "{logged}"
    );

    // An empty config unschedules.
    s.put_file(&site, &key, "singlepage.json", b"{}").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = s.get(&host, "/__kv/tick").await.text();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.get(&host, "/__kv/tick").await.text(), before);

    // Deleting the site stops its jobs.
    s.put_file(
        &site,
        &key,
        "singlepage.json",
        br#"{"cron":{"t":"* * * * * *"}}"#,
    )
    .await;
    let r = s
        .send(
            "DELETE",
            "localhost",
            &format!("/api/sites/{site}"),
            &[("Authorization", "Bearer secret")],
            b"",
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let (again, _) = s.create_site("crons").await;
    assert_eq!(again, site);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.get(&host, "/__kv/tick").await.status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_lets_an_in_flight_function_finish() {
    let mut s = Server::start(|_| {}, &[]).await;
    let (site, key) = s.create_site("slowfn").await;
    s.put_file(
        &site,
        &key,
        "server/slow.js",
        b"export default async () => { await new Promise((r) => setTimeout(r, 800)); return 'done'; };",
    )
    .await;
    let addr = s.addr;
    let call = tokio::spawn(async move {
        let mut c = TcpStream::connect(addr).await.expect("connect");
        c.write_all(
            b"GET /__fn/slow HTTP/1.1\r\nHost: slowfn.localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("write");
        let mut buf = Vec::new();
        c.read_to_end(&mut buf).await.expect("read");
        Response::parse(&buf)
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    if let Some(stop) = s.stop.take() {
        let _ = stop.send(());
    }
    let r = call.await.expect("join");
    assert_eq!((r.status, r.text().as_str()), (200, r#""done""#));
    let res = tokio::time::timeout(Duration::from_secs(5), &mut s.task).await;
    assert!(
        matches!(res, Ok(Ok(Ok(())))),
        "server stops cleanly: {res:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stats_count_page_loads_and_function_calls() {
    // Six function requests fit the bucket; the seventh is a 429.
    let s = Server::start(
        |_| {},
        &[
            ("SINGLEPAGE_RL_FN_RPS", "0.001"),
            ("SINGLEPAGE_RL_FN_BURST", "6"),
        ],
    )
    .await;
    let (site, key) = s.create_site("counted").await;
    let host = format!("{site}.localhost");
    for (path, body) in [
        ("public/index.html", "<p>home</p>"),
        ("public/about/index.html", "<p>about</p>"),
        ("public/style.css", "p{}"),
        ("server/ok.js", "export default () => 'ok';"),
        (
            "server/boom.js",
            "export default () => { throw new Error('boom'); };",
        ),
        (
            "server/busy.js",
            "export default (req, ctx) => ctx.json({}, { status: 503 });",
        ),
        (
            "server/gone.js",
            "export default (req, ctx) => ctx.json({}, { status: 404 });",
        ),
    ] {
        assert_eq!(
            s.put_file(&site, &key, path, body.as_bytes()).await.status,
            200,
            "{path}"
        );
    }

    // Page loads: GET 200 and 304, by resolved file.
    let first = s.get(&host, "/").await;
    assert_eq!(first.status, 200);
    let etag = first.header("etag").expect("etag").to_owned();
    assert_eq!(
        s.req("GET", &host, "/", &[("If-None-Match", &etag)])
            .await
            .status,
        304
    );
    assert_eq!(s.get(&host, "/index.html").await.status, 200);
    assert_eq!(s.get(&host, "/about/").await.status, 200);
    // Not page loads: HEAD, a redirect, an asset, a missing page.
    assert_eq!(s.req("HEAD", &host, "/", &[]).await.status, 200);
    assert_eq!(s.get(&host, "/about").await.status, 301);
    assert_eq!(s.get(&host, "/style.css").await.status, 200);
    assert_eq!(s.get(&host, "/nope.html").await.status, 404);

    // Function calls: 5xx are errors, a missing module and a 429 aren't calls.
    for (path, status) in [
        ("/__fn/ok", 200),
        ("/__fn/ok", 200),
        ("/__fn/boom", 500),
        ("/__fn/busy", 503),
        ("/__fn/gone", 404),
        ("/__fn/missing", 404),
        ("/__fn/ok", 429),
    ] {
        assert_eq!(s.get(&host, path).await.status, status, "{path}");
    }

    let auth = format!("Bearer {key}");
    let stats = |query: &'static str| {
        let (site, auth) = (site.clone(), auth.clone());
        let s = &s;
        async move {
            let r = s
                .req(
                    "GET",
                    "localhost",
                    &format!("/api/sites/{site}/stats{query}"),
                    &[("Authorization", &auth)],
                )
                .await;
            (
                r.status,
                serde_json::from_slice::<serde_json::Value>(&r.body).unwrap_or_default(),
            )
        }
    };
    // Read straight away: the route flushes what is pending first.
    let (status, hourly) = stats("?by=hour&days=1").await;
    assert_eq!(status, 200, "{hourly}");
    let rows: Vec<(String, String, i64, i64)> = hourly["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| {
            assert!(
                r["hour"].as_str().is_some_and(|h| h.ends_with(":00Z")),
                "{r}"
            );
            assert!(r.get("day").is_none(), "{r}");
            (
                r["kind"].as_str().expect("kind").to_owned(),
                r["name"].as_str().expect("name").to_owned(),
                r["calls"].as_i64().expect("calls"),
                r["errors"].as_i64().expect("errors"),
            )
        })
        .collect();
    let row = |k: &str, n: &str, c: i64, e: i64| (k.to_owned(), n.to_owned(), c, e);
    assert_eq!(
        rows,
        [
            row("fn", "server/boom.js", 1, 1),
            row("fn", "server/busy.js", 1, 1),
            row("fn", "server/gone.js", 1, 0),
            row("fn", "server/ok.js", 2, 0),
            row("page", "about/index.html", 1, 0),
            row("page", "index.html", 3, 0),
        ],
        "{hourly}"
    );
    assert_eq!(hourly["from"], hourly["to"]);

    let (status, daily) = stats("").await;
    assert_eq!(status, 200);
    let to = daily["to"].as_str().expect("to");
    assert_eq!(daily["rows"][5]["day"], to);
    assert_eq!(daily["rows"][5]["calls"], 3);
    assert_eq!(daily["rows"].as_array().map(Vec::len), Some(6));
    assert!(daily["from"].as_str().expect("from") < to);

    for (query, status) in [
        ("?days=0", 400),
        ("?days=91", 400),
        ("?days=x", 400),
        ("?by=week", 400),
        ("?days=90&by=day", 200),
    ] {
        assert_eq!(stats(query).await.0, status, "{query}");
    }
    let wrong = s
        .req(
            "GET",
            "localhost",
            &format!("/api/sites/{site}/stats"),
            &[("Authorization", "Bearer nope")],
        )
        .await;
    assert_eq!(wrong.status, 401);
    let unknown = s
        .req(
            "GET",
            "localhost",
            "/api/sites/nobody/stats",
            &[("Authorization", &auth)],
        )
        .await;
    assert_eq!(unknown.status, 404);
}
