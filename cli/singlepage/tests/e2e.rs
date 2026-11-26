//! End-to-end: the real `singlepage` binary in a temp project against the
//! real server. These check behaviour (what reaches the server, what the
//! project holds afterwards); tests/cli.rs snapshots the exact output.

mod support;

use std::time::Duration;

use support::e2e::{ADMIN, Project, Server};
use support::poll;

const WAIT: Duration = Duration::from_secs(20);

/// Poll a site path until `pred(status, body)` holds.
fn wait_site(
    server: &Server,
    site: &str,
    path: &str,
    what: &str,
    pred: impl Fn(u16, &str) -> bool,
) -> String {
    poll(&format!("{what} ({path})"), WAIT, || {
        server
            .get(site, path)
            .filter(|(s, b)| pred(*s, b))
            .map(|(_, b)| b)
    })
}

#[test]
fn init_writes_files_and_creates_a_reachable_site() {
    let server = Server::start();
    let p = Project::new("init");
    // The endpoint from the prompt.
    let r = p.run(
        &["init"],
        &format!("{}\n", server.endpoint()),
        &[("SINGLEPAGE_APP_TOKEN", ADMIN)],
    );
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains(&format!("✓ Created site \"{}\"", p.name)),
        "{r:?}"
    );

    let cfg: serde_json::Value = serde_json::from_str(&p.read("singlepage.json")).expect("config");
    assert_eq!(cfg["endpoint"], server.endpoint());
    assert_eq!(cfg["site"], p.name.as_str());
    // The site URL is built from the Host the API was called with.
    assert_eq!(
        cfg["url"],
        format!("http://{}.localhost:{}/", p.name, server.port)
    );
    let creds = p.creds();
    assert_eq!(creds["adminToken"], ADMIN);
    assert!(creds["deployKey"].as_str().is_some_and(|k| k.len() > 20));
    assert_eq!(p.read(".gitignore"), ".singlepage.credentials.json\n.env\n");
    for d in ["public", "server", "cron"] {
        assert!(p.path(d).is_dir(), "{d}/");
    }
    assert!(
        p.read(".claude/skills/singlepage/SKILL.md")
            .contains(&p.name)
    );
    assert!(p.read("AGENTS.md").contains("<!-- END singlepage -->"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(p.path(".singlepage.credentials.json"))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The site exists: its host is routed (no index.html yet).
    let (status, _) = server.get(&p.name, "/").expect("site answers");
    assert!(status == 200 || status == 404, "status {status}");
    let (status, _) = server.get("no-such-site-e2e", "/").expect("answers");
    assert_ne!(status, 200);

    // regen-docs works on the result, without the server.
    let r = p.run(&["regen-docs"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");

    // A second init keeps the project: no new site, the config (with the
    // cron map the user added) untouched, the guide refreshed.
    let mut cfg = cfg;
    cfg["cron"] = serde_json::json!({ "tick": "* * * * *" });
    p.write("singlepage.json", &cfg.to_string());
    std::fs::remove_file(p.path("AGENTS.md")).expect("rm");
    let r = p.run(&["init"], "", &[("SINGLEPAGE_APP_TOKEN", ADMIN)]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("Already set up"), "{r:?}");
    assert_eq!(p.read("singlepage.json"), cfg.to_string());
    assert!(p.read("AGENTS.md").contains(&p.name));
    let second = format!("/api/sites/{}-1/domains", p.name);
    assert_eq!(
        server.api("GET", &second, ADMIN, b"").map(|r| r.0),
        Some(404)
    );
}

#[test]
fn watch_syncs_files_code_and_reports_build_errors() {
    let server = Server::start();
    let p = Project::new("watch");
    p.init(&server);
    let site = p.name.clone();
    p.write("public/index.html", "<h1>v1</h1>\n");
    p.write("public/.hidden", "never synced");
    p.write(
        "shared/greet.ts",
        "export const greet = (n: string): string => `hello ${n}`;\n",
    );
    p.write(
        "server/hi.ts",
        "import { greet } from \"../shared/greet.ts\";\nexport default (req: unknown, ctx: any) => ctx.json({ msg: greet(\"ada\") });\n",
    );

    let w = p.spawn(&["watch"], &[]);
    w.wait_for("Press Ctrl-C to stop.", 1, WAIT);
    let out = w.stdout();
    // singlepage.json, .env, public/index.html, and server/hi.ts bundled
    assert!(out.contains("Uploading 4 file(s)"), "{out}");
    assert!(
        out.contains("  ↑ server/hi.js (bundled from server/hi.ts)"),
        "{out}"
    );

    wait_site(&server, &site, "/", "initial index", |s, b| {
        s == 200 && b.contains("<h1>v1</h1>")
    });
    assert_ne!(server.get(&site, "/.hidden").map(|r| r.0), Some(200));
    wait_site(&server, &site, "/__fn/hi", "initial fn", |s, b| {
        s == 200 && b.contains("hello ada")
    });

    // Edit, new file (in a new directory), delete.
    p.write("public/index.html", "<h1>v2</h1>\n");
    wait_site(&server, &site, "/", "edited index", |s, b| {
        s == 200 && b.contains("<h1>v2</h1>")
    });
    p.write("public/new/dir/n.txt", "new file");
    wait_site(&server, &site, "/new/dir/n.txt", "new file", |s, b| {
        s == 200 && b == "new file"
    });
    std::fs::remove_file(p.path("public/new/dir/n.txt")).expect("rm");
    wait_site(&server, &site, "/new/dir/n.txt", "deleted file", |s, _| {
        s == 404
    });
    w.wait_for("  ✗ public/new/dir/n.txt (deleted)", 1, WAIT);

    // Rapid successive saves: the last write wins.
    for i in 0..10 {
        p.write("public/rapid.txt", &format!("save {i}"));
    }
    wait_site(&server, &site, "/rapid.txt", "last rapid save", |s, b| {
        s == 200 && b == "save 9"
    });

    // A whole directory created and then removed.
    p.write("public/tree/a/1.txt", "1");
    p.write("public/tree/b/2.txt", "2");
    wait_site(&server, &site, "/tree/b/2.txt", "new tree", |s, b| {
        s == 200 && b == "2"
    });
    std::fs::remove_dir_all(p.path("public/tree")).expect("rm -r");
    wait_site(&server, &site, "/tree/a/1.txt", "removed tree", |s, _| {
        s == 404
    });
    wait_site(&server, &site, "/tree/b/2.txt", "removed tree", |s, _| {
        s == 404
    });

    // Atomic-rename save, as editors do.
    p.write("public/.index.html.tmp", "<h1>v3</h1>\n");
    std::fs::rename(
        p.path("public/.index.html.tmp"),
        p.path("public/index.html"),
    )
    .expect("rename");
    wait_site(&server, &site, "/", "renamed-over index", |s, b| {
        s == 200 && b.contains("<h1>v3</h1>")
    });

    // A shared module changes: the entry importing it is rebuilt.
    p.write(
        "shared/greet.ts",
        "export const greet = (n: string): string => `hey ${n}`;\n",
    );
    wait_site(&server, &site, "/__fn/hi", "rebuilt fn", |s, b| {
        s == 200 && b.contains("hey ada")
    });

    // A build error is reported and the last good bundle stays live.
    p.write(
        "server/hi.ts",
        "export default (req, ctx) => ctx.json({ msg: \n",
    );
    w.wait_for("  ✗ build server/hi.ts failed", 1, WAIT);
    let (s, b) = server.get(&site, "/__fn/hi").expect("fn");
    assert!(s == 200 && b.contains("hey ada"), "{s} {b}");
    p.write(
        "server/hi.ts",
        "export default (req: unknown, ctx: any) => ctx.json({ msg: \"fixed\" });\n",
    );
    w.wait_for("  ✓ build server/hi.ts fixed", 1, WAIT);
    wait_site(&server, &site, "/__fn/hi", "fixed fn", |s, b| {
        s == 200 && b.contains("fixed")
    });

    // The .env guard.
    p.write(".env", "OK=1\nSINGLEPAGE_APP_TOKEN=leak\n");
    w.wait_for(
        "  ✗ not syncing .env: it defines operator variables",
        1,
        WAIT,
    );

    // Deleting the entry removes its bundle.
    std::fs::remove_file(p.path("server/hi.ts")).expect("rm");
    wait_site(&server, &site, "/__fn/hi", "removed fn", |s, _| s == 404);
    w.wait_for("  ✗ server/hi.js (deleted)", 1, WAIT);

    // public/ goes away: its files stay live and watch keeps going; once
    // it is back, syncing resumes.
    std::fs::remove_dir_all(p.path("public")).expect("rm -r");
    w.wait_for("  ! public/ doesn't exist", 1, WAIT);
    std::thread::sleep(Duration::from_millis(2500)); // at least one more pass
    let (s, b) = server.get(&site, "/").expect("index");
    assert!(s == 200 && b.contains("<h1>v3</h1>"), "{s} {b}");
    p.write("public/index.html", "<h1>v4</h1>\n");
    w.wait_for("  ✓ public/ is back", 1, WAIT);
    wait_site(
        &server,
        &site,
        "/",
        "index after public/ is back",
        |s, b| s == 200 && b.contains("<h1>v4</h1>"),
    );
    wait_site(&server, &site, "/rapid.txt", "rapid.txt deleted", |s, _| {
        s == 404
    });

    let r = w.interrupt();
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.ends_with("Stopped.\n"), "{:?}", r.stdout);
    assert!(!r.stdout.contains(".hidden"));
}

#[test]
fn rotate_key_replaces_the_deploy_key() {
    let server = Server::start();
    let p = Project::new("rotate");
    p.init(&server);
    let old = p.creds()["deployKey"].as_str().expect("key").to_string();
    let r = p.run(&["rotate-key"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let new = p.creds()["deployKey"].as_str().expect("key").to_string();
    assert_ne!(old, new);
    let put = |key: &str| {
        server
            .api(
                "PUT",
                &format!("/api/sites/{}/files?path=public%2Fk.txt", p.name),
                key,
                b"k",
            )
            .expect("put")
            .0
    };
    assert_eq!(put(&new), 200);
    assert_ne!(put(&old), 200);

    // Without any admin token.
    std::fs::write(p.path(".singlepage.credentials.json"), "{}").expect("write");
    let r = p.run(&["rotate-key"], "", &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.contains("needs the admin token"), "{r:?}");
    // A wrong one.
    let r = p.run(&["rotate-key"], "", &[("SINGLEPAGE_APP_TOKEN", "nope")]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.starts_with("error: unauthorized"), "{r:?}");
    // The right one from the environment: used, and not written to the file.
    let r = p.run(&["rotate-key"], "", &[("SINGLEPAGE_APP_TOKEN", ADMIN)]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let creds = p.creds();
    assert!(creds.get("adminToken").is_none(), "{creds}");
    assert!(creds["deployKey"].is_string(), "{creds}");
}

#[test]
fn domains_pending_flow() {
    let server = Server::start();
    let p = Project::new("dompend");
    p.init(&server);
    let site = &p.name;
    let r = p.run(&["domain", "list"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.starts_with("No custom domains"), "{r:?}");

    // Not in the test DNS map: stays pending; `add` waits ~1 min, so stop it.
    let d = "pend.e2e-cli.example";
    let add = p.spawn(&["domain", "add", d], &[]);
    add.wait_for("Waiting for DNS: ", 1, WAIT);
    let out = add.stdout();
    drop(add);
    assert!(
        out.starts_with(&format!("✓ Attached {d} to \"{site}\" (primary).\n")),
        "{out}"
    );
    assert!(
        out.contains(&format!("    {d}  CNAME  {site}.localhost ")),
        "{out}"
    );
    assert!(
        out.contains(&format!("    {d}  A      203.0.113.10\n")),
        "{out}"
    );

    let r = p.run(&["domain", "list"], "", &[]);
    assert!(
        r.stdout.contains(&format!("  {d}  [pending, primary]\n")),
        "{r:?}"
    );

    let r = p.run(&["domain", "verify", d], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.starts_with(&format!("… {d} is pending: ")),
        "{r:?}"
    );

    let r = p.run(&["domain", "primary", d], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("once the domain is active"), "{r:?}");
    let r = p.run(&["domain", "primary", "--none"], "", &[]);
    assert!(r.stdout.contains(&format!("(was {d})")), "{r:?}");
    let r = p.run(&["domain", "primary", "--none"], "", &[]);
    assert_eq!(r.stdout, format!("\"{site}\" has no primary domain.\n"));

    let r = p.run(&["domain", "remove", d], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let r = p.run(&["domain", "remove", d], "", &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.starts_with("error: server error 404"), "{r:?}");

    let r = p.run(&["domain", "add"], "", &[]);
    assert_eq!(r.code, Some(2), "{r:?}");
}

#[test]
fn domains_active_flow() {
    let server = Server::start();
    let p = Project::new("domact");
    p.init(&server);
    let (shop, two) = ("shop.e2e-cli.example", "two.e2e-cli.example");
    let r = p.run(&["domain", "add", shop], "", &[]);
    assert!(r.stdout.contains(&format!("✓ {shop} is active")), "{r:?}");
    let r = p.run(&["domain", "add", two, "--no-primary"], "", &[]);
    assert!(r.stdout.contains(&format!("✓ {two} is active")), "{r:?}");

    let list = || p.run(&["domain", "list"], "", &[]).stdout;
    let out = list();
    assert!(
        out.contains(&format!("  {shop}  [active, primary]\n  {two}  [active]\n")),
        "{out}"
    );
    let r = p.run(&["domain", "primary", two], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(list().contains(&format!("  {two}  [active, primary]\n")));
    let r = p.run(&["domain", "verify", shop], "", &[]);
    assert!(r.stdout.contains("resolves to 203.0.113.10 ✓"), "{r:?}");
    let r = p.run(&["domain", "primary", "--none"], "", &[]);
    assert!(r.stdout.contains(&format!("(was {two})")), "{r:?}");
    let r = p.run(&["domain", "remove", two], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let out = list();
    assert!(out.ends_with(&format!(":\n  {shop}  [active]\n")), "{out}");
}

#[test]
fn delete_requires_confirmation() {
    let server = Server::start();
    let p = Project::new("delete");
    p.init(&server);
    let site = p.name.clone();
    let mut cfg: serde_json::Value =
        serde_json::from_str(&p.read("singlepage.json")).expect("config");
    cfg["cron"] = serde_json::json!({ "tick": "* * * * *" });
    p.write("singlepage.json", &cfg.to_string());
    let alive = || {
        server
            .api("GET", &format!("/api/sites/{site}/domains"), ADMIN, b"")
            .map(|r| r.0)
    };

    let r = p.run(&["delete"], "not-it\n", &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.contains("confirmation didn't match"), "{r:?}");
    // No input at all (stdin closed): same.
    let r = p.run(&["delete"], "", &[]);
    assert_eq!(r.code, Some(1));
    assert_eq!(
        alive(),
        Some(200),
        "site must survive a failed confirmation"
    );

    let r = p.run(&["delete"], &format!("  {site}  \n"), &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains(&format!("✓ Deleted site \"{site}\".")),
        "{r:?}"
    );
    assert_eq!(
        p.read(".singlepage.credentials.json"),
        format!("{{\n  \"adminToken\": \"{ADMIN}\"\n}}\n")
    );
    assert_eq!(alive(), Some(404));

    // The project is unlinked from the deleted site, keeping the rest of
    // its config; init then creates a new site for it.
    let cfg: serde_json::Value = serde_json::from_str(&p.read("singlepage.json")).expect("config");
    assert!(
        cfg.get("site").is_none() && cfg.get("url").is_none(),
        "{cfg}"
    );
    assert_eq!(cfg["endpoint"], server.endpoint());
    assert_eq!(cfg["cron"], serde_json::json!({ "tick": "* * * * *" }));
    let r = p.run(&["watch"], "", &[]);
    assert_eq!(r.code, Some(1));
    assert!(r.stderr.contains("names no site"), "{r:?}");

    let r = p.run(&["init"], "\n", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("✓ Created site"), "{r:?}");
    let cfg: serde_json::Value = serde_json::from_str(&p.read("singlepage.json")).expect("config");
    assert_eq!(cfg["cron"], serde_json::json!({ "tick": "* * * * *" }));
    assert_eq!(cfg["endpoint"], server.endpoint());
    let new_site = cfg["site"].as_str().expect("site").to_string();
    assert!(p.creds()["deployKey"].is_string());
    let alive = server.api("GET", &format!("/api/sites/{new_site}/domains"), ADMIN, b"");
    assert_eq!(alive.map(|r| r.0), Some(200));

    // Deleting a site that is already gone unlinks the project too.
    let gone = server.api("DELETE", &format!("/api/sites/{new_site}"), ADMIN, b"");
    assert_eq!(gone.map(|r| r.0), Some(200));
    let r = p.run(&["delete"], &format!("{new_site}\n"), &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("already deleted?"), "{r:?}");
    let cfg: serde_json::Value = serde_json::from_str(&p.read("singlepage.json")).expect("config");
    assert!(cfg.get("site").is_none(), "{cfg}");
    assert_eq!(cfg["cron"], serde_json::json!({ "tick": "* * * * *" }));
}
