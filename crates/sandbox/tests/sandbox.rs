//! Port of src/sandbox.test.ts: the SSRF guard, running handlers, module
//! loading and reloads, ctx.user / ctx.env / ctx.kv, disposal and pool rules.
#![allow(clippy::unwrap_used)]

mod common;

use std::net::IpAddr;
use std::time::Duration;

use common::*;
use serde_json::json;
use singlepage_sandbox::ssrf::{blocked_host_reason, is_blocked_host};
use singlepage_sandbox::{RunOptions, RunResult};

#[test]
fn ssrf_guard_blocks_loopback_private_and_link_local_hosts() {
    for h in [
        "localhost",
        "app.localhost",
        "127.0.0.1",
        "127.5.5.5",
        "0.0.0.0",
        "10.0.0.1",
        "192.168.1.1",
        "172.16.0.1",
        "172.31.255.255",
        "169.254.169.254",
        "::1",
        "[::1]",
    ] {
        assert!(is_blocked_host(h), "{h}");
    }
}

#[test]
fn ssrf_guard_allows_public_hosts() {
    for h in [
        "example.com",
        "api.github.com",
        "8.8.8.8",
        "172.32.0.1",
        "1.1.1.1",
    ] {
        assert!(!is_blocked_host(h), "{h}");
    }
}

#[test]
fn ssrf_guard_blocks_ipv4_mapped_ipv6_forms() {
    for h in [
        "::ffff:127.0.0.1",
        "[::ffff:127.0.0.1]",
        "::ffff:169.254.169.254",
    ] {
        assert!(is_blocked_host(h), "{h}");
    }
}

fn addrs(list: &[&str]) -> Result<Vec<IpAddr>, ()> {
    Ok(list.iter().map(|a| a.parse().unwrap()).collect())
}

#[test]
fn blocked_host_reason_rejects_blocked_literals_without_resolving() {
    let explode = || -> Result<Vec<IpAddr>, ()> {
        panic!("resolver should not be called for a blocked literal")
    };
    assert!(blocked_host_reason("127.0.0.1", explode).is_some());
    assert!(blocked_host_reason("169.254.169.254", explode).is_some());
}

#[test]
fn blocked_host_reason_rejects_names_resolving_to_a_blocked_address() {
    assert_eq!(
        blocked_host_reason("evil.example.com", || addrs(&["169.254.169.254"])),
        Some("host resolves to a blocked address")
    );
    assert_eq!(
        blocked_host_reason("mixed.example.com", || addrs(&[
            "93.184.216.34",
            "127.0.0.1"
        ])),
        Some("host resolves to a blocked address")
    );
}

#[test]
fn blocked_host_reason_allows_names_resolving_to_public_addresses() {
    assert_eq!(
        blocked_host_reason("example.com", || addrs(&["93.184.216.34"])),
        None
    );
}

#[test]
fn blocked_host_reason_rejects_names_that_fail_to_resolve() {
    assert_eq!(
        blocked_host_reason("0x7f000001", || Err::<Vec<IpAddr>, _>("ENOTFOUND")),
        Some("host did not resolve")
    );
    assert_eq!(
        blocked_host_reason("void.example.com", || addrs(&[])),
        Some("host did not resolve")
    );
}

#[tokio::test]
async fn runs_a_handler_and_returns_its_value() {
    let env = Env::new();
    env.write(
        "server/echo.js",
        "export default (req, ctx) => ctx.json({ echoed: req.query.n });",
    );
    let v = env
        .ok("server/echo.js", json!({ "query": { "n": 5 } }))
        .await;
    let body: serde_json::Value = serde_json::from_str(v["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["echoed"], 5);
}

#[tokio::test]
async fn loads_relative_modules_and_transitive_imports_within_a_site() {
    let env = Env::new();
    env.write(
        "shared/format.js",
        r#"export const format = (value) => "hello " + value;"#,
    );
    env.write(
        "server/lib/message.js",
        r#"import { format } from "../../shared/format.js";
           export default (name) => format(name);"#,
    );
    env.write(
        "server/imported.js",
        r#"import message from "./lib/message.js";
           export default (req, ctx) => ctx.text(message(req.query.name));"#,
    );
    let v = env
        .ok("server/imported.js", json!({ "query": { "name": "Ada" } }))
        .await;
    assert_eq!(v["body"], "hello Ada");
}

#[tokio::test]
async fn reloads_a_handler_when_an_imported_module_changes() {
    let env = Env::new();
    env.write("server/changing-value.js", r#"export default "first";"#);
    env.write(
        "server/changing.js",
        r#"import value from "./changing-value.js";
           export default () => ({ value });"#,
    );
    assert_eq!(
        env.ok("server/changing.js", json!({})).await["value"],
        "first"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    env.write("server/changing-value.js", r#"export default "second";"#);
    assert_eq!(
        env.ok("server/changing.js", json!({})).await["value"],
        "second"
    );
}

#[tokio::test]
async fn rejects_imports_outside_the_site_and_bare_module_imports() {
    let env = Env::new();
    env.write(
        "server/outside.js",
        r#"import value from "../../../outside.js"; export default () => value;"#,
    );
    let r = env.err("server/outside.js").await;
    assert!(
        r.error_message()
            .unwrap()
            .contains("module path not allowed"),
        "{r:?}"
    );

    env.write(
        "server/bare.js",
        r#"import value from "some-package"; export default () => value;"#,
    );
    let r = env.err("server/bare.js").await;
    assert!(
        r.error_message()
            .unwrap()
            .contains("only relative module imports are allowed"),
        "{r:?}"
    );
}

#[tokio::test]
async fn ctx_user_exposes_a_private_per_user_store_and_is_null_without_a_caller() {
    let env = Env::new();
    env.write(
        "server/profile.js",
        r#"export default (req, ctx) => {
          if (!ctx.user) return ctx.json({ user: null });
          ctx.user.kv.set("name", req.query.name);
          return ctx.json({ id: ctx.user.id, name: ctx.user.kv.get("name"), keys: ctx.user.kv.keys() });
        };"#,
    );
    let mut opts = RunOptions::new(Duration::from_secs(2));
    opts.user = Some("u123".into());
    let r = env
        .run_opts(
            "server/profile.js",
            json!({ "query": { "name": "Ada" } }),
            opts,
        )
        .await;
    let body: serde_json::Value = serde_json::from_str(json(&r)["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["id"], "u123");
    assert_eq!(body["name"], "Ada");
    assert_eq!(body["keys"], json!(["name"]));
    assert_eq!(
        env.host.kv_entry(SITE, "user:u123:name"),
        Some((r#""Ada""#.into(), "private".into()))
    );

    // No caller: reuses the pooled context, proving the per-call reset.
    let r = env.run("server/profile.js", json!({}), 2000).await;
    let body: serde_json::Value = serde_json::from_str(json(&r)["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["user"], serde_json::Value::Null);
    assert_eq!(
        env.sb
            .pool_snapshot(SITE, "server/profile.js")
            .unwrap()
            .live,
        1
    );
}

#[tokio::test]
async fn ctx_env_exposes_the_sites_env_and_rereads_it_per_call() {
    let env = Env::new();
    env.write(".env", "API_KEY=first\nOTHER=x\n");
    env.write("server/env.js", "export default (req, ctx) => ctx.json({ key: ctx.env.API_KEY, missing: ctx.env.NOPE ?? null });");
    let body = |r: &RunResult| -> serde_json::Value {
        serde_json::from_str(json(r)["body"].as_str().unwrap()).unwrap()
    };
    let r = env.run("server/env.js", json!({}), 2000).await;
    assert_eq!(body(&r), json!({ "key": "first", "missing": null }));
    env.write(".env", "API_KEY=second\n");
    let r = env.run("server/env.js", json!({}), 2000).await;
    assert_eq!(body(&r)["key"], "second");
}

#[tokio::test]
async fn ctx_env_is_frozen() {
    let env = Env::new();
    env.write(".env", "A=1\n");
    env.write(
        "server/freeze.js",
        r#"export default (req, ctx) => {
          try { ctx.env.A = "mutated"; } catch (e) {}
          return ctx.json({ a: ctx.env.A });
        };"#,
    );
    let r = env.run("server/freeze.js", json!({}), 2000).await;
    assert_eq!(json(&r)["body"], r#"{"a":"1"}"#);
}

#[tokio::test]
async fn ctx_kv_set_forwards_a_visibility_class_to_the_backend() {
    let env = Env::new();
    env.write(
        "server/secret.js",
        r#"export default (req, ctx) => {
          ctx.kv.set("apiKey", "s3cret", { class: "private" });
          ctx.kv.set("config", { theme: "dark" }, { class: "readonly" });
          ctx.kv.set("count", 1);
          ctx.kv.setClass("count", "private");
          return ctx.json({ ok: true });
        };"#,
    );
    let r = env.run("server/secret.js", json!({}), 2000).await;
    assert!(matches!(r, RunResult::Ok(_)), "{r:?}");
    assert_eq!(
        env.host.kv_entry(SITE, "apiKey"),
        Some((r#""s3cret""#.into(), "private".into()))
    );
    assert_eq!(env.host.kv_entry(SITE, "config").unwrap().1, "readonly");
    assert_eq!(env.host.kv_entry(SITE, "count").unwrap().1, "private");
}

#[tokio::test]
async fn invalidate_disposes_cleanly_and_the_engine_stays_usable() {
    let env = Env::new();
    env.write(
        "server/ping.js",
        r#"export default () => ({ status: 200, body: "pong" });"#,
    );
    assert!(matches!(
        env.run("server/ping.js", json!({}), 2000).await,
        RunResult::Ok(_)
    ));
    env.sb.invalidate(SITE, "server/ping.js");
    assert_eq!(
        env.sb.pool_snapshot(SITE, "server/ping.js").unwrap().live,
        0
    );
    let r = env.run("server/ping.js", json!({}), 2000).await;
    assert_eq!(json(&r)["body"], "pong");
}

#[tokio::test]
async fn invalidate_site_drops_every_pool_of_the_site() {
    let env = Env::new();
    env.write("server/a.js", "export default () => 1;");
    env.write("server/b.js", "export default () => 2;");
    env.write_in("other", "server/a.js", "export default () => 3;");
    env.ok("server/a.js", json!({})).await;
    env.ok("server/b.js", json!({})).await;
    assert!(matches!(
        env.sb
            .run_module(
                "other",
                "server/a.js",
                "{}",
                RunOptions::new(Duration::from_secs(2))
            )
            .await,
        RunResult::Ok(_)
    ));
    assert_eq!(env.sb.stats().live, 3);
    env.sb.invalidate_site(SITE);
    assert!(env.sb.pool_snapshot(SITE, "server/a.js").is_none());
    assert_eq!(env.sb.stats().live, 1);
    assert_eq!(env.ok("server/a.js", json!({})).await, 1);
}

// Regression: a handler that kicks off an async host call without awaiting it
// must not go back into the idle pool while that call is in flight.
#[tokio::test(flavor = "multi_thread")]
async fn detached_async_work_keeps_the_context_out_of_the_idle_pool() {
    let target = Target::start().await;
    let env = Env::with(|c| c.unsafe_test_fetch_hosts = vec![target.host_port()]);
    env.write(
        "server/detached.js",
        &format!(
            r#"export default function (req, ctx) {{
               ctx.fetch("{}/slow").then(() => {{}}).catch(() => {{}});
               return {{ accepted: true }};
             }}"#,
            target.origin
        ),
    );
    let r = env.run("server/detached.js", json!({}), 3000).await;
    assert!(matches!(r, RunResult::Ok(_)), "{r:?}");
    let snap = env.sb.pool_snapshot(SITE, "server/detached.js").unwrap();
    assert_eq!(snap.idle, 0, "parked while the fetch drains");
    assert_eq!(snap.idle_inflight, 0);
    // The fetch (2 s) lands within deadline + grace: the context then goes idle.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        env.sb.pool_snapshot(SITE, "server/detached.js").unwrap(),
        singlepage_sandbox::PoolSnapshot {
            idle: 1,
            live: 1,
            idle_inflight: 0
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_concurrent_requests_to_the_same_handler() {
    let env = Env::new();
    env.write(
        "server/id.js",
        r#"export default async function (req) {
           await Promise.resolve();
           return { n: req.query.n };
         }"#,
    );
    let calls = (0..12).map(|i| env.run("server/id.js", json!({ "query": { "n": i } }), 2000));
    let results = join_all(calls).await;
    let mut got: Vec<i64> = results
        .iter()
        .map(|r| json(r)["n"].as_i64().unwrap())
        .collect();
    got.sort();
    assert_eq!(got, (0..12).collect::<Vec<_>>());
}
