//! End-to-end: the real `singlepage` binary in a temp project against the
//! real server. These check behaviour (what reaches the server, what the
//! project holds afterwards); tests/cli.rs snapshots the exact output.

mod support;

use std::time::Duration;

use support::e2e::{ADMIN, Project, Server, http};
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

    let w = p.spawn(&["watch", "--live"], &[]);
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

/// GET a path on the site's preview with its access cookie.
fn preview_get(server: &Server, site: &str, token: &str, path: &str) -> Option<(u16, String)> {
    http(
        server.port,
        "GET",
        &format!("preview--{site}.localhost:{}", server.port),
        path,
        &[("cookie", &format!("sp_preview={token}"))],
        b"",
    )
}

#[test]
fn watch_deploys_to_the_preview_then_promote_and_rollback_move_live() {
    let server = Server::start();
    let p = Project::new("preview");
    p.init(&server);
    let site = p.name.clone();
    // A git work tree, when git is installed: releases record its commit.
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(["-c", "user.email=e2e@example.com", "-c", "user.name=e2e"])
            .args(args)
            .current_dir(p.path("."))
            .output()
            .is_ok_and(|o| o.status.success())
    };
    let has_git = git(&["init", "-q"]) && git(&["commit", "-q", "--allow-empty", "-m", "start"]);
    p.write("public/index.html", "<h1>draft</h1>\n");
    p.write(".env", "SECRET=shared\n");
    p.write(
        "server/env.js",
        "export default (req, ctx) => ctx.json({ s: ctx.env.SECRET ?? null, p: ctx.env.SINGLEPAGE_PREVIEW ?? null });\n",
    );

    let w = p.spawn(&["watch"], &[]);
    w.wait_for("Press Ctrl-C to stop.", 1, WAIT);
    let out = w.stdout();
    assert!(out.contains("to the preview of site"), "{out}");
    let url = out
        .lines()
        .find_map(|l| l.strip_prefix("Preview: "))
        .unwrap_or_else(|| panic!("no preview link: {out}"))
        .to_owned();
    assert!(
        url.starts_with(&format!(
            "http://preview--{site}.localhost:{}/?__preview=",
            server.port
        )),
        "{url}"
    );
    let token = url.split("__preview=").nth(1).expect("token").to_owned();
    poll("preview page", WAIT, || {
        preview_get(&server, &site, &token, "/")
            .filter(|(s, b)| *s == 200 && b.contains("<h1>draft</h1>"))
    });
    // .env went to the site, and the preview reads it.
    poll("preview env", WAIT, || {
        preview_get(&server, &site, &token, "/__fn/env")
            .filter(|(_, b)| b.contains(r#""s":"shared""#))
    });
    assert!(
        preview_get(&server, &site, &token, "/__fn/env")
            .is_some_and(|(_, b)| b.contains(r#""p":"1""#))
    );
    assert_eq!(
        preview_get(&server, &site, "wrong", "/").map(|r| r.0),
        Some(401)
    );
    // Live still has the starter page.
    let (_, live) = server.get(&site, "/").expect("live");
    assert!(live.contains("New site created by"), "{live}");
    let r = w.interrupt();
    assert_eq!(r.code, Some(0), "{r:?}");

    // `preview url` prints the same link.
    let r = p.run(&["preview", "url"], "", &[]);
    assert_eq!(r.stdout.trim(), url, "{r:?}");

    // Without confirmation nothing is promoted.
    let r = p.run(&["promote"], "", &[]);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(r.stderr.contains("not promoted"), "{r:?}");
    assert!(r.stdout.contains("  + server/env.js"), "{r:?}");
    assert!(r.stdout.contains("  ~ public/index.html"), "{r:?}");

    let r = p.run(&["promote", "-y", "-m", "first draft"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("✓ Released v2 to"), "{r:?}");
    let (_, live) = server.get(&site, "/").expect("live");
    assert!(live.contains("<h1>draft</h1>"), "{live}");
    let (_, env) = server.get(&site, "/__fn/env").expect("live fn");
    assert!(
        env.contains(r#""s":"shared""#) && env.contains(r#""p":null"#),
        "{env}"
    );

    let r = p.run(&["releases"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let lines: Vec<&str> = r.stdout.lines().collect();
    assert!(lines[0].starts_with("   RELEASE  WHEN"), "{r:?}");
    assert!(
        lines[1].starts_with("*  v2") && lines[1].contains("promote"),
        "{r:?}"
    );
    assert!(lines[1].ends_with("first draft"), "{r:?}");
    assert!(
        lines[2].starts_with("   v1") && lines[2].contains("baseline"),
        "{r:?}"
    );
    if has_git {
        assert!(
            lines[1].contains('+'),
            "the tree has uncommitted files: {r:?}"
        );
    }

    let r = p.run(&["diff", "1", "v2"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains("v1 → v2:") && r.stdout.contains("  + server/env.js"),
        "{r:?}"
    );

    let r = p.run(&["releases", "show", "2"], "", &[]);
    assert!(
        r.stdout.contains("v2 has 3 file(s):") && r.stdout.contains("public/index.html"),
        "{r:?}"
    );

    let r = p.run(&["rollback", "-y"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("back to v1 (baseline"), "{r:?}");
    assert!(
        r.stdout.contains("✓ Live is now v3 (restored from v1)."),
        "{r:?}"
    );
    let (_, live) = server.get(&site, "/").expect("live");
    assert!(live.contains("New site created by"), "{live}");

    let r = p.run(&["rollback", "--to", "9", "-y"], "", &[]);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(r.stderr.contains("release 9 not found"), "{r:?}");

    let r = p.run(&["preview", "delete"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert_eq!(
        preview_get(&server, &site, &token, "/").map(|r| r.0),
        Some(404)
    );
    let r = p.run(&["promote", "-y"], "", &[]);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(r.stderr.contains("no preview to promote"), "{r:?}");
}

#[test]
fn watch_runs_migrations_on_the_preview_and_promote_runs_them_on_live() {
    let server = Server::start();
    let p = Project::new("migrations");
    p.init(&server);
    let site = p.name.clone();
    p.write(
        "server/notes.js",
        "export default (req, ctx) => ctx.sql.all(\"SELECT body FROM notes\").map((r) => r.body);\n",
    );
    p.write(
        "migrations/0001_notes.sql",
        "CREATE TABLE notes (body TEXT NOT NULL);\n",
    );
    p.write(
        "migrations/0002_seed.sql",
        "INSERT INTO notes VALUES ('hello');\n",
    );

    let w = p.spawn(&["watch"], &[]);
    w.wait_for("✓ ran migrations/0002_seed.sql", 1, WAIT);
    // Printed once the first pass is done, which may be after the migrations.
    w.wait_for("Preview: ", 1, WAIT);
    let out = w.stdout();
    let first = out
        .find("✓ ran migrations/0001_notes.sql")
        .expect("0001 ran");
    assert!(
        first
            < out
                .find("✓ ran migrations/0002_seed.sql")
                .expect("0002 ran"),
        "{out}"
    );
    let url = out
        .lines()
        .find_map(|l| l.strip_prefix("Preview: "))
        .unwrap_or_else(|| panic!("no preview link: {out}"))
        .to_owned();
    let token = url.split("__preview=").nth(1).expect("token").to_owned();
    poll("preview notes", WAIT, || {
        preview_get(&server, &site, &token, "/__fn/notes").filter(|(_, b)| b == r#"["hello"]"#)
    });

    // A failing migration is reported; fixing the file runs it.
    p.write("migrations/0003_bad.sql", "INSERT INTO nope VALUES (1);\n");
    w.wait_for(
        "migrations/0003_bad.sql failed: no such table: nope",
        1,
        WAIT,
    );
    p.write(
        "migrations/0003_bad.sql",
        "INSERT INTO notes VALUES ('again');\n",
    );
    w.wait_for("✓ ran migrations/0003_bad.sql", 1, WAIT);
    // Editing one that ran is refused.
    p.write(
        "migrations/0001_notes.sql",
        "CREATE TABLE notes (body TEXT);\n",
    );
    w.wait_for("has already run and can't change", 1, WAIT);
    p.write(
        "migrations/0001_notes.sql",
        "CREATE TABLE notes (body TEXT NOT NULL);\n",
    );
    let r = w.interrupt();
    assert_eq!(r.code, Some(0), "{r:?}");

    let r = p.run(&["migrations"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains("Migrations of the preview:")
            && r.stdout.lines().filter(|l| l.ends_with(" ran")).count() == 3,
        "{r:?}"
    );

    let r = p.run(&["promote", "-y"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout
            .contains("Migrations to run on live's database first:\n  migrations/0001_notes.sql\n  migrations/0002_seed.sql\n  migrations/0003_bad.sql"),
        "{r:?}"
    );
    assert!(
        r.stdout.contains("✓ Ran migrations/0003_bad.sql on live"),
        "{r:?}"
    );
    let (_, live) = server.get(&site, "/__fn/notes").expect("live fn");
    assert_eq!(live, r#"["hello","again"]"#);
    let r = p.run(&["migrations", "--live"], "", &[]);
    assert!(r.stdout.contains("Migrations of the live site:"), "{r:?}");
    let r = p.run(&["migrate", "--live"], "", &[]);
    assert!(r.stdout.contains("Nothing to run."), "{r:?}");
}

#[test]
fn stats_shows_what_the_server_counted() {
    let server = Server::start();
    let p = Project::new("stats");
    p.init(&server);
    let site = p.name.clone();
    let key = p.creds()["deployKey"]
        .as_str()
        .expect("deploy key")
        .to_owned();
    let put = server.api(
        "PUT",
        &format!("/api/sites/{site}/files?path=server%2Fhi.js"),
        &key,
        b"export default () => 'hi';",
    );
    assert_eq!(put.map(|r| r.0), Some(200));
    for _ in 0..3 {
        assert_eq!(server.get(&site, "/").map(|r| r.0), Some(200));
    }
    assert_eq!(server.get(&site, "/__fn/hi").map(|r| r.0), Some(200));

    let r = p.run(&["stats"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let lines: Vec<&str> = r.stdout.lines().collect();
    assert_eq!(lines[0], "Last 30 days (UTC)", "{r:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  index.html") && l.ends_with(" 3")),
        "{r:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  server/hi.js") && l.contains(" 1  0 ")),
        "{r:?}"
    );

    let r = p.run(&["stats", "--json", "--days", "1"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(v["from"], v["to"]);
    assert_eq!(v["rows"].as_array().map(Vec::len), Some(2), "{v}");

    let r = p.run(&["stats", "--hourly"], "", &[("TZ", "UTC")]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let lines: Vec<&str> = r.stdout.lines().collect();
    assert_eq!(lines[0], "Last 24 hours (UTC)", "{r:?}");
    assert_eq!(lines.len(), 3 + 24, "{r:?}");
    let last: Vec<&str> = lines[lines.len() - 1].split_whitespace().collect();
    assert_eq!(last[2..], ["3", "1", "0"], "{r:?}");
}

#[test]
fn logs_shows_what_server_code_logged() {
    let server = Server::start();
    let p = Project::new("logs");
    p.init(&server);
    let site = p.name.clone();
    let key = p.creds()["deployKey"]
        .as_str()
        .expect("deploy key")
        .to_owned();

    let r = p.run(&["logs", "--live"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert_eq!(r.stdout, "", "{r:?}");
    assert!(
        r.stderr.contains("No log lines from the live site yet."),
        "{r:?}"
    );
    let r = p.run(&["logs"], "", &[]);
    assert_ne!(r.code, Some(0), "{r:?}");
    assert!(r.stderr.contains("the site has no preview yet"), "{r:?}");

    let put = server.api(
        "PUT",
        &format!("/api/sites/{site}/files?path=server%2Fsay.js"),
        &key,
        b"export default () => { console.log('one'); console.error('two\\nlines'); return 1; };",
    );
    assert_eq!(put.map(|r| r.0), Some(200));
    assert_eq!(server.get(&site, "/__fn/say").map(|r| r.0), Some(200));

    let r = p.run(&["logs", "--live"], "", &[("TZ", "UTC")]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let lines: Vec<&str> = r.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{r:?}");
    assert!(lines[0].ends_with(" log   server/say.js  one"), "{r:?}");
    assert!(lines[1].ends_with(" error server/say.js  two"), "{r:?}");
    assert_eq!(lines[2].trim_start(), "lines", "{r:?}");

    let r = p.run(&["logs", "--live", "-n", "1", "--json"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    let v: serde_json::Value = serde_json::from_str(r.stdout.trim()).expect("json");
    assert_eq!(v["message"], "two\nlines", "{v}");
    assert_eq!(v["level"], "error", "{v}");
}

#[test]
fn eval_runs_code_with_the_site_ctx() {
    let server = Server::start();
    let p = Project::new("eval");
    p.init(&server);

    let r = p.run(
        &[
            "eval",
            "--live",
            "console.log('hi'); ctx.kv.set('n', 2); return { n: ctx.kv.get('n'), user: ctx.user };",
        ],
        "",
        &[],
    );
    assert_eq!(r.code, Some(0), "{r:?}");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(v, serde_json::json!({ "n": 2, "user": null }), "{r:?}");
    assert!(r.stderr.contains("[log] hi"), "{r:?}");

    // From stdin, and from a file.
    let r = p.run(&["eval", "--live"], "return ctx.kv.get('n') * 10;", &[]);
    assert_eq!((r.code, r.stdout.trim()), (Some(0), "20"), "{r:?}");
    std::fs::write(p.dir.join("snippet.js"), "return 'from a file';").expect("write");
    let r = p.run(&["eval", "--live", "--file", "snippet.js"], "", &[]);
    assert_eq!(
        (r.code, r.stdout.trim()),
        (Some(0), "\"from a file\""),
        "{r:?}"
    );

    // A thrown error fails the command with its message.
    let r = p.run(&["eval", "--live", "throw new Error('nope')"], "", &[]);
    assert_ne!(r.code, Some(0), "{r:?}");
    assert!(r.stderr.contains("nope"), "{r:?}");
    let r = p.run(
        &["eval", "--live", "--json", "throw new Error('nope')"],
        "",
        &[],
    );
    assert_ne!(r.code, Some(0), "{r:?}");
    let v: serde_json::Value = serde_json::from_str(r.stdout.trim()).expect("json");
    assert_eq!(v["error"], "nope", "{v}");

    // The preview is the default, and there is none yet.
    let r = p.run(&["eval", "return 1"], "", &[]);
    assert_ne!(r.code, Some(0), "{r:?}");
    assert!(r.stderr.contains("the site has no preview yet"), "{r:?}");
}

#[test]
fn init_private_makes_a_private_site_and_going_public_always_asks() {
    let server = Server::start();
    let p = Project::new("private");
    let admin = [("SINGLEPAGE_APP_TOKEN", ADMIN)];
    let r = p.run(
        &["init", "--private", "--endpoint", &server.endpoint()],
        "",
        &admin,
    );
    assert_eq!(r.code, Some(0), "{r:?}");
    let link_prefix = format!("http://{}.localhost:{}/?__access=", p.name, server.port);
    assert!(
        r.stdout.contains("Private: only people with the link"),
        "{r:?}"
    );
    assert!(r.stdout.contains(&format!("Link: {link_prefix}")), "{r:?}");
    let cfg: serde_json::Value = serde_json::from_str(&p.read("singlepage.json")).expect("config");
    assert_eq!(cfg["access"], "link");
    assert_eq!(server.get(&p.name, "/").map(|r| r.0), Some(401));

    // A second --private on the same project explains how instead.
    let r = p.run(&["init", "--private"], "", &admin);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(r.stderr.contains("already has a site"), "{r:?}");

    let r = p.run(&["access"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.contains("is private (link only)"), "{r:?}");
    assert!(r.stdout.contains(&format!("Link: {link_prefix}")), "{r:?}");
    let r = p.run(&["access", "link", "--rotate"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(r.stdout.trim().starts_with(&link_prefix), "{r:?}");

    // Going public through promote asks even with -y.
    let key = p.creds()["deployKey"].as_str().expect("key").to_owned();
    let preview_config = |access: &str| {
        let path = format!(
            "/api/sites/{}/files?path=singlepage.json&slot=preview",
            p.name
        );
        let body = format!(r#"{{"access":"{access}"}}"#);
        assert_eq!(
            server.api("PUT", &path, &key, body.as_bytes()).map(|r| r.0),
            Some(200)
        );
    };
    let index = format!(
        "/api/sites/{}/files?path=public/index.html&slot=preview",
        p.name
    );
    assert_eq!(
        server.api("PUT", &index, &key, b"<p>hi</p>").map(|r| r.0),
        Some(200)
    );
    preview_config("public");
    let r = p.run(&["promote", "-y"], "", &[]);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(
        r.stdout
            .contains("Access: private (link only) → PUBLIC: anyone with the URL can open it"),
        "{r:?}"
    );
    assert!(r.stdout.contains("asks even with -y"), "{r:?}");
    assert_eq!(server.get(&p.name, "/").map(|r| r.0), Some(401));
    let r = p.run(&["promote", "-y"], "y\n", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert_eq!(server.get(&p.name, "/").map(|r| r.0), Some(200));
    // The local file still says private.
    let r = p.run(&["access"], "", &[]);
    assert!(r.stdout.contains("is public"), "{r:?}");
    assert!(r.stdout.contains("here says private (link only)"), "{r:?}");

    // Going private needs no extra question, and prints the link.
    preview_config("link");
    let r = p.run(&["promote", "-y"], "", &[]);
    assert_eq!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains("Access: public → private (link only)"),
        "{r:?}"
    );
    assert!(
        r.stdout
            .contains(&format!("Live is now private. Link: {link_prefix}")),
        "{r:?}"
    );
    assert_eq!(server.get(&p.name, "/").map(|r| r.0), Some(401));

    // Rolling back to public asks too.
    let r = p.run(&["rollback", "-y"], "", &[]);
    assert_eq!(r.code, Some(1), "{r:?}");
    assert!(r.stderr.contains("not rolled back"), "{r:?}");
}

#[test]
fn files_put_ls_get_public_rm_sync_and_usage() {
    let server = Server::start();
    let p = Project::new("files");
    p.init(&server);
    let site = p.name.clone();
    let run = |args: &[&str], stdin: &str| {
        let r = p.run(args, stdin, &[("TZ", "UTC")]);
        assert_eq!(r.code, Some(0), "{args:?}: {r:?}");
        r
    };

    // The preview is the default, and the files commands never create it.
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(p.path("big.bin"), &big).expect("write");
    p.write("hello.txt", "hello");
    let r = p.run(&["files", "put", "big.bin", "media/"], "", &[]);
    assert_ne!(r.code, Some(0), "{r:?}");
    assert!(
        r.stderr
            .contains("the site has no preview yet: create it with `singlepage watch`"),
        "{r:?}"
    );
    let key = p.creds()["deployKey"]
        .as_str()
        .expect("deploy key")
        .to_owned();
    let made = server.api(
        "PUT",
        &format!("/api/sites/{site}/files?path=public%2Findex.html&slot=preview"),
        &key,
        b"<p>preview</p>",
    );
    assert_eq!(made.map(|r| r.0), Some(200));
    let r = run(&["files", "put", "big.bin", "media/"], "");
    assert!(
        r.stdout
            .contains("Uploaded media/big.bin (2.9 MiB) to the preview."),
        "{r:?}"
    );
    let r = run(
        &[
            "files",
            "put",
            "hello.txt",
            "notes/a b.txt",
            "--live",
            "--public",
        ],
        "",
    );
    assert!(r.stdout.contains("to the live, public"), "{r:?}");
    assert_eq!(
        server.get(&site, "/__files/notes/a%20b.txt"),
        Some((200, "hello".to_owned()))
    );

    // ls: one level by default, everything with -r, JSON.
    let r = run(&["files", "ls", "--live"], "");
    assert_eq!(r.stdout.trim(), "notes/", "{r:?}");
    let r = run(&["files", "ls", "-r", "--live"], "");
    let line = r.stdout.trim();
    assert!(
        line.starts_with("5 B  ") && line.contains("public") && line.ends_with("notes/a b.txt"),
        "{r:?}"
    );
    let r = run(&["files", "ls", "media/", "--json"], "");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(v["objects"][0]["key"], "media/big.bin", "{v}");
    assert_eq!(v["objects"][0]["size"], 3_000_000, "{v}");

    // get: to the key's last segment, to a path, to stdout.
    std::fs::remove_file(p.path("big.bin")).expect("rm");
    run(&["files", "get", "media/big.bin"], "");
    assert_eq!(std::fs::read(p.path("big.bin")).expect("read"), big);
    let r = p.run(
        &["files", "get", "notes/a b.txt", "out/copy.txt", "--live"],
        "",
        &[],
    );
    // out/ doesn't exist: an error, and no temp file left behind.
    assert_ne!(r.code, Some(0), "{r:?}");
    std::fs::create_dir(p.path("out")).expect("mkdir");
    run(
        &["files", "get", "notes/a b.txt", "out/copy.txt", "--live"],
        "",
    );
    assert_eq!(p.read("out/copy.txt"), "hello");
    assert_eq!(std::fs::read_dir(p.path("out")).expect("dir").count(), 1);
    let r = run(&["files", "get", "notes/a b.txt", "-", "--live"], "");
    assert_eq!(r.stdout, "hello");
    let r = p.run(&["files", "get", "nope"], "", &[]);
    assert_ne!(r.code, Some(0));
    assert!(r.stderr.contains("no such object: nope"), "{r:?}");

    // public / --off.
    let r = run(&["files", "public", "notes/a b.txt", "--off", "--live"], "");
    assert!(r.stdout.contains("is private"), "{r:?}");
    assert_eq!(
        server.get(&site, "/__files/notes/a%20b.txt").map(|r| r.0),
        Some(404)
    );

    // usage.
    let r = run(&["files", "usage", "--json"], "");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(
        (v["bytes"].as_u64(), v["objects"].as_u64()),
        (Some(3_000_000), Some(1)),
        "{v}"
    );

    // sync: new and changed files go up; unchanged ones don't; dotfiles skip.
    p.write("assets/a.txt", "a");
    p.write("assets/sub/b.txt", "b");
    p.write("assets/.hidden", "h");
    let r = run(&["files", "sync", "assets", "site", "--dry-run"], "");
    assert!(
        r.stdout.contains("Dry run: 2 to upload, 0 unchanged."),
        "{r:?}"
    );
    let r = run(&["files", "sync", "assets", "site"], "");
    assert!(r.stdout.contains("2 uploaded, 0 unchanged."), "{r:?}");
    assert!(r.stderr.contains("Skipped .hidden"), "{r:?}");
    let r = run(&["files", "sync", "assets", "site"], "");
    assert!(
        r.stdout.contains("0 uploaded, 2 unchanged."),
        "a second sync is a no-op: {r:?}"
    );
    // Same size, different bytes: the hash decides.
    p.write("assets/a.txt", "z");
    std::fs::remove_file(p.path("assets/sub/b.txt")).expect("rm");
    let r = run(&["files", "sync", "assets", "site/"], "");
    assert!(r.stdout.contains("1 uploaded, 0 unchanged."), "{r:?}");
    let r = run(&["files", "get", "site/a.txt", "-"], "");
    assert_eq!(r.stdout, "z");
    // --delete asks; "n" keeps, -y deletes on the preview.
    let r = run(&["files", "sync", "assets", "site", "--delete"], "n\n");
    assert!(
        r.stdout.contains("site/sub/b.txt") && r.stdout.contains("Nothing deleted."),
        "{r:?}"
    );
    let r = run(&["files", "sync", "assets", "site", "--delete", "-y"], "");
    assert!(
        r.stdout.contains("0 uploaded, 1 unchanged, 1 deleted."),
        "{r:?}"
    );

    // --public: uploads, and unchanged private files, become public.
    let r = run(
        &["files", "sync", "assets", "site", "--public", "--dry-run"],
        "",
    );
    assert!(r.stdout.contains("would make site/a.txt public"), "{r:?}");
    let r = run(&["files", "sync", "assets", "site", "--public"], "");
    assert!(r.stdout.contains("Made site/a.txt public."), "{r:?}");
    let r = run(&["files", "ls", "-r", "site/", "--json"], "");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(v["objects"][0]["public"], true, "{v}");
    // Without it, a re-upload keeps the flag (and, with no type sent, the type).
    run(
        &[
            "files",
            "put",
            "hello.txt",
            "site/a.txt",
            "--content-type",
            "text/x-note",
        ],
        "",
    );
    let r = run(&["files", "ls", "-r", "site/", "--json"], "");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(
        (&v["objects"][0]["public"], &v["objects"][0]["contentType"]),
        (&serde_json::json!(true), &serde_json::json!("text/x-note")),
        "{v}"
    );
    p.write("assets/a.txt", "q");
    run(&["files", "sync", "assets", "site"], "");
    let r = run(&["files", "ls", "-r", "site/", "--json"], "");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).expect("json");
    assert_eq!(
        (&v["objects"][0]["public"], &v["objects"][0]["contentType"]),
        (&serde_json::json!(true), &serde_json::json!("text/x-note")),
        "{v}"
    );

    // On live, --delete asks even with -y.
    run(&["files", "sync", "assets", "site", "--live"], "");
    run(
        &["files", "put", "hello.txt", "site/extra.txt", "--live"],
        "",
    );
    let r = run(
        &[
            "files", "sync", "assets", "site", "--live", "--delete", "-y",
        ],
        "",
    );
    assert!(
        r.stdout.contains("asks even with -y") && r.stdout.contains("Nothing deleted."),
        "{r:?}"
    );
    let r = run(
        &[
            "files", "sync", "assets", "site", "--live", "--delete", "-y",
        ],
        "y\n",
    );
    assert!(r.stdout.contains("1 deleted"), "{r:?}");

    // rm: by key, and by prefix after asking.
    let r = run(&["files", "rm", "media/big.bin", "nope"], "");
    assert!(r.stdout.contains("Deleted media/big.bin."), "{r:?}");
    assert!(r.stderr.contains("No such object: nope"), "{r:?}");
    let r = p.run(&["files", "rm", "-r", "site/"], "", &[]);
    assert_ne!(r.code, Some(0), "{r:?}");
    assert!(
        r.stdout.contains("Delete 1 object") || r.stderr.contains("cancelled"),
        "{r:?}"
    );
    run(&["files", "rm", "-r", "site/", "-y"], "");
    let r = run(&["files", "ls", "-r"], "");
    assert!(r.stdout.is_empty(), "{r:?}");
}
