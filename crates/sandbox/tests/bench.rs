//! Measurements, not assertions. Run in release:
//!
//!   cargo test --release -p singlepage-sandbox --test bench -- --ignored --nocapture
#![allow(clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::json;
use singlepage_sandbox::RunResult;

fn rss_kb() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

fn pct(mut v: Vec<Duration>, p: f64) -> Duration {
    v.sort();
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

async fn throughput(env: &Env, rels: &[String], concurrency: usize, dur: Duration) -> f64 {
    let t0 = Instant::now();
    let workers = (0..concurrency).map(|i| {
        let rel = rels[i % rels.len()].clone();
        async move {
            let mut n = 0u64;
            while t0.elapsed() < dur {
                let r = env.run(&rel, json!({}), 10_000).await;
                assert!(matches!(r, RunResult::Ok(_)), "{r:?}");
                n += 1;
            }
            n
        }
    });
    let total: u64 = join_all(workers).await.into_iter().sum();
    total as f64 / t0.elapsed().as_secs_f64()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn bench() {
    let target = Target::start().await;
    let env = Env::with(|c| {
        c.unsafe_test_fetch_hosts = vec![target.host_port()];
        c.max_contexts_total = 4096;
    });

    // Cold context build: first call on a fresh handler (thread + runtime + prelude + module).
    let mut cold = Vec::new();
    for i in 0..30 {
        let rel = format!("server/cold{i}.js");
        env.write(&rel, "export default () => 1;");
        let t = Instant::now();
        env.run(&rel, json!({}), 5000).await;
        cold.push(t.elapsed());
    }
    println!(
        "cold build: median {:?}, p90 {:?}",
        pct(cold.clone(), 0.5),
        pct(cold, 0.9)
    );

    // Warm call latency, sequential.
    env.write("server/warm.js", "export default (req) => ({ ok: true });");
    env.run("server/warm.js", json!({}), 5000).await;
    let mut warm = Vec::new();
    for _ in 0..2000 {
        let t = Instant::now();
        env.run("server/warm.js", json!({}), 5000).await;
        warm.push(t.elapsed());
    }
    println!(
        "warm call: median {:?}, p99 {:?}",
        pct(warm.clone(), 0.5),
        pct(warm, 0.99)
    );

    // Throughput: one trivial handler, one ~CPU-heavy handler, and many handlers.
    let d = Duration::from_secs(2);
    env.write(
        "server/cpu.js",
        "export default () => { let s = 0; for (let i = 0; i < 2e5; i++) s += i % 7; return s; };",
    );
    env.run("server/cpu.js", json!({}), 5000).await;
    let one = vec!["server/warm.js".to_owned()];
    let cpu = vec!["server/cpu.js".to_owned()];
    let many: Vec<String> = (0..64)
        .map(|i| {
            let rel = format!("server/many{i}.js");
            env.write(&rel, "export default () => { let s = 0; for (let i = 0; i < 2e5; i++) s += i % 7; return s; };");
            rel
        })
        .collect();
    for c in [1, 8, 64] {
        println!(
            "throughput c={c:>2}: trivial one handler {:>8.0}/s | cpu one handler {:>6.0}/s | cpu 64 handlers {:>6.0}/s",
            throughput(&env, &one, c, d).await,
            throughput(&env, &cpu, c, d).await,
            throughput(&env, &many, c, d).await
        );
    }

    // Memory per idle context.
    let before = rss_kb();
    let n = 200;
    for i in 0..n {
        let rel = format!("server/mem{i}.js");
        env.write(&rel, "export default () => 1;");
        env.run(&rel, json!({}), 5000).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = rss_kb();
    println!(
        "idle contexts: {} live; RSS +{} KB for {n} -> {:.0} KB each",
        env.sb.stats().live,
        after - before,
        (after - before) as f64 / n as f64
    );

    // Byte/text hot paths. Each case returns its own timing in ms (Date.now()
    // inside the handler, so context build and the fetch itself are excluded
    // unless stated). MIX builds ~5 MB of mixed ASCII/multibyte text.
    let o = &target.origin;
    let mix = format!(
        "const MIX = {}.repeat(Math.floor({} / {}));",
        serde_json::Value::from(MIXED_UNIT),
        FIVE_MB,
        MIXED_UNIT.len()
    );
    let keys = format!(
        "const der = (pem) => Uint8Array.fromBase64(pem.replace(/-----[^-]+-----/g, '').replace(/\\s/g, '')); const RSA_PRIVATE = {}; const RSA_PUBLIC = {}; const EC_PRIVATE = {}; const EC_JWK = {};",
        serde_json::Value::from(include_str!("fixtures/keys/rsa2048.pkcs8.pem")),
        serde_json::Value::from(include_str!("fixtures/keys/rsa2048.spki.pem")),
        serde_json::Value::from(include_str!("fixtures/keys/p256.pkcs8.pem")),
        serde_json::Value::from(include_str!("fixtures/keys/p256.public.jwk.json")),
    );
    let time = |setup: &str, op: &str| {
        format!("{setup} const t = Date.now(); {op}; return Date.now() - t;")
    };
    let enc = |kb: usize| {
        time(
            &format!("const s = 'x'.repeat({kb} * 1024);"),
            "new TextEncoder().encode(s)",
        )
    };
    let cases = [
        ("TextEncoder.encode(256 KB ASCII)", enc(256)),
        ("TextEncoder.encode(1 MB ASCII)", enc(1024)),
        (
            "TextEncoder.encode(5 MB mixed)",
            time(&mix, "new TextEncoder().encode(MIX)"),
        ),
        (
            "TextDecoder.decode(5 MB mixed)",
            time(
                &format!("{mix} const b = new TextEncoder().encode(MIX);"),
                "new TextDecoder().decode(b)",
            ),
        ),
        (
            "TextEncoder.encodeInto(5 MB mixed)",
            time(
                &format!("{mix} const d = new Uint8Array(6 * 1024 * 1024);"),
                "new TextEncoder().encodeInto(MIX, d)",
            ),
        ),
        (
            "Response.arrayBuffer() on 1 MB fetched text",
            time(
                &format!("const r = await fetch('{o}/text-1mb');"),
                "await r.arrayBuffer()",
            ),
        ),
        (
            "Response.arrayBuffer() on 5 MB fetched mixed text",
            time(
                &format!("const r = await fetch('{o}/mixed-5mb');"),
                "await r.arrayBuffer()",
            ),
        ),
        (
            "Response.text() on 5 MB fetched mixed text",
            time(
                &format!("const r = await fetch('{o}/mixed-5mb');"),
                "await r.text()",
            ),
        ),
        (
            "Response.json() on 5 MB fetched text body",
            time(
                &format!("{mix} const r = new Response(JSON.stringify(MIX));"),
                "await r.json()",
            ),
        ),
        (
            "fetch + arrayBuffer() of 5 MB binary",
            time(
                "",
                &format!("await (await fetch('{o}/binary-5mb')).arrayBuffer()"),
            ),
        ),
        (
            "fetch + text() of 5 MB mixed text",
            time("", &format!("await (await fetch('{o}/mixed-5mb')).text()")),
        ),
        (
            "fetch POST of a 5 MB Uint8Array body",
            time(
                "const b = new Uint8Array(5 * 1024 * 1024).fill(200);",
                &format!("await fetch('{o}/echo', {{ method: 'POST', body: b }})"),
            ),
        ),
        (
            "crypto.subtle.digest(SHA-256, 5 MB)",
            time(
                "const b = new Uint8Array(5 * 1024 * 1024).fill(7);",
                "await crypto.subtle.digest('SHA-256', b)",
            ),
        ),
        (
            "HMAC-SHA-256 sign of 5 MB",
            time(
                "const b = new Uint8Array(5 * 1024 * 1024).fill(7); const k = await crypto.subtle.importKey('raw', new Uint8Array(32), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);",
                "await crypto.subtle.sign('HMAC', k, b)",
            ),
        ),
        (
            "crypto.subtle.digest(SHA-256, 64 B) x1000",
            time(
                "const b = new Uint8Array(64).fill(7);",
                "for (let i = 0; i < 1000; i++) await crypto.subtle.digest('SHA-256', b)",
            ),
        ),
        (
            "HMAC-SHA-256 sign + verify of 64 B x1000",
            time(
                "const b = new Uint8Array(64).fill(7); const k = await crypto.subtle.importKey('raw', new Uint8Array(32), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign', 'verify']);",
                "for (let i = 0; i < 1000; i++) await crypto.subtle.verify('HMAC', k, await crypto.subtle.sign('HMAC', k, b), b)",
            ),
        ),
        (
            "crypto.getRandomValues(16 B) x1000",
            time(
                "const b = new Uint8Array(16);",
                "for (let i = 0; i < 1000; i++) crypto.getRandomValues(b)",
            ),
        ),
        (
            "fetch + arrayBuffer() of 4 B binary x100",
            time(
                "",
                &format!(
                    "for (let i = 0; i < 100; i++) await (await fetch('{o}/binary')).arrayBuffer()"
                ),
            ),
        ),
        (
            "RS256 sign (2048-bit, crypto.subtle) x100",
            time(
                &format!(
                    "{keys} const k = await crypto.subtle.importKey('pkcs8', der(RSA_PRIVATE), {{ name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }}, false, ['sign']); const m = new Uint8Array(200);"
                ),
                "for (let i = 0; i < 100; i++) await crypto.subtle.sign('RSASSA-PKCS1-v1_5', k, m)",
            ),
        ),
        (
            "RS256 verify (2048-bit, crypto.subtle) x100",
            time(
                &format!(
                    "{keys} const a = {{ name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256' }}; const m = new Uint8Array(200); const s = await crypto.subtle.sign(a, await crypto.subtle.importKey('pkcs8', der(RSA_PRIVATE), a, false, ['sign']), m); const k = await crypto.subtle.importKey('spki', der(RSA_PUBLIC), a, false, ['verify']);"
                ),
                "for (let i = 0; i < 100; i++) await crypto.subtle.verify(a, k, s, m)",
            ),
        ),
        (
            "ES256 sign + verify (crypto.subtle) x100",
            time(
                &format!(
                    "{keys} const c = {{ name: 'ECDSA', namedCurve: 'P-256' }}, a = {{ name: 'ECDSA', hash: 'SHA-256' }}; const sk = await crypto.subtle.importKey('pkcs8', der(EC_PRIVATE), c, false, ['sign']); const pk = await crypto.subtle.importKey('jwk', JSON.parse(EC_JWK), c, false, ['verify']); const m = new Uint8Array(200);"
                ),
                "for (let i = 0; i < 100; i++) await crypto.subtle.verify(a, pk, await crypto.subtle.sign(a, sk, m), m)",
            ),
        ),
        (
            "crypto.getRandomValues(64 KB) x100",
            time(
                "const b = new Uint8Array(65536);",
                "for (let i = 0; i < 100; i++) crypto.getRandomValues(b)",
            ),
        ),
        (
            "btoa(1 MB binary string)",
            time(
                "const s = String.fromCharCode(200).repeat(1024 * 1024);",
                "btoa(s)",
            ),
        ),
        (
            "atob(1.33 MB base64)",
            time("const s = 'yMjI'.repeat(1024 * 1024 / 3);", "atob(s)"),
        ),
        // Web APIs, each case 1000 times (first use included).
        (
            "new URL(absolute) + href x1000",
            time(
                "let n = 0;",
                "for (let i = 0; i < 1000; i++) n += new URL('https://user@example.com:8080/a/b/../c?x=' + i + '#f').href.length",
            ),
        ),
        (
            "new URL(relative, base) + 4 getters x1000",
            time(
                "let n = 0;",
                "for (let i = 0; i < 1000; i++) { const u = new URL('../p/' + i + '?q=1', 'https://h.test/a/b/'); n += u.pathname.length + u.search.length + u.host.length + u.origin.length; }",
            ),
        ),
        (
            "URL setters (pathname, search, hash) x1000",
            time(
                "const u = new URL('https://h.test/');",
                "for (let i = 0; i < 1000; i++) { u.pathname = '/p/' + i; u.search = 'a=' + i; u.hash = 'h' + i; }",
            ),
        ),
        (
            "URLSearchParams parse 20 pairs + get + toString x1000",
            time(
                "const q = Array.from({ length: 20 }, (_, i) => 'k' + i + '=v%20' + i).join('&'); let n = 0;",
                "for (let i = 0; i < 1000; i++) { const p = new URLSearchParams(q); p.append('z', 'a b&c'); n += p.get('k7').length + p.toString().length; }",
            ),
        ),
        (
            "Headers from 10 entries + get/set/iterate x1000",
            time(
                "const init = Object.fromEntries(Array.from({ length: 10 }, (_, i) => ['X-H' + i, 'v' + i])); let n = 0;",
                "for (let i = 0; i < 1000; i++) { const h = new Headers(init); h.set('content-type', 'text/plain'); h.append('set-cookie', 'a=1'); n += h.get('x-h3').length + [...h].length; }",
            ),
        ),
        (
            "new Response(string).text() x1000",
            time(
                "let n = 0;",
                "for (let i = 0; i < 1000; i++) n += (await new Response('hello ' + i).text()).length",
            ),
        ),
        (
            "new Response(json).json() + clone x1000",
            time(
                "const s = JSON.stringify({ a: 1, b: [1, 2, 3], c: 'x' }); let n = 0;",
                "for (let i = 0; i < 1000; i++) { const r = new Response(s, { headers: { 'content-type': 'application/json' } }); n += (await r.clone().json()).a; }",
            ),
        ),
        (
            "new Request(url, init) x1000",
            time(
                "let n = 0;",
                "for (let i = 0; i < 1000; i++) n += new Request('https://h.test/p?i=' + i, { method: 'post', body: 'x', headers: { 'x-a': '1' } }).url.length",
            ),
        ),
        (
            "structuredClone(30-node object) x1000",
            time(
                "const o = { a: [1, 2, { b: 'c', d: new Date(0) }], m: new Map([[1, { x: 1 }]]), s: new Set([1, 2]), u: new Uint8Array(16), n: { deep: { deeper: { deepest: [1, 2, 3] } } } }; let n = 0;",
                "for (let i = 0; i < 1000; i++) n += structuredClone(o).a.length",
            ),
        ),
        (
            "EventTarget add + dispatch + remove x1000",
            time(
                "const et = new EventTarget(); let n = 0; const f = () => n++;",
                "for (let i = 0; i < 1000; i++) { et.addEventListener('x', f); et.dispatchEvent(new Event('x')); et.removeEventListener('x', f); }",
            ),
        ),
        (
            "AbortController + listener + abort x1000",
            time(
                "let n = 0;",
                "for (let i = 0; i < 1000; i++) { const c = new AbortController(); c.signal.addEventListener('abort', () => n++); c.abort(); n += c.signal.reason instanceof DOMException ? 1 : 0; }",
            ),
        ),
    ];
    for (i, (name, body)) in cases.into_iter().enumerate() {
        let rel = format!("server/case{i}.js");
        env.write(&rel, &format!("export default async () => {{ {body} }};"));
        match env.run(&rel, json!({}), 60_000).await {
            RunResult::Ok(r) => println!("{name}: {} ms", r.json),
            other => println!("{name}: failed: {other:?}"),
        }
    }
}
