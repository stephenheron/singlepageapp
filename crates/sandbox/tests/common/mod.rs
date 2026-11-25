//! Shared test support: a sandbox over a temp sites dir with the in-memory host,
//! and a small local HTTP/1.1 target server for fetch tests (the same routes as
//! the target servers in src/sandbox-runtime.test.ts and conformance/sandbox.test.ts).
#![allow(dead_code, clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use singlepage_sandbox::{MemoryHost, RunOptions, RunResult, Sandbox, SandboxConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const SITE: &str = "site";

pub struct Env {
    pub dir: tempfile::TempDir,
    pub host: Arc<MemoryHost>,
    pub sb: Sandbox,
    n: AtomicUsize,
}

impl Env {
    pub fn new() -> Self {
        Self::with(|_| {})
    }

    pub fn with(f: impl FnOnce(&mut SandboxConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(MemoryHost::new(dir.path()));
        let mut cfg = SandboxConfig::default();
        f(&mut cfg);
        let sb = Sandbox::new(cfg, host.clone());
        Self {
            dir,
            host,
            sb,
            n: AtomicUsize::new(0),
        }
    }

    pub fn path(&self, site: &str, rel: &str) -> PathBuf {
        self.dir.path().join(site).join(rel)
    }

    pub fn write_in(&self, site: &str, rel: &str, src: &str) {
        let p = self.path(site, rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, src).unwrap();
    }

    pub fn write(&self, rel: &str, src: &str) {
        self.write_in(SITE, rel, src);
    }

    pub async fn run_opts(&self, rel: &str, input: Value, opts: RunOptions) -> RunResult {
        self.sb
            .run_module(SITE, rel, &input.to_string(), opts)
            .await
    }

    pub async fn run(&self, rel: &str, input: Value, deadline_ms: u64) -> RunResult {
        self.run_opts(
            rel,
            input,
            RunOptions::new(Duration::from_millis(deadline_ms)),
        )
        .await
    }

    /// Run and parse an Ok result; panic otherwise.
    pub async fn ok(&self, rel: &str, input: Value) -> Value {
        match self.run(rel, input, 5000).await {
            RunResult::Ok(json) => serde_json::from_str(&json).unwrap(),
            other => panic!("{rel}: {other:?}"),
        }
    }

    /// The error text of a failed call; panic on success.
    pub async fn err(&self, rel: &str) -> RunResult {
        let r = self.run(rel, Value::Null, 5000).await;
        assert!(
            !matches!(r, RunResult::Ok(_)),
            "{rel} unexpectedly succeeded: {r:?}"
        );
        r
    }

    /// Write `body` as the inside of an async handler `(req, ctx)` with `origin`
    /// in scope, run it, and return its value (src/sandbox-runtime.test.ts's `run`).
    pub async fn js(&self, origin: &str, body: &str) -> Value {
        self.js_deadline(origin, body, 5000).await
    }

    pub async fn js_deadline(&self, origin: &str, body: &str, deadline_ms: u64) -> Value {
        let rel = format!("server/t{}.js", self.n.fetch_add(1, Ordering::Relaxed));
        self.write(
            &rel,
            &format!(
                "export default async (req, ctx) => {{ const origin = {}; {body} }};",
                Value::from(origin)
            ),
        );
        match self
            .run(&rel, serde_json::json!({ "origin": origin }), deadline_ms)
            .await
        {
            RunResult::Ok(json) => serde_json::from_str(&json).unwrap(),
            other => panic!("handler failed: {other:?}\n{body}"),
        }
    }
}

pub fn json(r: &RunResult) -> Value {
    match r {
        RunResult::Ok(j) => serde_json::from_str(j).unwrap(),
        other => panic!("not ok: {other:?}"),
    }
}

// --- Local HTTP target ----------------------------------------------------------

pub const FIVE_MB: usize = 5 * 1024 * 1024;
const GZIP_SQUASHED: [u8; 28] = [
    31, 139, 8, 0, 0, 0, 0, 0, 0, 255, 43, 46, 44, 77, 44, 206, 72, 77, 1, 0, 67, 255, 68, 159, 8,
    0, 0, 0,
];

pub struct Target {
    pub origin: String,
    pub port: u16,
    pub hits: Arc<AtomicUsize>,
}

struct Req {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> String {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }
    fn q(&self, name: &str) -> Option<String> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }
}

enum Body {
    Bytes(Vec<u8>),
    Chunked(Vec<Vec<u8>>),
}

struct Res {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Body,
}

fn res(status: u16, headers: &[(&str, &str)], body: impl Into<Vec<u8>>) -> Res {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "",
    };
    Res {
        status,
        reason,
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: Body::Bytes(body.into()),
    }
}

const TEXT: (&str, &str) = ("content-type", "text/plain;charset=utf-8");

async fn route(req: &Req, origin: &str) -> Res {
    match req.path.as_str() {
        "/json" => res(
            200,
            &[
                ("content-type", "application/json;charset=utf-8"),
                ("x-test", "yes"),
            ],
            r#"{"hello":"world"}"#,
        ),
        "/echo" => {
            let len = req.body.len().to_string();
            res(
                200,
                &[
                    ("x-method", &req.method),
                    ("x-content-type", &req.header("content-type")),
                    ("x-custom", &req.header("x-custom")),
                    ("x-body-length", &len),
                ],
                req.body.clone(),
            )
        }
        "/binary" => res(200, &[], vec![0u8, 255, 128, 7]),
        "/redirect" => res(302, &[("location", "/json")], ""),
        "/redirect-307" => res(307, &[("location", "/echo")], ""),
        "/redirect-303" => res(303, &[("location", "/echo")], ""),
        "/redirect-abs" => res(301, &[("location", &format!("{origin}/json"))], ""),
        "/redirect-metadata" => res(
            302,
            &[("location", "http://169.254.169.254/latest/meta-data/")],
            "",
        ),
        "/redirect-loop" => {
            let n: u32 = req.q("n").and_then(|v| v.parse().ok()).unwrap_or(0);
            res(
                302,
                &[("location", &format!("/redirect-loop?n={}", n + 1))],
                "",
            )
        }
        "/redirect-chain" => {
            let n: u32 = req.q("n").and_then(|v| v.parse().ok()).unwrap_or(0);
            if n >= 5 {
                res(200, &[TEXT], "end of chain")
            } else {
                res(
                    302,
                    &[("location", &format!("/redirect-chain?n={}", n + 1))],
                    "",
                )
            }
        }
        "/cookies" => res(
            200,
            &[
                TEXT,
                ("set-cookie", "a=1; Path=/"),
                ("set-cookie", "b=2; Path=/"),
            ],
            "ok",
        ),
        "/slow" => {
            tokio::time::sleep(Duration::from_millis(2000)).await;
            res(200, &[TEXT], "late")
        }
        "/gzip" => res(200, &[("content-encoding", "gzip")], GZIP_SQUASHED.to_vec()),
        "/status" => {
            let code: u16 = req.q("code").and_then(|v| v.parse().ok()).unwrap_or(200);
            let body = req.q("body").unwrap_or_default();
            if code == 204 {
                res(204, &[], "")
            } else {
                res(code, &[TEXT], body)
            }
        }
        "/exact-5mb" => res(200, &[], vec![97u8; FIVE_MB]),
        "/over-5mb" => res(200, &[], vec![97u8; FIVE_MB + 1]),
        "/over-5mb-chunked" => Res {
            status: 200,
            reason: "OK",
            headers: vec![],
            body: Body::Chunked(vec![vec![98u8; 1024 * 1024]; 6]),
        },
        "/text-2mb" => res(200, &[TEXT], vec![b'x'; 2 * 1024 * 1024]),
        "/text-1mb" => res(200, &[TEXT], vec![b'x'; 1024 * 1024]),
        "/mixed-5mb" => res(200, &[TEXT], mixed_text(FIVE_MB)),
        "/binary-5mb" => res(
            200,
            &[],
            (0..FIVE_MB).map(|i| (i % 251) as u8).collect::<Vec<u8>>(),
        ),
        "/bom" => res(200, &[TEXT], b"\xEF\xBB\xBFhi".to_vec()),
        "/reason" => Res {
            status: 200,
            reason: "Totally Fine",
            headers: vec![],
            body: Body::Bytes(b"x".to_vec()),
        },
        "/headers" => {
            let mut h = String::new();
            for (k, v) in &req.headers {
                h.push_str(&format!("{k}: {v}\n"));
            }
            res(200, &[TEXT], h)
        }
        _ => res(404, &[TEXT], "nope"),
    }
}

/// `MIXED_UNIT` repeated to at most `max` bytes: mostly ASCII with 2-, 3- and
/// 4-byte UTF-8 sequences.
pub fn mixed_text(max: usize) -> String {
    MIXED_UNIT.repeat(max / MIXED_UNIT.len())
}

pub const MIXED_UNIT: &str = "The quick brown fox \u{2014} caf\u{e9} \u{4e16}\u{754c} \u{1f44b} ";

fn parse_query(q: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(q.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

impl Target {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let hits = Arc::new(AtomicUsize::new(0));
        let o = origin.clone();
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let origin = o.clone();
                h.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let Some(req) = read_request(&mut sock).await else {
                        return;
                    };
                    let r = route(&req, &origin).await;
                    let _ = write_response(&mut sock, r, req.method == "HEAD").await;
                });
            }
        });
        Self { origin, port, hits }
    }

    pub fn host_port(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Req> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), parse_query(q)),
        None => (target, Vec::new()),
    };
    Some(Req {
        method,
        path,
        query,
        headers,
        body,
    })
}

async fn write_response(
    sock: &mut tokio::net::TcpStream,
    r: Res,
    head: bool,
) -> std::io::Result<()> {
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nconnection: close\r\n",
        r.status, r.reason
    )
    .into_bytes();
    for (k, v) in &r.headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    match r.body {
        Body::Bytes(b) => {
            if r.status != 204 && r.status != 304 {
                out.extend_from_slice(format!("content-length: {}\r\n", b.len()).as_bytes());
            }
            out.extend_from_slice(b"\r\n");
            if !head {
                out.extend_from_slice(&b);
            }
            sock.write_all(&out).await?;
        }
        Body::Chunked(chunks) => {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n");
            sock.write_all(&out).await?;
            for c in chunks {
                sock.write_all(format!("{:x}\r\n", c.len()).as_bytes())
                    .await?;
                sock.write_all(&c).await?;
                sock.write_all(b"\r\n").await?;
            }
            sock.write_all(b"0\r\n\r\n").await?;
        }
    }
    sock.shutdown().await
}

/// `Promise.all` for futures, without a futures dependency.
pub async fn join_all<F: std::future::Future>(fs: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut pending: Vec<Option<std::pin::Pin<Box<F>>>> =
        fs.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut results: Vec<Option<F::Output>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut done = true;
        for (i, slot) in pending.iter_mut().enumerate() {
            if let Some(f) = slot {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => {
                        results[i] = Some(v);
                        *slot = None;
                    }
                    std::task::Poll::Pending => done = false,
                }
            }
        }
        if done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results.into_iter().map(|r| r.unwrap()).collect()
}

/// Poll `f` until it holds (up to 2 s). A retired context frees its slot when
/// its thread has torn the context down, just after the reply.
pub async fn eventually(mut f: impl FnMut() -> bool) -> bool {
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    f()
}
