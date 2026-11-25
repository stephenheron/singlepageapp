//! A recording stub of the management API (std only): answers from a route
//! table and records every request. One request per connection.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct StubRoute {
    pub method: String,
    pub path: Option<String>,
    pub prefix: Option<String>,
    pub status: u16,
    pub body: String,
}

impl StubRoute {
    pub fn from_json(v: &Value) -> StubRoute {
        StubRoute {
            method: v["method"].as_str().expect("method").to_string(),
            path: v["path"].as_str().map(String::from),
            prefix: v["prefix"].as_str().map(String::from),
            status: v["status"].as_u64().expect("status") as u16,
            body: match v.get("text") {
                Some(t) => t.as_str().expect("text").to_string(),
                None => v.get("json").map_or("{}".into(), |j| j.to_string()),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct State {
    routes: Vec<StubRoute>,
    requests: Vec<Recorded>,
}

pub struct Stub {
    port: u16,
    state: Arc<Mutex<State>>,
}

fn lock(m: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Stub {
    pub fn start() -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = st.clone();
                std::thread::spawn(move || {
                    let _ = handle(conn, &st);
                });
            }
        });
        Stub { port, state }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn reset(&self, routes: Vec<StubRoute>) {
        let mut s = lock(&self.state);
        s.routes = routes;
        s.requests.clear();
    }

    pub fn take(&self) -> Vec<Recorded> {
        std::mem::take(&mut lock(&self.state).requests)
    }
}

fn handle(conn: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0usize);
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    let route = {
        let mut s = lock(state);
        s.requests.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            headers,
            body,
        });
        s.routes
            .iter()
            .find(|r| {
                r.method == method
                    && (r.path.as_deref() == Some(path.as_str())
                        || r.prefix.as_deref().is_some_and(|p| path.starts_with(p)))
            })
            .cloned()
    };
    let (status, body) = route.map_or((599, r#"{"error":"no stub route"}"#.to_string()), |r| {
        (r.status, r.body)
    });
    let mut w = conn;
    write!(
        w,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )?;
    w.flush()
}
