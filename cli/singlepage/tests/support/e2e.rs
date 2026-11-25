//! End-to-end support: start a real server (Rust or Bun) on an ephemeral port
//! with a temp sites dir, run the CLI (Rust binary, or `bun src/cli.ts` with
//! SINGLEPAGE_E2E_CLI=bun) in a temp project, and talk HTTP to sites.
//!
//! SINGLEPAGE_E2E_SERVERS (default `rust,bun`) picks the servers; the Rust
//! one is the root workspace's `target/release/singlepage-server` (build it
//! first, from the repo root: `cargo build --release -p singlepage-server`).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::poll;

pub const REPO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
pub const ADMIN: &str = "e2e-admin-token";
/// What custom domains must resolve to (SINGLEPAGE_PUBLIC_IPS).
pub const PUBLIC_IP: &str = "203.0.113.10";
/// Rust server only: the static DNS map (SINGLEPAGE_UNSAFE_TEST_DNS).
pub const TEST_DNS: &str =
    "shop.e2e-cli.example=203.0.113.10;two.e2e-cli.example=203.0.113.10;pend.e2e-cli.example=";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Rust,
    Bun,
}

pub fn targets() -> Vec<Target> {
    let spec = std::env::var("SINGLEPAGE_E2E_SERVERS").unwrap_or_else(|_| "rust,bun".into());
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| match s.trim() {
            "rust" => Target::Rust,
            "bun" => Target::Bun,
            other => panic!("unknown server {other:?} in SINGLEPAGE_E2E_SERVERS"),
        })
        .collect()
}

/// Is the CLI under test the Bun one (validating the scenarios themselves)?
pub fn bun_cli() -> bool {
    std::env::var("SINGLEPAGE_E2E_CLI").as_deref() == Ok("bun")
}

pub struct Server {
    pub target: Target,
    pub port: u16,
    child: Child,
    _sites: tempfile::TempDir,
    pub log: Arc<Mutex<String>>,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .expect("free port")
}

fn collect(r: impl std::io::Read + Send + 'static, into: Arc<Mutex<String>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut r = BufReader::new(r);
        let mut line = String::new();
        while r.read_line(&mut line).is_ok_and(|n| n > 0) {
            into.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_str(&line);
            line.clear();
        }
    })
}

impl Server {
    pub fn start(target: Target) -> Server {
        let sites = tempfile::tempdir().expect("sites dir");
        for _attempt in 0..3 {
            let port = free_port();
            let mut cmd = match target {
                Target::Rust => {
                    let bin = Path::new(REPO).join("target/release/singlepage-server");
                    assert!(
                        bin.exists(),
                        "{} is missing: cargo build --release -p singlepage-server (in the repo root)",
                        bin.display()
                    );
                    let mut c = Command::new(bin);
                    c.env("SINGLEPAGE_UNSAFE_TEST_DNS", TEST_DNS);
                    c
                }
                Target::Bun => {
                    let mut c = Command::new("bun");
                    c.arg("src/index.ts").env("NODE_ENV", "production");
                    c
                }
            };
            cmd.current_dir(REPO)
                .env("PORT", port.to_string())
                .env("BASE_DOMAIN", "localhost")
                .env("SINGLEPAGE_APP_TOKEN", ADMIN)
                .env("SINGLEPAGE_SITES_DIR", sites.path())
                .env("SINGLEPAGE_PUBLIC_IPS", PUBLIC_IP)
                .env("SINGLEPAGE_RL_FN_RPS", "100000")
                .env("SINGLEPAGE_RL_FN_BURST", "100000")
                .env("SINGLEPAGE_RL_WRITE_RPS", "100000")
                .env("SINGLEPAGE_RL_WRITE_BURST", "100000")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn server");
            let log = Arc::new(Mutex::new(String::new()));
            let _ = collect(child.stdout.take().expect("stdout"), log.clone());
            let _ = collect(child.stderr.take().expect("stderr"), log.clone());
            if poll_up(&mut child, port) {
                return Server {
                    target,
                    port,
                    child,
                    _sites: sites,
                    log,
                };
            }
            let _ = child.kill();
            let _ = child.wait();
            let out = log.lock().map(|l| l.clone()).unwrap_or_default();
            if !out.contains("in use") && !out.contains("EADDRINUSE") {
                panic!("{target:?} server did not start:\n{out}");
            }
        }
        panic!("{target:?} server: no free port after 3 attempts");
    }

    /// The API endpoint given to `init`. A hostname, not 127.0.0.1: servers
    /// build the site URL as `<site>.<Host>`, and `<site>.127.0.0.1` is not a
    /// valid URL host (both CLIs then fail to print DNS instructions).
    pub fn endpoint(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    /// GET a path on a site (Host: `<site>.localhost:<port>`).
    pub fn get(&self, site: &str, path: &str) -> Option<(u16, String)> {
        http(
            self.port,
            "GET",
            &format!("{site}.localhost:{}", self.port),
            path,
            &[],
            b"",
        )
    }

    /// A management API call on the base host.
    pub fn api(&self, method: &str, path: &str, token: &str, body: &[u8]) -> Option<(u16, String)> {
        let auth = format!("Bearer {token}");
        http(
            self.port,
            method,
            &format!("localhost:{}", self.port),
            path,
            &[("authorization", &auth)],
            body,
        )
    }
}

fn poll_up(child: &mut Child, port: u16) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if http(port, "GET", "localhost", "/up", &[], b"").is_some_and(|(s, _)| s == 200) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Minimal HTTP/1.1 client (Connection: close). `None` = connection failed.
pub fn http(
    port: u16,
    method: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Option<(u16, String)> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    // A server may answer early (401) and reset the connection: keep what came.
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    let mut body = raw[split + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut i = 0;
        while let Some(n) = body[i..].windows(2).position(|w| w == b"\r\n") {
            let size = usize::from_str_radix(
                String::from_utf8_lossy(&body[i..i + n])
                    .split(';')
                    .next()?
                    .trim(),
                16,
            )
            .ok()?;
            if size == 0 {
                break;
            }
            out.extend_from_slice(&body[i + n + 2..i + n + 2 + size]);
            i += n + 2 + size + 2;
        }
        body = out;
    }
    Some((status, String::from_utf8_lossy(&body).into_owned()))
}

static PROJECTS: AtomicUsize = AtomicUsize::new(0);

/// A temp project directory whose name (= site name on init) is unique.
pub struct Project {
    _tmp: tempfile::TempDir,
    pub dir: PathBuf,
    pub name: String,
}

impl Project {
    pub fn new(tag: &str) -> Project {
        let tmp = tempfile::tempdir().expect("tempdir");
        let n = PROJECTS.fetch_add(1, Ordering::SeqCst);
        let name = format!("e2e-{tag}-{}-{n}", std::process::id());
        let dir = tmp.path().join(&name);
        std::fs::create_dir_all(&dir).expect("mkdir");
        Project {
            _tmp: tmp,
            dir,
            name,
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    pub fn write(&self, rel: &str, text: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    pub fn creds(&self) -> serde_json::Value {
        serde_json::from_str(&self.read(".singlepage.credentials.json")).expect("creds json")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = if bun_cli() {
            let mut c = Command::new("bun");
            c.arg(Path::new(REPO).join("src/cli.ts"));
            c
        } else {
            Command::new(env!("CARGO_BIN_EXE_singlepage"))
        };
        c.args(args)
            .current_dir(&self.dir)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self._tmp.path());
        c
    }

    /// Run the CLI to completion with `stdin` and extra env.
    pub fn run(&self, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Run {
        let mut c = self.command(args);
        c.envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().expect("spawn cli");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin.as_bytes())
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait");
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// `init` against `server`; asserts success.
    pub fn init(&self, server: &Server) -> Run {
        let r = self.run(
            &["init"],
            &format!("{}\n", server.endpoint()),
            &[("SINGLEPAGE_APP_TOKEN", ADMIN)],
        );
        assert_eq!(r.code, Some(0), "init failed: {r:?}");
        r
    }

    /// Start a long-running CLI command (`watch`, a waiting `domain add`).
    pub fn spawn(&self, args: &[&str], env: &[(&str, &str)]) -> Running {
        let mut c = self.command(args);
        c.envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().expect("spawn cli");
        let out = Arc::new(Mutex::new(String::new()));
        let err = Arc::new(Mutex::new(String::new()));
        let readers = vec![
            collect(child.stdout.take().expect("stdout"), out.clone()),
            collect(child.stderr.take().expect("stderr"), err.clone()),
        ];
        Running {
            child,
            out,
            err,
            readers,
        }
    }
}

#[derive(Debug)]
pub struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub struct Running {
    pub child: Child,
    out: Arc<Mutex<String>>,
    err: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}

impl Running {
    pub fn stdout(&self) -> String {
        self.out.lock().map(|s| s.clone()).unwrap_or_default()
    }
    pub fn stderr(&self) -> String {
        self.err.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Wait until stdout+stderr contain `needle` `times` times.
    pub fn wait_for(&self, needle: &str, times: usize, timeout: Duration) {
        poll(
            &format!("{needle:?} x{times} in CLI output"),
            timeout,
            || {
                let all = self.stdout() + &self.stderr();
                (all.matches(needle).count() >= times).then_some(())
            },
        );
    }

    /// Ctrl-C, then wait for exit.
    pub fn interrupt(mut self) -> Run {
        super::sigint(self.child.id());
        let status = poll("CLI exit", Duration::from_secs(10), || {
            self.child.try_wait().ok().flatten()
        });
        // The pipes close when the process exits: drain them fully.
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
        Run {
            code: status.code(),
            stdout: self.stdout(),
            stderr: self.stderr(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
