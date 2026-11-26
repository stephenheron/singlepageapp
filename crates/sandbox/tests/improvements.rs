//! Isolation and robustness: real concurrency, a
//! wall-clock deadline for async waits, SSRF address pinning, the `/__fn` path
//! helper, the global context cap, and robust teardown under stress.
#![allow(clippy::unwrap_used)]

mod common;

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;
use singlepage_sandbox::{DnsResolver, FnPathError, RunOptions, RunResult, fn_relpath, ssrf};

// --- 1. concurrency ----------------------------------------------------------------

/// A CPU-bound handler occupies only its
/// own context's thread: the caller's (single-threaded!) runtime keeps ticking,
/// and other handlers and sites answer meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_cpu_bound_handler_blocks_nothing_else() {
    let env = Env::new();
    env.write("server/spin.js", "export default () => { for (;;) {} };");
    env.write("server/quick.js", "export default () => 'quick';");
    env.write_in("other", "server/quick.js", "export default () => 'other';");
    // Warm the quick handlers so only call latency is measured.
    env.ok("server/quick.js", json!({})).await;

    let spin = env.run("server/spin.js", json!({}), 1500);
    let others = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t0 = Instant::now();
        // the runtime itself is responsive
        for _ in 0..5 {
            let t = Instant::now();
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(
                t.elapsed() < Duration::from_millis(100),
                "runtime stalled: {:?}",
                t.elapsed()
            );
        }
        let a = env.ok("server/quick.js", json!({})).await;
        let b = env
            .sb
            .run_module(
                "other",
                "server/quick.js",
                "{}",
                RunOptions::new(Duration::from_secs(1)),
            )
            .await;
        // and a second, concurrent call to the spinning handler gets its own context
        (a, b, t0.elapsed())
    };
    let (spun, (a, b, took)) = tokio::join!(spin, others);
    assert_eq!(spun, RunResult::Timeout("interrupted".into()));
    assert_eq!(a, "quick");
    assert_eq!(b, RunResult::Ok(r#""other""#.into()));
    assert!(
        took < Duration::from_millis(1000),
        "others waited for the spinner: {took:?}"
    );
}

/// CPU-bound calls to one handler run in parallel on separate threads.
#[tokio::test(flavor = "multi_thread")]
async fn cpu_bound_calls_run_in_parallel() {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if cores < 4 {
        eprintln!("skipped: needs 4 cores");
        return;
    }
    let env = Env::new();
    env.write("server/burn.js", "export default (req) => { const end = Date.now() + req.ms; let n = 0; while (Date.now() < end) n++; return 1; };");
    let one = Instant::now();
    env.run("server/burn.js", json!({ "ms": 300 }), 5000).await;
    let single = one.elapsed();
    let t0 = Instant::now();
    let rs = join_all((0..4).map(|_| env.run("server/burn.js", json!({ "ms": 300 }), 5000))).await;
    assert!(rs.iter().all(|r| matches!(r, RunResult::Ok(_))));
    // Serialised would be >= 4 x 300 ms (plus three context builds).
    assert!(
        t0.elapsed() < single + Duration::from_millis(500),
        "{:?} vs one {:?}",
        t0.elapsed(),
        single
    );
}

// --- 2. a real deadline for async waits ------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn awaiting_forever_times_out_at_the_deadline() {
    let env = Env::new();
    env.write(
        "server/forever.js",
        "export default () => new Promise(() => {});",
    );
    env.write("server/timer.js", "export default async () => { await new Promise((r) => setTimeout(r, 60_000)); return 'late'; };");
    for rel in ["server/forever.js", "server/timer.js"] {
        let t0 = Instant::now();
        let r = env.run(rel, json!({}), 300).await;
        let took = t0.elapsed();
        assert_eq!(r, RunResult::Timeout("deadline exceeded".into()), "{rel}");
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_millis(800),
            "{rel}: {took:?}"
        );
        // the timed-out context is retired, never reused
        assert!(
            eventually(|| env.sb.pool_snapshot(SITE, rel).unwrap().live == 0).await,
            "{rel}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn awaiting_a_slow_fetch_times_out_at_the_deadline() {
    let target = Target::start().await;
    let env = Env::with(|c| c.unsafe_test_fetch_hosts = vec![target.host_port()]);
    env.write(
        "server/slow.js",
        &format!(
            "export default async () => (await fetch('{}/slow')).text();",
            target.origin
        ),
    );
    let t0 = Instant::now();
    assert_eq!(
        env.run("server/slow.js", json!({}), 300).await,
        RunResult::Timeout("deadline exceeded".into())
    );
    assert!(
        t0.elapsed() < Duration::from_millis(800),
        "{:?}",
        t0.elapsed()
    );
    assert!(eventually(|| env.sb.pool_snapshot(SITE, "server/slow.js").unwrap().live == 0).await);
    // With enough time the same handler works.
    assert_eq!(env.ok("server/slow.js", json!({})).await, "late");
}

/// Detached work that outlives deadline + grace is abandoned and its context
/// retired rather than parked until the fetch timeout.
#[tokio::test(flavor = "multi_thread")]
async fn detached_work_past_the_grace_retires_the_context() {
    let target = Target::start().await;
    let env = Env::with(|c| {
        c.unsafe_test_fetch_hosts = vec![target.host_port()];
        c.late_job_grace = Duration::from_millis(200);
    });
    env.write("server/bg.js", &format!("export default (req, ctx) => {{ fetch('{}/slow').then(() => ctx.kv.set('done', 1)); return 'ok'; }};", target.origin));
    assert_eq!(
        env.run("server/bg.js", json!({}), 300).await,
        RunResult::Ok(r#""ok""#.into())
    );
    // Retired once deadline (300 ms) + grace (200 ms) have passed.
    assert!(eventually(|| env.sb.pool_snapshot(SITE, "server/bg.js").unwrap().live == 0).await);
    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert!(
        env.host.kv_entry(SITE, "done").is_none(),
        "abandoned work must not run"
    );
}

/// A module whose top level never finishes is bounded too.
#[tokio::test(flavor = "multi_thread")]
async fn a_spinning_module_top_level_is_interrupted() {
    let env = Env::new();
    env.write("server/top.js", "for (;;) {} export default () => 1;");
    assert_eq!(
        env.run("server/top.js", json!({}), 300).await,
        RunResult::Timeout("interrupted".into())
    );
}

// --- 3. SSRF pinning ----------------------------------------------------------------------

/// A scripted resolver: answers per name, counting lookups.
#[derive(Default)]
struct FakeDns {
    answers: Mutex<Vec<(String, Vec<Vec<IpAddr>>)>>,
    calls: AtomicUsize,
}

impl FakeDns {
    fn answer(&self, host: &str, seq: &[&[&str]]) {
        let seq = seq
            .iter()
            .map(|a| a.iter().map(|s| s.parse().unwrap()).collect())
            .collect();
        self.answers.lock().unwrap().push((host.to_owned(), seq));
    }
}

impl DnsResolver for FakeDns {
    fn lookup(
        &self,
        host: &str,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'static>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut answers = self.answers.lock().unwrap();
        let out = match answers.iter_mut().find(|(h, _)| h == host) {
            Some((_, seq)) if seq.len() > 1 => Ok(seq.remove(0)),
            Some((_, seq)) => Ok(seq[0].clone()),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "ENOTFOUND")),
        };
        Box::pin(async move { out })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn names_resolving_to_blocked_addresses_are_rejected() {
    let dns = Arc::new(FakeDns::default());
    dns.answer("rebind.test", &[&["127.0.0.1"]]);
    dns.answer("meta.test", &[&["169.254.169.254"]]);
    dns.answer("mixed.test", &[&["93.184.216.34", "10.0.0.1"]]);
    dns.answer("mapped.test", &[&["::ffff:7f00:1"]]);
    dns.answer("empty.test", &[&[]]);
    let d = dns.clone();
    let env = Env::with(|c| c.dns = d);
    let v = env
        .js(
            "",
            r#"const out = [];
      for (const u of ["http://rebind.test/", "http://meta.test/", "http://mixed.test/", "http://mapped.test/", "http://empty.test/", "http://nxdomain.test/"]) {
        try { await fetch(u); out.push("allowed"); } catch (e) { out.push(e.message); }
      }
      return out;"#,
        )
        .await;
    assert_eq!(
        v,
        json!([
            "fetch failed: host resolves to a blocked address (rebind.test)",
            "fetch failed: host resolves to a blocked address (meta.test)",
            "fetch failed: host resolves to a blocked address (mixed.test)",
            "fetch failed: host resolves to a blocked address (mapped.test)",
            "fetch failed: host did not resolve (empty.test)",
            "fetch failed: host did not resolve (nxdomain.test)",
        ])
    );
}

/// The connection goes to exactly the address that was resolved (and, for a
/// non-allow-listed name, validated): a rebinding resolver that answers
/// differently the second time is never asked again for that hop. If the HTTP
/// client re-resolved on its own, the request would go to 127.0.0.2, where
/// nothing listens (or would fail to resolve at all: the name is fake).
#[tokio::test(flavor = "multi_thread")]
async fn connections_use_the_single_resolution_per_hop() {
    let target = Target::start().await;
    let dns = Arc::new(FakeDns::default());
    dns.answer(
        "pinned.test",
        &[&["127.0.0.1"], &["127.0.0.2"], &["127.0.0.2"]],
    );
    let d = dns.clone();
    let hp = format!("pinned.test:{}", target.port);
    let env = Env::with(|c| {
        c.dns = d;
        c.unsafe_test_fetch_hosts = vec![hp.clone()];
    });
    let v = env
        .js(
            "",
            &format!("return (await fetch('http://{hp}/json')).json();"),
        )
        .await;
    assert_eq!(v, json!({ "hello": "world" }));
    assert_eq!(dns.calls.load(Ordering::SeqCst), 1);

    // A redirect is a new hop: resolved (and checked) again.
    dns.calls.store(0, Ordering::SeqCst);
    dns.answer("hop.test", &[&["127.0.0.1"]]);
    let hp2 = format!("hop.test:{}", target.port);
    let env = Env::with(|c| {
        c.dns = dns.clone();
        c.unsafe_test_fetch_hosts = vec![hp2.clone()];
    });
    let v = env.js("", &format!("const r = await fetch('http://{hp2}/redirect'); return [r.redirected, await r.text()];")).await;
    assert_eq!(v, json!([true, r#"{"hello":"world"}"#]));
    assert_eq!(dns.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn address_checks_cover_every_spelling() {
    let blocked = [
        "::ffff:127.0.0.1",
        "::ffff:7f00:1",
        "[::ffff:7f00:1]",
        "::ffff:a9fe:a9fe",
        "::ffff:10.1.2.3",
        "::7f00:1",
        "::",
        "[::]",
        "fe80::1",
        "febf::1",
        "fc00::1",
        "fdff::1",
        "fe80::1%eth0",
        "127.000.000.001",
        "0.1.2.3",
    ];
    for h in blocked {
        assert!(ssrf::is_blocked_host(h), "{h}");
    }
    let allowed = [
        "example.com",
        "8.8.8.8",
        "2606:4700::1111",
        "::ffff:8.8.8.8",
        "[2001:db8::1]",
        "172.15.0.1",
        "192.169.0.1",
        "fec0::1",
        // Hostnames starting with "fc"/"fd" are names, not ULA addresses.
        "fdic.gov",
        "fcbarcelona.com",
    ];
    for h in allowed {
        assert!(!ssrf::is_blocked_host(h), "{h}");
    }
}

// --- 4. /__fn path safety ----------------------------------------------------------------

#[test]
fn fn_paths_cannot_leave_server_dir() {
    assert_eq!(
        fn_relpath("/__fn/..%2fcron%2fjob"),
        Err(FnPathError::OutsideServerDir)
    );
    assert_eq!(
        fn_relpath("/__fn/a%2f..%2f..%2fpublic%2fx"),
        Err(FnPathError::OutsideServerDir)
    );
    assert_eq!(
        fn_relpath("/__fn/..%2f..%2fescape"),
        Err(FnPathError::OutsideServerDir)
    );
    assert_eq!(fn_relpath("/__fn/a/b"), Ok("server/a/b.js".into()));
    assert_eq!(fn_relpath("/__fn"), Ok("server/index.js".into()));
}

// --- global cap -------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_global_cap_evicts_idle_contexts_and_queues_busy_ones() {
    let env = Env::with(|c| c.max_contexts_total = 2);
    for i in 0..3 {
        env.write(&format!("server/h{i}.js"), &format!("export default async (req) => {{ if (req.wait) await new Promise((r) => setTimeout(r, req.wait)); return {i}; }};"));
    }
    // Sequential: the third evicts the least recently used idle context.
    for i in 0..3 {
        assert_eq!(env.ok(&format!("server/h{i}.js"), json!({})).await, i);
    }
    assert_eq!(env.sb.stats().live, 2);
    assert!(
        env.sb
            .pool_snapshot(SITE, "server/h0.js")
            .map_or(0, |p| p.live)
            == 0
    );
    // Three busy at once: one waits for a slot, and all succeed.
    let t0 = Instant::now();
    let rels: Vec<String> = (0..3).map(|i| format!("server/h{i}.js")).collect();
    let rs = join_all(
        rels.iter()
            .map(|rel| env.run(rel, json!({ "wait": 300 }), 5000)),
    )
    .await;
    assert_eq!(
        rs.iter().map(json).collect::<Vec<_>>(),
        vec![json!(0), json!(1), json!(2)]
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(600),
        "the third call had to wait: {:?}",
        t0.elapsed()
    );
    assert!(env.sb.stats().live <= 2);
}

// --- 5. robustness -----------------------------------------------------------------------

/// Many interrupted, timed-out, out-of-memory, crashing and abandoned runs, all
/// at once across handlers; then the process and pools are healthy: nothing
/// leaked a slot, nothing aborted in teardown, and every handler still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stress_interrupts_timeouts_and_teardown() {
    let target = Target::start().await;
    let env = Env::with(|c| {
        c.unsafe_test_fetch_hosts = vec![target.host_port()];
        c.late_job_grace = Duration::from_millis(100);
        c.max_contexts_total = 24;
    });
    let o = &target.origin;
    let kinds = [
        ("spin", "export default (req) => { if (req.ok) return 'ok'; for (;;) {} };".to_owned()),
        ("spin-async", "export default async (req) => { if (req.ok) return 'ok'; await null; for (;;) {} };".to_owned()),
        ("forever", "export default (req) => req.ok ? 'ok' : new Promise(() => {});".to_owned()),
        ("interval", "export default (req) => { setInterval(() => { for (let i = 0; i < 1e5; i++); }, 1); return req.ok ? 'ok' : 'x'; };".to_owned()),
        ("fetch", format!("export default async (req) => {{ if (req.ok) return 'ok'; return (await fetch('{o}/slow')).text(); }};")),
        ("detached", format!("export default (req) => {{ fetch('{o}/slow'); setTimeout(() => {{ for (;;) {{}} }}, 5); return req.ok ? 'ok' : 'x'; }};")),
        ("oom", "export default (req) => { if (req.ok) return 'ok'; const a = []; for (;;) a.push(new Array(1e5).fill(1)); };".to_owned()),
        ("throw", "export default (req) => { if (req.ok) return 'ok'; throw new Error('x'); };".to_owned()),
    ];
    for (k, src) in &kinds {
        env.write(&format!("server/{k}.js"), src);
    }
    for round in 0..3 {
        let calls = (0..80).map(|i| {
            let (k, _) = &kinds[i % kinds.len()];
            let rel = format!("server/{k}.js");
            let env = &env;
            async move {
                let r = env.run(&rel, json!({}), 150).await;
                if i % 7 == 0 {
                    env.sb.invalidate(SITE, &rel);
                }
                r
            }
        });
        let rs = join_all(calls).await;
        assert!(
            rs.iter()
                .all(|r| !matches!(r, RunResult::Error(m) if m.contains("worker failed"))),
            "round {round}: {rs:?}"
        );
    }
    // Let detached work and late jobs drain past deadline + grace.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let stats = env.sb.stats();
    assert_eq!(
        stats.live, stats.idle,
        "every remaining context is idle: {stats:?}"
    );
    for (k, _) in &kinds {
        let rel = format!("server/{k}.js");
        let snap = env.sb.pool_snapshot(SITE, &rel).unwrap();
        assert_eq!(snap.idle_inflight, 0, "{k}");
        assert!(snap.live <= 8, "{k}");
        assert_eq!(env.ok(&rel, json!({ "ok": true })).await, "ok", "{k}");
    }
    // Dropping the sandbox shuts every idle worker down cleanly.
    let Env { sb, .. } = env;
    drop(sb);
    tokio::time::sleep(Duration::from_millis(200)).await;
}

// --- idle TTL ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn idle_contexts_expire_after_the_ttl() {
    // The TTL is well above the gaps between calls below, so a loaded machine
    // doesn't expire a context the test expects to be reused.
    let env = Env::with(|c| c.idle_ttl = Some(Duration::from_millis(600)));
    // Module state shows whether a call reused the context.
    env.write("server/n.js", "let n = 0; export default () => ++n;");
    assert_eq!(env.ok("server/n.js", json!({})).await, 1);
    assert_eq!(env.ok("server/n.js", json!({})).await, 2);
    assert_eq!(env.sb.stats().idle, 1);
    assert!(eventually(|| env.sb.stats().live == 0).await);
    assert_eq!(env.sb.stats().pools, 0, "the emptied pool is forgotten");
    assert_eq!(env.ok("server/n.js", json!({})).await, 1, "a fresh context");

    // Kept busy more often than the TTL, a context lives on.
    for i in 2..=8 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.ok("server/n.js", json!({})).await, i);
    }
    assert!(eventually(|| env.sb.stats().live == 0).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_ttl_idle_contexts_stay() {
    let env = Env::with(|c| c.idle_ttl = None);
    env.write("server/n.js", "let n = 0; export default () => ++n;");
    assert_eq!(env.ok("server/n.js", json!({})).await, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.ok("server/n.js", json!({})).await, 2);
}

/// Expiry racing checkouts: with a 1 ms TTL nearly every context expires
/// between calls, while calls keep checking contexts out. Every call must
/// succeed (none is handed a context being shut down) and no slot may leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ttl_expiry_never_races_a_checkout() {
    let env = Env::with(|c| {
        c.idle_ttl = Some(Duration::from_millis(1));
        c.max_contexts_per_handler = 3;
    });
    for i in 0..4 {
        env.write(
            &format!("server/h{i}.js"),
            &format!("let n = 0; export default async (req) => {{ if (req.wait) await new Promise((r) => setTimeout(r, req.wait)); return [{i}, ++n]; }};"),
        );
    }
    // Run a fixed number of calls rather than for a fixed time, so a slow
    // machine makes the test slower, not weaker.
    const CALLS: usize = 300;
    let t0 = Instant::now();
    let fresh = AtomicUsize::new(0);
    let total = AtomicUsize::new(0);
    let callers = (0..12).map(|c| {
        let (env, fresh, total) = (&env, &fresh, &total);
        async move {
            let mut n = 0;
            while total.fetch_add(1, Ordering::Relaxed) < CALLS
                && t0.elapsed() < Duration::from_secs(30)
            {
                let h = (c + n) % 4;
                let wait = if n % 3 == 0 { 2 } else { 0 };
                let r = env
                    .run(&format!("server/h{h}.js"), json!({ "wait": wait }), 5000)
                    .await;
                let v = json(&r);
                assert_eq!(v[0], json!(h), "call {n} of caller {c}");
                if v[1] == json!(1) {
                    fresh.fetch_add(1, Ordering::Relaxed);
                }
                n += 1;
                if n % 5 == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            n
        }
    });
    let calls: usize = join_all(callers).await.into_iter().sum();
    assert!(calls >= CALLS, "only {calls} calls in {:?}", t0.elapsed());
    // Contexts really did expire under the callers (each fresh one counts 1).
    let fresh = fresh.into_inner();
    assert!(
        fresh > 20 && fresh < calls,
        "{fresh} fresh contexts for {calls} calls"
    );
    assert!(
        eventually(|| env.sb.stats().live == 0).await,
        "{:?}",
        env.sb.stats()
    );
}
