//! The per-site event stream, `/__events` (`src/events.ts`): one WebSocket per
//! page carrying JSON frames `{type, data}`:
//!
//! - `change`: live reload, `data` is the browser path of an uploaded or
//!   deleted `public/` file. Sent to every socket of the site.
//! - `kv`: `{"key":…,"action":"set","value":V}` or `{"key":…,"action":"delete"}`,
//!   sent only to sockets whose subscription matches the key. `V` is the
//!   stored text re-serialised as `JSON.stringify(JSON.parse(text))`, or the
//!   raw text as a JSON string when it doesn't parse. Private keys never get
//!   here (storage filters them).
//! - `log`: `{"ts":…,"source":…,"level":…,"message":…}` from server/cron
//!   code, to every socket of the site.
//!
//! A socket subscribes by sending `{"type":"sub","patterns":[…]}`, which
//! replaces its previous patterns (non-strings dropped, at most 256 kept). A
//! pattern ending in `*` is a prefix match (`*` alone matches everything);
//! anything else must equal the key. Other messages are ignored.
//!
//! Deleting a site closes its sockets with code 4000, reason `site deleted`.
//!
//! Backpressure (the TS has none of its own; Bun drops frames past a 16 MB
//! per-socket buffer): writers never block. Each socket has a bounded queue
//! ([`MAX_QUEUED_FRAMES`] frames, [`MAX_QUEUED_BYTES`] bytes; a single frame
//! always fits into an empty queue). A socket whose queue would overflow is
//! dropped from the site at once and closed with 1013 `too slow`: silently
//! skipping frames would leave the page with a wrong view of the KV store,
//! while a close makes the injected client reconnect and resubscribe. A send
//! that makes no progress for [`SEND_TIMEOUT`], or a client silent for
//! [`IDLE_TIMEOUT`] (pings are sent every [`PING_INTERVAL`]), ends the
//! connection, so a dead peer holds at most one queue's worth of memory.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use crate::js;

/// A committed KV write that clients may see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvChange<'a> {
    /// `value` is the stored text, exactly as written.
    Set { key: &'a str, value: &'a str },
    /// Sent for every client-visible delete, including of keys that didn't exist
    /// (as the Bun server does).
    Delete { key: &'a str },
}

/// One persisted log line (`appendLog`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogEntry {
    /// Epoch milliseconds, as stored in `logs.ts`.
    pub ts: i64,
    pub source: String,
    pub level: String,
    pub message: String,
}

/// Receiver for storage change notifications.
///
/// Called after the write has committed, while the site's database lock is
/// still held, so notifications for one site arrive in commit order (the Bun
/// server is single-threaded and gets this for free). Implementations must
/// therefore be quick and non-blocking (e.g. push onto per-socket channels) and
/// must not call back into [`crate::kv::Storage`] for the same site.
pub trait StorageEvents: Send + Sync {
    fn kv_changed(&self, site: &str, change: KvChange<'_>);
    fn log_appended(&self, site: &str, entry: &LogEntry);
}

/// Drops every notification.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoEvents;

impl StorageEvents for NoEvents {
    fn kv_changed(&self, _site: &str, _change: KvChange<'_>) {}
    fn log_appended(&self, _site: &str, _entry: &LogEntry) {}
}

pub const EVENTS_PATH: &str = "/__events";
/// Defensive cap on one socket's subscription set (`MAX_PATTERNS`).
pub const MAX_PATTERNS: usize = 256;
/// Per-socket queue bounds (see the module docs).
pub const MAX_QUEUED_FRAMES: usize = 1024;
pub const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
/// A single send that makes no progress for this long ends the connection.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often an idle connection is pinged.
pub const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that sends nothing (not even a pong) for this long is dropped
/// (Bun's default WebSocket `idleTimeout` is 120 s).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Largest client message accepted (Bun's default `maxPayloadLength`).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Close code and reason sent on site deletion.
pub const SITE_DELETED: (u16, &str) = (4000, "site deleted");
/// Close code and reason sent when a socket's queue overflows (1013: "try
/// again later").
pub const TOO_SLOW: (u16, &str) = (1013, "too slow");

/// `matches`: does `key` match any subscription pattern?
pub fn matches(patterns: &[String], key: &str) -> bool {
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => p == key,
    })
}

/// `onSubMessage`: the new pattern set if `raw` is a valid sub message, else
/// `None` (ignored). Duplicates collapse, as in a JS `Set`.
pub fn parse_sub(raw: &str) -> Option<Vec<String>> {
    let msg: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = msg.as_object()?;
    if obj.get("type").and_then(|t| t.as_str()) != Some("sub") {
        return None;
    }
    let patterns = obj.get("patterns")?.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for p in patterns
        .iter()
        .filter_map(|p| p.as_str())
        .take(MAX_PATTERNS)
    {
        if !out.iter().any(|q| q == p) {
            out.push(p.to_owned());
        }
    }
    Some(out)
}

#[derive(Serialize)]
struct Frame<'a, T: Serialize> {
    r#type: &'a str,
    data: T,
}

fn frame<T: Serialize>(kind: &str, data: T) -> Option<Utf8Bytes> {
    serde_json::to_string(&Frame { r#type: kind, data })
        .ok()
        .map(Utf8Bytes::from)
}

/// The `kv` frame for a change.
pub fn kv_frame(change: KvChange<'_>) -> String {
    let key = serde_json::to_string(match change {
        KvChange::Set { key, .. } | KvChange::Delete { key } => key,
    })
    .unwrap_or_default();
    match change {
        KvChange::Set { value, .. } => {
            let v = js::reserialize_json(value)
                .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default());
            format!(r#"{{"type":"kv","data":{{"key":{key},"action":"set","value":{v}}}}}"#)
        }
        KvChange::Delete { .. } => {
            format!(r#"{{"type":"kv","data":{{"key":{key},"action":"delete"}}}}"#)
        }
    }
}

struct Client {
    tx: mpsc::Sender<Utf8Bytes>,
    queued: Arc<AtomicUsize>,
    patterns: Vec<String>,
    close: Option<oneshot::Sender<(u16, &'static str)>>,
}

impl Client {
    /// Queue a frame; false if the queue is full (the caller drops the client).
    fn push(&self, frame: &Utf8Bytes) -> bool {
        let len = frame.len();
        let queued = self.queued.load(Ordering::Acquire);
        if queued > 0 && queued + len > MAX_QUEUED_BYTES {
            return false;
        }
        // Count first: the socket task may send (and subtract) at once.
        self.queued.fetch_add(len, Ordering::AcqRel);
        if self.tx.try_send(frame.clone()).is_err() {
            self.queued.fetch_sub(len, Ordering::AcqRel);
            return false;
        }
        true
    }

    fn close(mut self, reason: (u16, &'static str)) {
        if let Some(c) = self.close.take() {
            let _ = c.send(reason);
        }
    }
}

/// The subscriber registry and broadcaster (`siteSockets` and friends).
#[derive(Default)]
pub struct EventHub {
    sites: Mutex<HashMap<String, HashMap<u64, Client>>>,
    next_id: AtomicU64,
}

/// What a registered socket's task needs.
pub struct Registration {
    pub site: String,
    pub id: u64,
    rx: mpsc::Receiver<Utf8Bytes>,
    queued: Arc<AtomicUsize>,
    close: oneshot::Receiver<(u16, &'static str)>,
    hub: Arc<EventHub>,
}

impl Drop for Registration {
    /// Dropped without running (failed upgrade) or when the socket ends.
    fn drop(&mut self) {
        self.hub.remove(&self.site, self.id);
    }
}

impl EventHub {
    pub fn new() -> Arc<EventHub> {
        Arc::new(EventHub::default())
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashMap<u64, Client>>> {
        self.sites.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `addClient`. Done before the 101 goes out, so no frame sent after the
    /// client sees the socket open can be missed.
    pub fn register(self: &Arc<Self>, site: &str) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(MAX_QUEUED_FRAMES);
        let (close_tx, close_rx) = oneshot::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        self.lock().entry(site.to_owned()).or_default().insert(
            id,
            Client {
                tx,
                queued: Arc::clone(&queued),
                patterns: Vec::new(),
                close: Some(close_tx),
            },
        );
        Registration {
            site: site.to_owned(),
            id,
            rx,
            queued,
            close: close_rx,
            hub: Arc::clone(self),
        }
    }

    /// `removeClient`.
    fn remove(&self, site: &str, id: u64) {
        let mut sites = self.lock();
        if let Some(set) = sites.get_mut(site) {
            set.remove(&id);
            if set.is_empty() {
                sites.remove(site);
            }
        }
    }

    fn set_patterns(&self, site: &str, id: u64, patterns: Vec<String>) {
        if let Some(c) = self.lock().get_mut(site).and_then(|s| s.get_mut(&id)) {
            c.patterns = patterns;
        }
    }

    /// Send to the site's sockets selected by `want`; sockets that can't keep
    /// up are dropped and closed.
    fn send(&self, site: &str, frame: &Utf8Bytes, want: impl Fn(&Client) -> bool) {
        let mut sites = self.lock();
        let Some(set) = sites.get_mut(site) else {
            return;
        };
        let slow: Vec<u64> = set
            .iter()
            .filter(|(_, c)| want(c) && !c.push(frame))
            .map(|(id, _)| *id)
            .collect();
        for id in slow {
            if let Some(c) = set.remove(&id) {
                c.close(TOO_SLOW);
            }
        }
        if set.is_empty() {
            sites.remove(site);
        }
    }

    /// `broadcast`: an unfiltered frame to every socket of `site`.
    pub fn broadcast<T: Serialize>(&self, site: &str, kind: &str, data: T) {
        if !self.lock().contains_key(site) {
            return;
        }
        if let Some(f) = frame(kind, data) {
            self.send(site, &f, |_| true);
        }
    }

    /// `notifyReloadForPath`: a `change` frame for a browser path.
    pub fn reload(&self, site: &str, browser_path: &str) {
        self.broadcast(site, "change", browser_path);
    }

    /// `closeSiteSockets`: forget the site's sockets, then close each one.
    pub fn close_site(&self, site: &str) {
        let set = self.lock().remove(site);
        for (_, c) in set.into_iter().flatten() {
            c.close(SITE_DELETED);
        }
    }

    /// Number of open sockets for a site (tests, diagnostics).
    pub fn socket_count(&self, site: &str) -> usize {
        self.lock().get(site).map_or(0, HashMap::len)
    }
}

impl StorageEvents for EventHub {
    /// `broadcastKv`.
    fn kv_changed(&self, site: &str, change: KvChange<'_>) {
        let key = match change {
            KvChange::Set { key, .. } | KvChange::Delete { key } => key,
        };
        {
            let sites = self.lock();
            let Some(set) = sites.get(site) else {
                return;
            };
            if !set.values().any(|c| matches(&c.patterns, key)) {
                return; // nobody to tell: skip re-serialising the value
            }
        }
        let f = Utf8Bytes::from(kv_frame(change));
        self.send(site, &f, |c| matches(&c.patterns, key));
    }

    fn log_appended(&self, site: &str, entry: &LogEntry) {
        self.broadcast(site, "log", entry);
    }
}

/// Drive one upgraded socket until it closes, is closed by the hub, stalls
/// or goes idle.
pub async fn run_socket(mut socket: WebSocket, mut reg: Registration) {
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // the first tick is immediate
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            biased;
            reason = &mut reg.close => {
                if let Ok((code, why)) = reason {
                    let close = Message::Close(Some(CloseFrame { code, reason: Utf8Bytes::from(why) }));
                    if matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(close)).await, Ok(Ok(()))) {
                        // Give the client a moment to answer the close handshake.
                        let _ = tokio::time::timeout(Duration::from_secs(1), async {
                            while let Some(Ok(m)) = socket.recv().await {
                                if matches!(m, Message::Close(_)) { break; }
                            }
                        }).await;
                    }
                }
                break;
            }
            out = reg.rx.recv() => {
                let Some(f) = out else { break };
                let len = f.len();
                let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(f))).await;
                reg.queued.fetch_sub(len, Ordering::AcqRel);
                if !matches!(sent, Ok(Ok(()))) { break; }
            }
            incoming = socket.recv() => {
                last_heard = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(t))) => on_message(&reg, t.as_str()),
                    Some(Ok(Message::Binary(b))) => on_message(&reg, &String::from_utf8_lossy(&b)),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() >= IDLE_TIMEOUT { break; }
                let sent = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Default::default()))).await;
                if !matches!(sent, Ok(Ok(()))) { break; }
            }
        }
    }
    // `reg` drops here and deregisters the socket.
}

fn on_message(reg: &Registration, raw: &str) {
    if let Some(patterns) = parse_sub(raw) {
        reg.hub.set_patterns(&reg.site, reg.id, patterns);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn pattern_matching() {
        let p = pats(&["room"]);
        assert!(matches(&p, "room"));
        assert!(!matches(&p, "room:1"));
        assert!(!matches(&p, "roomy"));
        let p = pats(&["room:*"]);
        assert!(matches(&p, "room:1"));
        assert!(matches(&p, "room:"));
        assert!(!matches(&p, "room"));
        assert!(!matches(&p, "roomy"));
        let p = pats(&["*"]);
        assert!(matches(&p, ""));
        assert!(matches(&p, "anything"));
        // Only a trailing star is special.
        let p = pats(&["a*b", "*x"]);
        assert!(matches(&p, "a*b"));
        assert!(!matches(&p, "aab"));
        assert!(!matches(&p, "yx"));
        assert!(matches(&p, "*x"));
        assert!(!matches(&[], "k"));
    }

    #[test]
    fn sub_messages() {
        assert_eq!(
            parse_sub(r#"{"type":"sub","patterns":["a","b*"]}"#),
            Some(pats(&["a", "b*"]))
        );
        assert_eq!(
            parse_sub(r#"{"type":"sub","patterns":[1,null,"num",{"x":1},"num"]}"#),
            Some(pats(&["num"]))
        );
        assert_eq!(parse_sub(r#"{"type":"sub","patterns":[]}"#), Some(vec![]));
        for bad in [
            "not json",
            "{}",
            r#"{"type":"sub"}"#,
            r#"{"type":"sub","patterns":"keep"}"#,
            r#"{"type":"other","patterns":[]}"#,
            "null",
            "[]",
            r#"["sub"]"#,
        ] {
            assert_eq!(parse_sub(bad), None, "{bad}");
        }
        // At most 256 strings are kept, counted after dropping non-strings.
        let many: Vec<String> = (0..300).map(|i| format!("\"k{i}\"")).collect();
        let msg = format!(r#"{{"type":"sub","patterns":[1,{}]}}"#, many.join(","));
        let got = parse_sub(&msg).expect("sub");
        assert_eq!(got.len(), MAX_PATTERNS);
        assert_eq!(got[0], "k0");
        assert_eq!(got[255], "k255");
    }

    #[test]
    fn frame_shapes() {
        assert_eq!(
            kv_frame(KvChange::Set {
                key: "shape:a",
                value: r#"{"n":1}"#
            }),
            r#"{"type":"kv","data":{"key":"shape:a","action":"set","value":{"n":1}}}"#
        );
        assert_eq!(
            kv_frame(KvChange::Set {
                key: "k",
                value: "plain text"
            }),
            r#"{"type":"kv","data":{"key":"k","action":"set","value":"plain text"}}"#
        );
        assert_eq!(
            kv_frame(KvChange::Set {
                key: "k",
                value: " 1.50 "
            }),
            r#"{"type":"kv","data":{"key":"k","action":"set","value":1.5}}"#
        );
        assert_eq!(
            kv_frame(KvChange::Delete { key: "a\"b" }),
            r#"{"type":"kv","data":{"key":"a\"b","action":"delete"}}"#
        );
        assert_eq!(
            frame("change", "/styles/main.css").expect("frame").as_str(),
            r#"{"type":"change","data":"/styles/main.css"}"#
        );
        let log = LogEntry {
            ts: 5,
            source: "server/x.js".into(),
            level: "warn".into(),
            message: "m".into(),
        };
        assert_eq!(
            frame("log", &log).expect("frame").as_str(),
            r#"{"type":"log","data":{"ts":5,"source":"server/x.js","level":"warn","message":"m"}}"#
        );
    }

    #[tokio::test]
    async fn fan_out_filtering_and_overflow() {
        let hub = EventHub::new();
        let mut a = hub.register("s");
        let mut b = hub.register("s");
        let mut other = hub.register("t");
        hub.set_patterns("s", a.id, pats(&["k*"]));
        hub.kv_changed(
            "s",
            KvChange::Set {
                key: "k1",
                value: "1",
            },
        );
        hub.kv_changed("s", KvChange::Delete { key: "x" });
        hub.reload("s", "/a.css");
        assert!(
            a.rx.recv()
                .await
                .expect("frame")
                .as_str()
                .contains(r#""key":"k1""#)
        );
        assert!(
            a.rx.recv()
                .await
                .expect("frame")
                .as_str()
                .contains("change")
        );
        assert!(
            b.rx.recv()
                .await
                .expect("frame")
                .as_str()
                .contains("change")
        );
        assert!(other.rx.try_recv().is_err());
        assert!(b.rx.try_recv().is_err());

        // Overflow: nobody drains; past the frame cap both are dropped and closed.
        for _ in 0..MAX_QUEUED_FRAMES + 1 {
            hub.reload("s", "/x");
        }
        assert_eq!(hub.socket_count("s"), 0);
        assert_eq!(a.close.try_recv().ok(), Some(TOO_SLOW));
        assert_eq!(b.close.try_recv().ok(), Some(TOO_SLOW));

        // Byte cap: a big frame always fits an empty queue, a second doesn't.
        let mut c = hub.register("u");
        let big = "x".repeat(MAX_QUEUED_BYTES);
        hub.reload("u", &big);
        assert_eq!(hub.socket_count("u"), 1);
        hub.reload("u", "/small");
        assert_eq!(hub.socket_count("u"), 0);
        assert_eq!(c.close.try_recv().ok(), Some(TOO_SLOW));

        // Site deletion closes with 4000.
        hub.close_site("t");
        assert_eq!(other.close.try_recv().ok(), Some(SITE_DELETED));
        assert_eq!(hub.socket_count("t"), 0);
        // Dropping a registration deregisters it.
        let d = hub.register("v");
        assert_eq!(hub.socket_count("v"), 1);
        drop(d);
        assert_eq!(hub.socket_count("v"), 0);
    }
}
