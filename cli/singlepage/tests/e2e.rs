//! End-to-end: the real `singlepage` binary in a temp project against a real
//! server, for each server in SINGLEPAGE_E2E_SERVERS (default both). With
//! SINGLEPAGE_E2E_CLI=bun the same scenarios drive `bun src/cli.ts` instead,
//! which checks the scenarios themselves.

mod support;

use std::time::Duration;

use support::e2e::{ADMIN, Project, Server, Target, bun_cli, targets};
use support::poll;

const WAIT: Duration = Duration::from_secs(20);

fn each_server(f: impl Fn(&Server)) {
    for target in targets() {
        let server = Server::start(target);
        eprintln!("-- {target:?} server on {}", server.port);
        f(&server);
    }
}

/// Poll a site path until `pred(status, body)` holds.
fn wait_site(
    server: &Server,
    site: &str,
    path: &str,
    what: &str,
    pred: impl Fn(u16, &str) -> bool,
) -> String {
    poll(
        &format!("{what} ({path} on {:?})", server.target),
        WAIT,
        || {
            server
                .get(site, path)
                .filter(|(s, b)| pred(*s, b))
                .map(|(_, b)| b)
        },
    )
}

#[test]
fn init_writes_files_and_creates_a_reachable_site() {
    each_server(|server| {
        let p = Project::new("init");
        let r = p.init(server);
        assert!(
            r.stdout.contains(&format!("✓ Created site \"{}\"", p.name)),
            "{r:?}"
        );
        assert!(
            r.stdout
                .starts_with("Single Page API endpoint [http://localhost]: \n✓ Created site")
        );

        let cfg: serde_json::Value =
            serde_json::from_str(&p.read("singlepage.json")).expect("config");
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
        if !bun_cli() {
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
        assert!(
            r.stdout
                .starts_with(&format!("✓ Regenerated agent guide for \"{}\"", p.name))
        );

        // A second init in the same directory creates ANOTHER site (the server
        // de-duplicates the name) and repoints the config at it; the endpoint
        // prompt defaults to the saved one, and the credentials file's admin
        // token wins over a wrong one in the environment.
        let r = p.run(&["init"], "\n", &[("SINGLEPAGE_APP_TOKEN", "wrong")]);
        assert_eq!(r.code, Some(0), "{r:?}");
        assert!(
            r.stdout.starts_with(&format!(
                "Single Page API endpoint [{}]: ",
                server.endpoint()
            )),
            "{r:?}"
        );
        let cfg: serde_json::Value =
            serde_json::from_str(&p.read("singlepage.json")).expect("config");
        assert_eq!(cfg["site"], format!("{}-1", p.name));
    });
}

#[test]
fn watch_syncs_files_code_and_reports_build_errors() {
    each_server(|server| {
        let p = Project::new("watch");
        p.init(server);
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
        w.wait_for("Ctrl-C to stop.", 1, WAIT);
        let out = w.stdout();
        // singlepage.json, .env, public/index.html
        assert!(
            out.contains(&format!(
                "Uploading 3 file(s) to {} (site \"{site}\")...",
                server.endpoint()
            )),
            "{out}"
        );
        assert!(
            out.contains("  ↑ server/hi.js (bundled from server/hi.ts)"),
            "{out}"
        );
        assert!(out.contains(
            "\nWatching public/, server/, cron/ and singlepage.json, .env — Ctrl-C to stop."
        ));

        wait_site(server, &site, "/", "initial index", |s, b| {
            s == 200 && b.contains("<h1>v1</h1>")
        });
        assert_ne!(server.get(&site, "/.hidden").map(|r| r.0), Some(200));
        wait_site(server, &site, "/__fn/hi", "initial fn", |s, b| {
            s == 200 && b.contains("hello ada")
        });

        // Edit, new file (in a new directory), delete.
        p.write("public/index.html", "<h1>v2</h1>\n");
        wait_site(server, &site, "/", "edited index", |s, b| {
            s == 200 && b.contains("<h1>v2</h1>")
        });
        p.write("public/new/dir/n.txt", "new file");
        wait_site(server, &site, "/new/dir/n.txt", "new file", |s, b| {
            s == 200 && b == "new file"
        });
        std::fs::remove_file(p.path("public/new/dir/n.txt")).expect("rm");
        wait_site(server, &site, "/new/dir/n.txt", "deleted file", |s, _| {
            s == 404
        });
        w.wait_for("  ✗ public/new/dir/n.txt (deleted)", 1, WAIT);

        // Rapid successive saves: the last write wins.
        for i in 0..10 {
            p.write("public/rapid.txt", &format!("save {i}"));
        }
        wait_site(server, &site, "/rapid.txt", "last rapid save", |s, b| {
            s == 200 && b == "save 9"
        });

        // A whole directory created and then removed.
        p.write("public/tree/a/1.txt", "1");
        p.write("public/tree/b/2.txt", "2");
        wait_site(server, &site, "/tree/b/2.txt", "new tree", |s, b| {
            s == 200 && b == "2"
        });
        std::fs::remove_dir_all(p.path("public/tree")).expect("rm -r");
        wait_site(server, &site, "/tree/a/1.txt", "removed tree", |s, _| {
            s == 404
        });
        wait_site(server, &site, "/tree/b/2.txt", "removed tree", |s, _| {
            s == 404
        });

        // Atomic-rename save, as editors do.
        p.write("public/.index.html.tmp", "<h1>v3</h1>\n");
        std::fs::rename(
            p.path("public/.index.html.tmp"),
            p.path("public/index.html"),
        )
        .expect("rename");
        wait_site(server, &site, "/", "renamed-over index", |s, b| {
            s == 200 && b.contains("<h1>v3</h1>")
        });

        // A shared module changes: the entry importing it is rebuilt.
        p.write(
            "shared/greet.ts",
            "export const greet = (n: string): string => `hey ${n}`;\n",
        );
        wait_site(server, &site, "/__fn/hi", "rebuilt fn", |s, b| {
            s == 200 && b.contains("hey ada")
        });

        // A build error is reported and the last good bundle stays live.
        p.write(
            "server/hi.ts",
            "export default (req, ctx) => ctx.json({ msg: \n",
        );
        w.wait_for(
            "  ✗ build server/hi.ts — keeping the last good version on the server:",
            1,
            WAIT,
        );
        let (s, b) = server.get(&site, "/__fn/hi").expect("fn");
        assert!(s == 200 && b.contains("hey ada"), "{s} {b}");
        p.write(
            "server/hi.ts",
            "export default (req: unknown, ctx: any) => ctx.json({ msg: \"fixed\" });\n",
        );
        w.wait_for("  ✓ build server/hi.ts fixed", 1, WAIT);
        wait_site(server, &site, "/__fn/hi", "fixed fn", |s, b| {
            s == 200 && b.contains("fixed")
        });

        // The .env guard.
        p.write(".env", "OK=1\nSINGLEPAGE_APP_TOKEN=leak\n");
        w.wait_for("  ✗ refusing to sync .env — it defines operator vars that would leak to the site:\n      SINGLEPAGE_APP_TOKEN\n", 1, WAIT);

        // Deleting the entry removes its bundle.
        std::fs::remove_file(p.path("server/hi.ts")).expect("rm");
        wait_site(server, &site, "/__fn/hi", "removed fn", |s, _| s == 404);
        w.wait_for("  ✗ server/hi.js (deleted)", 1, WAIT);

        let r = w.interrupt();
        assert_eq!(r.code, Some(0), "{r:?}");
        assert!(r.stdout.ends_with("\nStopping watch.\n"), "{:?}", r.stdout);
        assert!(!r.stdout.contains(".hidden"));
    });
}

#[test]
fn rotate_key_replaces_the_deploy_key() {
    each_server(|server| {
        let p = Project::new("rotate");
        p.init(server);
        let old = p.creds()["deployKey"].as_str().expect("key").to_string();
        let r = p.run(&["rotate-key"], "", &[]);
        assert_eq!(r.code, Some(0), "{r:?}");
        assert_eq!(
            r.stdout,
            format!(
                "\n✓ Rotated deploy key for \"{}\".\n  Saved to ./.singlepage.credentials.json. The previous key no longer works.\n",
                p.name
            )
        );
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
        assert_eq!(
            r.stderr,
            "An admin token is required to rotate a deploy key. Set SINGLEPAGE_APP_TOKEN and retry.\n"
        );
        // The env token, and a wrong one.
        let r = p.run(&["rotate-key"], "", &[("SINGLEPAGE_APP_TOKEN", "nope")]);
        assert_eq!(r.code, Some(1));
        assert_eq!(
            r.stderr,
            "Unauthorized — the admin token (SINGLEPAGE_APP_TOKEN) doesn't match the server.\n"
        );
    });
}

#[test]
fn domains_pending_flow() {
    each_server(|server| {
        let p = Project::new("dompend");
        p.init(server);
        let site = &p.name;
        let r = p.run(&["domain", "list"], "", &[]);
        assert_eq!(
            r.stdout,
            format!(
                "No custom domains for \"{site}\". Add one with `singlepage domain add <domain>`.\n"
            )
        );

        // Not in the test DNS map: stays pending; `add` waits ~1 min, so stop it.
        let d = "pend.e2e-cli.example";
        let add = p.spawn(&["domain", "add", d], &[]);
        add.wait_for("Waiting for DNS (", 1, WAIT);
        let out = add.stdout();
        drop(add);
        assert!(out.starts_with(&format!("✓ Attached {d} to \"{site}\" (primary).\n\n  Point {d} at the server with ONE of:\n    {d}  CNAME  {site}.localhost     (subdomains")), "{out}");
        assert!(
            out.contains(&format!("    {d}  A     203.0.113.10\n")),
            "{out}"
        );

        let r = p.run(&["domain", "list"], "", &[]);
        assert!(
            r.stdout.starts_with(&format!(
                "Custom domains for \"{site}\":\n  {d}  [pending, primary]\n"
            )),
            "{r:?}"
        );

        let r = p.run(&["domain", "verify", d], "", &[]);
        assert_eq!(r.code, Some(0), "{r:?}");
        assert!(
            r.stdout.starts_with(&format!("… {d} is pending: ")),
            "{r:?}"
        );
        assert!(
            r.stdout.contains(&format!("\n\n  Point {d} at the server")),
            "{r:?}"
        );

        let r = p.run(&["domain", "primary", d], "", &[]);
        assert_eq!(
            r.stdout,
            format!(
                "✓ {d} is now the primary domain for \"{site}\".\n  It takes effect (redirects) once the domain is active.\n"
            )
        );
        let r = p.run(&["domain", "primary", "--none"], "", &[]);
        assert_eq!(
            r.stdout,
            format!("✓ Cleared primary domain (was {d}). No host redirects now.\n")
        );
        let r = p.run(&["domain", "primary", "--none"], "", &[]);
        assert_eq!(r.stdout, format!("\"{site}\" has no primary domain.\n"));

        let r = p.run(&["domain", "remove", d], "", &[]);
        assert_eq!(
            r.stdout,
            format!("✓ Removed {d} from \"{site}\". Remember to delete its DNS record.\n")
        );
        let r = p.run(&["domain", "remove", d], "", &[]);
        assert_eq!(r.code, Some(1));
        assert!(r.stderr.starts_with("✗ "), "{r:?}");

        let r = p.run(&["domain", "add"], "", &[]);
        assert_eq!(r.code, Some(1));
        assert!(r.stderr.starts_with("Usage:\n  singlepage domain list\n"));
    });
}

#[test]
fn domains_active_flow() {
    each_server(|server| {
        if server.target == Target::Bun {
            eprintln!(
                "skip: the Bun server has no SINGLEPAGE_UNSAFE_TEST_DNS, so a domain can't activate offline"
            );
            return;
        }
        let p = Project::new("domact");
        p.init(server);
        let site = &p.name;
        let (shop, two) = ("shop.e2e-cli.example", "two.e2e-cli.example");
        let r = p.run(&["domain", "add", shop], "", &[]);
        assert_eq!(
            r.stdout,
            format!(
                "✓ Attached {shop} to \"{site}\" (primary).\n✓ {shop} is active — https://{shop}/\n  (The first visit takes a moment while the TLS certificate is issued.)\n"
            ),
            "{r:?}"
        );
        let r = p.run(&["domain", "add", two, "--no-primary"], "", &[]);
        assert!(
            r.stdout.starts_with(&format!(
                "✓ Attached {two} to \"{site}\".\n✓ {two} is active"
            )),
            "{r:?}"
        );

        let r = p.run(&["domain", "list"], "", &[]);
        assert_eq!(
            r.stdout,
            format!(
                "Custom domains for \"{site}\":\n  {shop}  [active, primary]\n  {two}  [active]\n"
            )
        );
        let r = p.run(&["domain", "primary", two], "", &[]);
        assert_eq!(
            r.stdout,
            format!("✓ {two} is now the primary domain for \"{site}\".\n")
        );
        let r = p.run(&["domain", "verify", shop], "", &[]);
        assert_eq!(
            r.stdout,
            format!("✓ {shop} is active (resolves to 203.0.113.10 ✓)\n")
        );
        let r = p.run(&["domain", "primary", "--none"], "", &[]);
        assert_eq!(
            r.stdout,
            format!("✓ Cleared primary domain (was {two}). No host redirects now.\n")
        );
        let r = p.run(&["domain", "remove", two], "", &[]);
        assert_eq!(r.code, Some(0), "{r:?}");
        let r = p.run(&["domain", "list"], "", &[]);
        assert_eq!(
            r.stdout,
            format!("Custom domains for \"{site}\":\n  {shop}  [active]\n")
        );
    });
}

#[test]
fn delete_requires_confirmation() {
    each_server(|server| {
        let p = Project::new("delete");
        p.init(server);
        let site = p.name.clone();
        let warning = format!(
            "This permanently deletes \"{site}\" on {} — deployed files, KV data, logs, and cron schedules. Local files are untouched.\nType the site name to confirm: ",
            server.endpoint()
        );

        let r = p.run(&["delete"], "not-it\n", &[]);
        assert_eq!(r.code, Some(1));
        assert_eq!(r.stdout, warning);
        assert_eq!(r.stderr, "Confirmation didn't match. Aborting.\n");
        // No input at all (stdin closed): same.
        let r = p.run(&["delete"], "", &[]);
        assert_eq!(r.code, Some(1));
        let alive = server.api("POST", &format!("/api/sites/{site}/deploy-key"), ADMIN, b"");
        assert_eq!(
            alive.map(|r| r.0),
            Some(200),
            "site must survive a failed confirmation"
        );
        // That rotated the key; get a fresh one into the creds for the checks below.
        assert_eq!(p.run(&["rotate-key"], "", &[]).code, Some(0));

        let r = p.run(&["delete"], &format!("  {site}  \n"), &[]);
        assert_eq!(r.code, Some(0), "{r:?}");
        assert_eq!(
            r.stdout,
            format!(
                "{warning}\n✓ Deleted site \"{site}\".\n  Run `singlepage init` to create a fresh site from this directory.\n"
            )
        );
        assert_eq!(
            p.read(".singlepage.credentials.json"),
            format!("{{\n  \"adminToken\": \"{ADMIN}\"\n}}\n")
        );
        let gone = server.api("POST", &format!("/api/sites/{site}/deploy-key"), ADMIN, b"");
        assert_eq!(gone.map(|r| r.0), Some(404));

        let r = p.run(&["delete"], &format!("{site}\n"), &[]);
        assert_eq!(r.code, Some(1));
        assert_eq!(
            r.stderr,
            format!("Site \"{site}\" doesn't exist on the server (already deleted?).\n")
        );
    });
}
