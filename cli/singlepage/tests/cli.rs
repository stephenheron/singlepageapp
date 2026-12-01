//! Snapshot tests of the CLI against a recording stub of the management API.
//! Each test runs the real binary in a fresh temp project and snapshots a
//! transcript: exit code, stdout, stderr, the requests the stub received and
//! the project's files afterwards. Review changes with `cargo insta review`
//! (or `INSTA_UPDATE=always` and `git diff`).

mod support;

use std::fmt::Write as _;
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::stub::{Stub, StubRoute as Route};

/// One CLI invocation in a fresh project. `PORT` in `stdin`, `env` and file
/// contents is replaced with the stub's port, and back in the transcript.
struct Scenario {
    dir: &'static str,
    args: Vec<&'static str>,
    stdin: &'static str,
    env: Vec<(&'static str, &'static str)>,
    files: Vec<(&'static str, &'static str)>,
    routes: Vec<Route>,
    /// Long-running (`watch`): wait for this text, then send Ctrl-C.
    interrupt_after: Option<&'static str>,
}

fn cli(args: &[&'static str]) -> Scenario {
    Scenario {
        dir: "proj",
        args: args.to_vec(),
        stdin: "",
        env: Vec::new(),
        files: Vec::new(),
        routes: Vec::new(),
        interrupt_after: None,
    }
}

impl Scenario {
    fn dir(mut self, dir: &'static str) -> Self {
        self.dir = dir;
        self
    }
    fn stdin(mut self, stdin: &'static str) -> Self {
        self.stdin = stdin;
        self
    }
    fn env(mut self, k: &'static str, v: &'static str) -> Self {
        self.env.push((k, v));
        self
    }
    fn file(mut self, rel: &'static str, text: &'static str) -> Self {
        self.files.push((rel, text));
        self
    }
    /// A `singlepage.json` for site `site` on the stub.
    fn config(self, site: &'static str) -> Self {
        let text = Box::leak(
            json!({ "endpoint": "http://localhost:PORT", "site": site })
                .to_string()
                .into_boxed_str(),
        );
        self.file("singlepage.json", text)
    }
    fn admin(self) -> Self {
        self.env("SINGLEPAGE_APP_TOKEN", "admin-tok")
    }
    fn route(mut self, r: Route) -> Self {
        self.routes.push(r);
        self
    }
    fn interrupt_after(mut self, needle: &'static str) -> Self {
        self.interrupt_after = Some(needle);
        self
    }

    fn run(self) -> String {
        let stub = Stub::start();
        let port = stub.port().to_string();
        let denorm = |t: &str| t.replace("PORT", &port);
        let norm = |t: &str| normalize(&t.replace(&format!(":{port}"), ":PORT"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join(self.dir);
        std::fs::create_dir_all(&project).expect("mkdir");
        for (rel, text) in &self.files {
            let p = project.join(rel);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, denorm(text)).expect("write");
        }
        stub.reset(self.routes);

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_singlepage"));
        cmd.args(&self.args)
            .current_dir(&project)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", tmp.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &self.env {
            cmd.env(k, denorm(v));
        }
        let mut child = cmd.spawn().expect("spawn singlepage");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(denorm(self.stdin).as_bytes())
            .expect("stdin");
        drop(stdin);

        let mut stdout = String::new();
        if let Some(needle) = self.interrupt_after {
            let mut out = std::io::BufReader::new(child.stdout.take().expect("stdout"));
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let mut line = String::new();
                let n = out.read_line(&mut line).expect("read stdout");
                stdout.push_str(&line);
                if n == 0 || stdout.contains(needle) {
                    break;
                }
                assert!(Instant::now() < deadline, "never saw {needle:?}: {stdout}");
            }
            support::sigint(child.id());
            std::io::Read::read_to_string(&mut out, &mut stdout).expect("read stdout");
        }
        let output = child.wait_with_output().expect("wait");
        stdout.push_str(&String::from_utf8_lossy(&output.stdout));
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        // Concurrent output (uploads) has no fixed order.
        let sorted = self.interrupt_after.is_some();

        let mut t = String::new();
        let _ = writeln!(t, "$ singlepage {}", shell_words(&self.args));
        if !self.stdin.is_empty() {
            let _ = writeln!(t, "stdin: {:?}", self.stdin);
        }
        match output.status.code() {
            Some(code) => writeln!(t, "exit: {code}"),
            None => writeln!(t, "exit: killed by a signal"),
        }
        .expect("write");
        section(&mut t, "stdout", &norm(&stdout), sorted);
        section(&mut t, "stderr", &norm(&stderr), sorted);

        let mut requests: Vec<String> = stub
            .take()
            .into_iter()
            .map(|r| {
                let mut s = format!("{} {}", r.method, norm(&r.path));
                if let Some(a) = r.header("authorization") {
                    let _ = write!(s, "\n  authorization: {a}");
                }
                if let Some(ct) = r.header("content-type") {
                    let _ = write!(s, "\n  content-type: {ct}");
                }
                let body = String::from_utf8_lossy(&r.body);
                // Bundles: just the banner line (the bundler crate tests the rest).
                let body = match body.strip_prefix("// Bundled by singlepage from ") {
                    Some(rest) => format!("<bundle of {}>", rest.lines().next().unwrap_or("")),
                    None => format!("{:?}", norm(&body)),
                };
                if !r.body.is_empty() {
                    let _ = write!(s, "\n  body: {body}");
                }
                s
            })
            .collect();
        if sorted {
            // Retries repeat requests a timing-dependent number of times.
            requests.sort();
            requests.dedup();
            t.push_str("requests (sorted, repeats collapsed):\n");
        } else {
            t.push_str("requests:\n");
        }
        for r in &requests {
            let _ = writeln!(t, "  {}", r.replace('\n', "\n  "));
        }

        t.push_str("files:\n");
        let mut files = Vec::new();
        list_files(&project, "", &mut files);
        for (rel, text) in files {
            let _ = writeln!(t, "  {rel}:");
            for line in summarize(&rel, &norm(&text)).lines() {
                let _ = writeln!(t, "    | {line}");
            }
        }
        t
    }
}

/// OS error numbers differ between platforms.
fn normalize(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("(os error ") {
        let (head, tail) = rest.split_at(i + "(os error ".len());
        out.push_str(head);
        out.push('N');
        rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

fn shell_words(args: &[&str]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.contains(' ') {
                format!("{a:?}")
            } else {
                a.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn section(t: &mut String, name: &str, text: &str, sorted: bool) {
    if text.is_empty() {
        let _ = writeln!(t, "{name}: (empty)");
        return;
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    } else {
        lines.push("<no trailing newline>");
    }
    if sorted {
        lines.sort();
        let _ = writeln!(t, "{name} (lines sorted):");
    } else {
        let _ = writeln!(t, "{name}:");
    }
    for l in lines {
        let _ = writeln!(t, "  | {l}");
    }
}

/// The agent guide is long and tested in docs.rs: keep only its header line.
fn summarize(rel: &str, text: &str) -> String {
    const BEGIN: &str = "<!-- BEGIN singlepage";
    const END: &str = "<!-- END singlepage -->";
    let header = |body: &str| {
        let Some(i) = body.find("You are working on the site") else {
            return "<no header>".to_string();
        };
        let rest = &body[i..];
        let end = rest.find("`.").map_or(rest.len(), |e| e + 2);
        rest[..end].replace('\n', " ")
    };
    if rel.ends_with("SKILL.md") {
        let frontmatter = text.starts_with("---\nname: singlepage\n");
        return format!("<skill, frontmatter: {frontmatter}> {}", header(text));
    }
    if rel == "AGENTS.md"
        && let (Some(b), Some(e)) = (text.find(BEGIN), text.find(END))
        && e > b
    {
        let line_end = text[b..].find('\n').map_or(text.len(), |n| b + n);
        return format!(
            "{}\n<agent guide: {}>\n{}",
            &text[..line_end],
            header(&text[line_end..e]),
            &text[e..]
        );
    }
    if text.is_empty() {
        return "<empty>".into();
    }
    text.to_string()
}

fn list_files(root: &Path, rel: &str, out: &mut Vec<(String, String)>) {
    let mut names: Vec<_> = std::fs::read_dir(root.join(rel))
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let r = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let p = root.join(&r);
        if p.is_dir() {
            list_files(root, &r, out);
        } else {
            let text = String::from_utf8_lossy(&std::fs::read(p).expect("read")).into_owned();
            out.push((r, text));
        }
    }
}

fn site_created(name: &str, key: &str) -> Value {
    json!({ "name": name, "url": format!("http://{name}.localhost:3000/"), "deployKey": key })
}

macro_rules! snap {
    ($scenario:expr) => {{
        let transcript = $scenario.run();
        insta::assert_snapshot!(transcript)
    }};
}

// --- usage ------------------------------------------------------------------------

#[test]
fn usage_no_args() {
    snap!(cli(&[]));
}

#[test]
fn usage_empty_arg() {
    snap!(cli(&[""]));
}

#[test]
fn usage_help_flag() {
    snap!(cli(&["--help"]));
}

#[test]
fn usage_version_flag() {
    snap!(cli(&["--version"]));
}

#[test]
fn usage_command_help() {
    snap!(cli(&["domain", "add", "--help"]));
}

#[test]
fn usage_unknown_command() {
    snap!(cli(&["deploy"]));
}

#[test]
fn usage_domain_without_subcommand() {
    snap!(cli(&["domain"]));
}

// --- init -------------------------------------------------------------------------

#[test]
fn init_fresh() {
    snap!(
        cli(&["init"])
            .dir("my-site")
            .stdin("http://localhost:PORT//\n")
            .admin()
            .route(Route::new(
                "POST",
                "/api/sites",
                201,
                site_created("my-site", "dk-1")
            ))
    );
}

#[test]
fn init_existing_project() {
    snap!(
        cli(&["init"])
            .dir("existing")
            .stdin("\n")
            .env("SINGLEPAGE_APP_TOKEN", "env-admin")
            .file(".gitignore", "node_modules\n.env")
            .file(".env", "KEEP=1\n")
            .file(
                "AGENTS.md",
                "# Notes\n\nOther tool rules.\n\n<!-- BEGIN singlepage (generated by `singlepage init`) -->\nOLD\n<!-- END singlepage -->\n\n\nTrailing notes.\n"
            )
            .file(
                "singlepage.json",
                r#"{"endpoint":"http://localhost:PORT","site":"existing","url":"http://existing.localhost:3000/","cron":{"x":"* * * * *"}}"#
            )
            .file(
                ".singlepage.credentials.json",
                r#"{"deployKey":"old","adminToken":"file-admin","extra":1}"#
            )
            .file("public/index.html", "<h1>kept</h1>\n")
            .route(Route::new(
                "POST",
                "/api/sites",
                201,
                site_created("existing", "dk-2")
            ))
    );
}

/// `.env` holds the site's secrets; operator tokens there are not used.
/// A second `init` keeps the project as it is and refreshes the guide.
#[test]
fn init_existing_project_without_deploy_key() {
    snap!(
        cli(&["init"])
            .config("cloned")
            .file("AGENTS.md", "# Notes\n")
    );
}

#[test]
fn init_existing_project_other_endpoint() {
    snap!(
        cli(&["init", "--endpoint", "https://other.example.com"])
            .admin()
            .config("s")
    );
}

/// A hand-written config without a site: the site is created and the
/// config's other keys are kept.
#[test]
fn init_partial_config() {
    snap!(
        cli(&["init"])
            .dir("partial")
            .stdin("\n")
            .admin()
            .file(
                "singlepage.json",
                r#"{"cron":{"cleanup":"0 * * * *"},"endpoint":"http://localhost:PORT","note":[1,2]}"#
            )
            .route(Route::new(
                "POST",
                "/api/sites",
                201,
                site_created("partial", "dk-5")
            ))
    );
}

#[test]
fn init_invalid_config() {
    snap!(
        cli(&["init"])
            .admin()
            .file("singlepage.json", "{\"site\": ")
    );
}

#[test]
fn init_ignores_tokens_in_dotenv() {
    snap!(
        cli(&["init"])
            .stdin("http://localhost:PORT\n")
            .file(".env", "SINGLEPAGE_APP_TOKEN=dotenv-admin\n")
            .file(".env.local", "SINGLEPAGE_APP_TOKEN=local-admin\n")
    );
}

/// The prompt's answer is trimmed.
#[test]
fn init_endpoint_from_prompt() {
    snap!(
        cli(&["init"])
            .dir("prompted")
            .stdin("  http://localhost:PORT  \r\n")
            .admin()
            .route(Route::new(
                "POST",
                "/api/sites",
                201,
                site_created("prompted", "dk-3")
            ))
    );
}

#[test]
fn init_no_token() {
    snap!(cli(&["init"]).stdin("http://localhost:PORT\n"));
}

#[test]
fn init_empty_token() {
    snap!(
        cli(&["init"])
            .env("SINGLEPAGE_APP_TOKEN", "")
            .stdin("http://localhost:PORT\n")
    );
}

#[test]
fn init_unauthorized() {
    snap!(
        cli(&["init"])
            .stdin("http://localhost:PORT\n")
            .env("SINGLEPAGE_APP_TOKEN", "wrong")
            .route(Route::new(
                "POST",
                "/api/sites",
                401,
                json!({ "error": "unauthorized" })
            ))
    );
}

#[test]
fn init_server_error() {
    snap!(
        cli(&["init"])
            .stdin("http://localhost:PORT\n")
            .admin()
            .route(Route::new("POST", "/api/sites", 409, json!(null)).text("site exists"))
    );
}

#[test]
fn init_endpoint_is_an_ip_address() {
    snap!(cli(&["init", "--endpoint", "http://127.0.0.1:3000"]).admin());
}

#[test]
fn init_endpoint_is_not_a_url() {
    snap!(cli(&["init"]).admin().stdin("localhost:3000\n"));
}

#[test]
fn init_server_unreachable() {
    snap!(cli(&["init"]).stdin("http://localhost:1\n").admin());
}

// --- rotate-key -------------------------------------------------------------------

#[test]
fn rotate_key() {
    snap!(
        cli(&["rotate-key"])
            .env("SINGLEPAGE_APP_TOKEN", "env-admin")
            .file(
                "singlepage.json",
                r#"{"endpoint":"http://localhost:PORT//","site":"my site"}"#
            )
            .file(
                ".singlepage.credentials.json",
                r#"{"deployKey":"old","nested":{"b":1,"a":[1.50,2e21]}}"#
            )
            .file(".gitignore", ".singlepage.credentials.json\n")
            .route(Route::new(
                "POST",
                "/api/sites/my%20site/deploy-key",
                200,
                json!({ "name": "my site", "deployKey": "new-key" })
            ))
    );
}

/// An admin token from the environment is used, not saved.
#[test]
fn rotate_key_without_a_credentials_file() {
    snap!(cli(&["rotate-key"]).admin().config("s").route(Route::new(
        "POST",
        "/api/sites/s/deploy-key",
        200,
        json!({ "name": "s", "deployKey": "new-key" })
    )));
}

#[test]
fn rotate_key_no_token() {
    snap!(cli(&["rotate-key"]).config("s"));
}

// --- delete -----------------------------------------------------------------------

fn delete_project() -> Scenario {
    cli(&["delete"]).file(
        "singlepage.json",
        r#"{"endpoint":"http://localhost:PORT","site":"gsite","url":"http://gsite.localhost:3000/","cron":{"tick":"* * * * *"}}"#,
    ).file(
        ".singlepage.credentials.json",
        r#"{"deployKey":"k","adminToken":"a","x":true}"#,
    )
}

#[test]
fn delete_confirmed() {
    snap!(delete_project().stdin("  gsite \n").route(Route::new(
        "DELETE",
        "/api/sites/gsite",
        200,
        json!({ "ok": true, "name": "gsite", "deleted": true })
    )));
}

/// An admin token from the environment is used, not saved.
#[test]
fn delete_with_token_from_environment() {
    snap!(
        cli(&["delete"])
            .admin()
            .config("gsite")
            .file(".singlepage.credentials.json", r#"{"deployKey":"k"}"#)
            .stdin("gsite\n")
            .route(Route::new(
                "DELETE",
                "/api/sites/gsite",
                200,
                json!({ "ok": true, "name": "gsite", "deleted": true })
            ))
    );
}

#[test]
fn delete_mismatch() {
    snap!(delete_project().stdin("nope\n"));
}

#[test]
fn delete_no_stdin() {
    snap!(delete_project());
}

#[test]
fn delete_answer_without_newline() {
    snap!(delete_project().stdin("gsite").route(Route::new(
        "DELETE",
        "/api/sites/gsite",
        200,
        json!({ "ok": true, "name": "gsite", "deleted": true })
    )));
}

#[test]
fn delete_not_found() {
    snap!(delete_project().stdin("gsite\n").route(Route::new(
        "DELETE",
        "/api/sites/gsite",
        404,
        json!({ "error": "not found" })
    )));
}

// --- regen-docs -------------------------------------------------------------------

#[test]
fn regen_docs() {
    snap!(
        cli(&["regen-docs"])
            .file(
                "singlepage.json",
                "\u{feff}{\"endpoint\":\"https://api.example.com/\",\"site\":\"we$&ird$$\",\"cron\":{}}"
            )
            .file(
                "AGENTS.md",
                "intro\n<!-- BEGIN singlepage (generated by `singlepage init`) -->\nno end marker\n"
            )
    );
}

/// A project's own tsconfig.json is left as it is: the types are still
/// written, and the output says what to add for `/__inject.js`.
#[test]
fn regen_docs_keeps_an_existing_tsconfig() {
    snap!(
        cli(&["regen-docs"])
            .file(
                "singlepage.json",
                r#"{"endpoint":"https://api.example.com/","site":"typed"}"#
            )
            .file(
                "tsconfig.json",
                "{ \"compilerOptions\": { \"jsx\": \"preserve\" } } // mine\n"
            )
            .file("client/inject.d.ts", "stale\n")
    );
}

/// After `delete` the config names no site; commands that need one say so.
fn unlinked(args: &[&'static str]) -> Scenario {
    cli(args).admin().env("SINGLEPAGE_DEPLOY_KEY", "k").file(
        "singlepage.json",
        r#"{"cron":{"tick":"* * * * *"},"endpoint":"http://localhost:PORT"}"#,
    )
}

#[test]
fn unlinked_project_watch() {
    snap!(unlinked(&["watch"]));
}

#[test]
fn unlinked_project_rotate_key() {
    snap!(unlinked(&["rotate-key"]));
}

#[test]
fn unlinked_project_regen_docs() {
    snap!(unlinked(&["regen-docs"]));
}

#[test]
fn unlinked_project_domain_list() {
    snap!(unlinked(&["domain", "list"]));
}

#[test]
fn unlinked_project_delete() {
    snap!(unlinked(&["delete"]));
}

#[test]
fn regen_docs_no_config() {
    snap!(cli(&["regen-docs"]));
}

#[test]
fn regen_docs_bad_config() {
    snap!(cli(&["regen-docs"]).file("singlepage.json", r#"{"endpoint":"x","site":""}"#));
}

// --- domain -----------------------------------------------------------------------

fn domains(list: Value) -> Value {
    json!({ "domains": list })
}

fn record(domain: &str, status: &str, primary: bool) -> Value {
    json!({ "domain": domain, "status": status, "primary": primary, "addedAt": 1, "verifiedAt": null, "lastCheck": null })
}

#[test]
fn domain_list_empty() {
    snap!(
        cli(&["domain", "list"])
            .admin()
            .config("ds")
            .route(Route::new(
                "GET",
                "/api/sites/ds/domains",
                200,
                domains(json!([]))
            ))
    );
}

#[test]
fn domain_list() {
    let mut pending = record("example.org", "pending", false);
    pending["lastCheck"] =
        json!({ "at": 2, "ips": [], "error": "no A/AAAA records for example.org" });
    let mut active = record("shop.example.com", "active", true);
    active["lastCheck"] = json!({ "at": 1, "ips": ["203.0.113.7"], "error": null });
    snap!(
        cli(&["domain", "list"])
            .admin()
            .config("ds")
            .route(Route::new(
                "GET",
                "/api/sites/ds/domains",
                200,
                domains(json!([
                    active,
                    pending,
                    record("new.example.org", "pending", false)
                ]))
            ))
    );
}

#[test]
fn domain_add_active() {
    snap!(
        cli(&["domain", "add", "shop.example.com", "--primary"])
            .admin()
            .file(
                "singlepage.json",
                r#"{"endpoint":"http://localhost:PORT","site":"ds","url":"http://ds.example.net/"}"#
            )
            .route(Route::new(
                "POST",
                "/api/sites/ds/domains",
                200,
                json!({
                    "domain": record("shop.example.com", "active", true),
                    "check": { "ok": true, "ips": ["203.0.113.7"], "expected": ["203.0.113.7"], "error": null }
                })
            ))
    );
}

#[test]
fn domain_add_pending_then_active() {
    let check = |ok: bool| {
        json!({
            "ok": ok,
            "ips": if ok { json!(["203.0.113.7"]) } else { json!([]) },
            "expected": ["203.0.113.7", "2001:db8::7"],
            "error": if ok { json!(null) } else { json!("no A/AAAA records for example.org") },
        })
    };
    snap!(
        cli(&["domain", "add", "Example.ORG", "--no-primary"])
            .admin()
            .file(
                "singlepage.json",
                r#"{"endpoint":"http://localhost:PORT","site":"ds","url":"https://ds.example.net:8443/x"}"#
            )
            .route(Route::new(
                "POST",
                "/api/sites/ds/domains",
                200,
                json!({ "domain": record("example.org", "pending", false), "check": check(false) })
            ))
            .route(Route::new(
                "POST",
                "/api/sites/ds/domains/example.org/verify",
                200,
                json!({ "domain": record("example.org", "active", false), "check": check(true) })
            ))
    );
}

#[test]
fn domain_add_both_flags() {
    snap!(
        cli(&[
            "domain",
            "add",
            "a.example.com",
            "--primary",
            "--no-primary"
        ])
        .admin()
        .config("ds")
    );
}

#[test]
fn domain_add_conflict() {
    snap!(
        cli(&["domain", "add", "taken.example.com"])
            .admin()
            .config("ds")
            .route(Route::new(
                "POST",
                "/api/sites/ds/domains",
                409,
                json!({ "error": "taken.example.com is attached to another site" })
            ))
    );
}

#[test]
fn domain_verify_pending() {
    snap!(
        cli(&["domain", "verify", "a b.example.com"])
            .admin()
            .config("ds")
            .route(Route::new(
                "POST",
                "/api/sites/ds/domains/a%20b.example.com/verify",
                200,
                json!({
                    "domain": record("a b.example.com", "pending", false),
                    "check": { "ok": false, "ips": ["198.51.100.1"], "expected": [], "error": null }
                })
            ))
    );
}

#[test]
fn domain_verify_server_error() {
    snap!(
        cli(&["domain", "verify", "x.example.com"])
            .admin()
            .config("ds")
            .route(
                Route::new(
                    "POST",
                    "/api/sites/ds/domains/x.example.com/verify",
                    502,
                    json!(null)
                )
                .text("bad gateway")
            )
    );
}

#[test]
fn domain_primary() {
    snap!(
        cli(&["domain", "primary", "example.org"])
            .admin()
            .config("ds")
            .route(Route::new(
                "PATCH",
                "/api/sites/ds/domains/example.org",
                200,
                domains(json!([
                    record("shop.example.com", "active", false),
                    record("example.org", "pending", true)
                ]))
            ))
    );
}

#[test]
fn domain_primary_none() {
    snap!(
        cli(&["domain", "primary", "--none"])
            .admin()
            .config("ds")
            .route(Route::new(
                "GET",
                "/api/sites/ds/domains",
                200,
                domains(json!([record("shop.example.com", "active", true)]))
            ))
            .route(Route::new(
                "PATCH",
                "/api/sites/ds/domains/shop.example.com",
                200,
                domains(json!([record("shop.example.com", "active", false)]))
            ))
    );
}

#[test]
fn domain_primary_none_nothing() {
    snap!(
        cli(&["domain", "primary", "--none"])
            .admin()
            .config("ds")
            .route(Route::new(
                "GET",
                "/api/sites/ds/domains",
                200,
                domains(json!([]))
            ))
    );
}

#[test]
fn domain_remove() {
    snap!(
        cli(&["domain", "remove", "Shop.Example.com/x?"])
            .admin()
            .config("ds")
            .route(Route::new(
                "DELETE",
                "/api/sites/ds/domains/Shop.Example.com%2Fx%3F",
                200,
                domains(json!([]))
            ))
    );
}

#[test]
fn domain_flag_as_target() {
    snap!(cli(&["domain", "add", "--primary"]).admin().config("ds"));
}

#[test]
fn domain_unknown_subcommand() {
    snap!(cli(&["domain", "frob", "x"]).admin().config("ds"));
}

#[test]
fn domain_no_config() {
    snap!(cli(&["domain", "list"]).admin());
}

#[test]
fn domain_no_token() {
    snap!(cli(&["domain", "list"]).config("ds"));
}

// --- watch ------------------------------------------------------------------------

#[test]
fn watch_no_key() {
    snap!(cli(&["watch"]).config("ws"));
}

#[test]
fn watch_initial() {
    snap!(
        cli(&["watch"])
            .file(
                "singlepage.json",
                r#"{"endpoint":"http://localhost:PORT","site":"ws","cron":{}}"#
            )
            .file(
                ".singlepage.credentials.json",
                r#"{"deployKey":"file-key"}"#
            )
            .file(
                ".env",
                "API_KEY=1\nexport SINGLEPAGE_DEPLOY_KEY=dotenv-key\n"
            )
            .file("public/index.html", "<h1>hi</h1>\n")
            .file("public/.hidden", "secret")
            .file("public/.well-known/x.txt", "x")
            .file("public/sub dir/a b.css", "body{}")
            .file("server/data.json", "{\"a\":1}")
            .file("server/types.d.ts", "declare const x: number;\n")
            .file(
                "server/hello.js",
                "export default (req, ctx) => ctx.json({ hello: 1 });\n"
            )
            .file("cron/.gitkeep", "")
            .route(Route::new(
                "POST",
                "/api/sites/ws/preview/link",
                200,
                json!({ "url": "http://preview--ws.localhost:3000/?__preview=tok" })
            ))
            .route(Route::prefix(
                "PUT",
                "/api/sites/ws/files?path=public%2Fsub",
                413,
                json!({ "error": "too big" })
            ))
            .route(Route::prefix(
                "PUT",
                "/api/sites/ws/files?path=",
                200,
                json!({ "ok": true })
            ))
            .interrupt_after("Ctrl-C to stop.")
    );
}

/// Missing sync directories are skipped; watch keeps running. (`--live`:
/// straight to the site, no preview link.)
#[test]
fn watch_with_missing_dirs() {
    snap!(
        cli(&["watch", "--live"])
            .config("ws")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .file("public/index.html", "<h1>hi</h1>\n")
            .route(Route::prefix(
                "PUT",
                "/api/sites/ws/files?path=",
                200,
                json!({ "ok": true })
            ))
            .interrupt_after("Press Ctrl-C to stop.")
    );
}

/// A server without previews would put `slot=preview` uploads live, so watch
/// stops before uploading anything.
#[test]
fn watch_server_without_previews() {
    snap!(
        cli(&["watch"])
            .config("ws")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .file("public/index.html", "<h1>hi</h1>\n")
            .route(Route::new(
                "POST",
                "/api/sites/ws/preview/link",
                404,
                json!({ "error": "not found" })
            ))
    );
}

/// An upload that fails on the first pass is retried on the next.
#[test]
fn watch_retries_a_failed_initial_upload() {
    snap!(
        cli(&["watch"])
            .config("ws")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .file("public/index.html", "<h1>hi</h1>\n")
            .file("server/.keep", "")
            .file("cron/.keep", "")
            .route(Route::new(
                "POST",
                "/api/sites/ws/preview/link",
                200,
                json!({ "url": "http://preview--ws.localhost:3000/?__preview=tok" })
            ))
            .route(
                Route::prefix(
                    "PUT",
                    "/api/sites/ws/files?path=public",
                    503,
                    json!({ "error": "try again" })
                )
                .times(1)
            )
            .route(Route::prefix(
                "PUT",
                "/api/sites/ws/files?path=",
                200,
                json!({ "ok": true })
            ))
            .interrupt_after("  ↑ public/index.html")
    );
}

// --- stats --------------------------------------------------------------------------

fn stats_rows() -> Value {
    json!({
        "from": "2026-10-28",
        "to": "2026-11-26",
        "rows": [
            { "day": "2026-11-25", "kind": "fn", "name": "server/api/checkout.js", "calls": 1000, "errors": 10, "total_ms": 140000 },
            { "day": "2026-11-25", "kind": "page", "name": "index.html", "calls": 8000, "errors": 0, "total_ms": 0 },
            { "day": "2026-11-26", "kind": "fn", "name": "server/api/checkout.js", "calls": 102, "errors": 4, "total_ms": 14280 },
            { "day": "2026-11-26", "kind": "fn", "name": "server/api/search.js", "calls": 655, "errors": 0, "total_ms": 14410 },
            { "day": "2026-11-26", "kind": "page", "name": "about/index.html", "calls": 960, "errors": 0, "total_ms": 0 },
            { "day": "2026-11-26", "kind": "page", "name": "index.html", "calls": 412, "errors": 0, "total_ms": 0 }
        ]
    })
}

#[test]
fn stats_by_day() {
    snap!(
        cli(&["stats"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::new(
                "GET",
                "/api/sites/demo/stats?days=30&by=day",
                200,
                stats_rows()
            ))
    );
}

#[test]
fn stats_json() {
    snap!(
        cli(&["stats", "--json", "--days", "7"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::new(
                "GET",
                "/api/sites/demo/stats?days=7&by=day",
                200,
                stats_rows()
            ))
    );
}

#[test]
fn stats_nothing_yet() {
    snap!(
        cli(&["stats", "--days", "1"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::new(
                "GET",
                "/api/sites/demo/stats?days=1&by=day",
                200,
                json!({ "from": "2026-11-26", "to": "2026-11-26", "rows": [] })
            ))
    );
}

#[test]
fn stats_server_without_stats() {
    snap!(
        cli(&["stats"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::prefix(
                "GET",
                "/api/sites/demo/stats",
                404,
                json!({ "error": "not found" })
            ))
    );
}

#[test]
fn files_server_without_file_storage() {
    snap!(
        cli(&["files", "ls"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::prefix(
                "GET",
                "/api/sites/demo/objects",
                404,
                json!({ "error": "not found" })
            ))
    );
}

/// A 503 (the server's upload permits are taken) is waited out for its
/// Retry-After and doesn't count as one of the file's three attempts.
#[test]
fn files_put_waits_out_a_busy_server() {
    snap!(
        cli(&["files", "put", "a.txt", "docs/a.txt"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .file("a.txt", "hi")
            .route(
                Route::prefix(
                    "PUT",
                    "/api/sites/demo/objects/object",
                    503,
                    json!({ "error": "too many uploads in progress; try again shortly" })
                )
                .header("retry-after", "0")
                .times(4)
            )
            .route(Route::prefix(
                "PUT",
                "/api/sites/demo/objects/object",
                200,
                json!({ "key": "docs/a.txt", "size": 2, "sha256": "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4", "contentType": "text/plain; charset=utf-8", "public": false, "modified": 0 })
            ))
    );
}

/// The objects routes never create a preview; the CLI says what to do.
#[test]
fn files_without_a_preview() {
    snap!(
        cli(&["files", "ls"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "env-key")
            .route(Route::prefix(
                "GET",
                "/api/sites/demo/objects",
                409,
                json!({ "error": "the site has no preview yet: `singlepage watch` creates it" })
            ))
    );
}

#[test]
fn stats_wrong_key() {
    snap!(
        cli(&["stats"])
            .config("demo")
            .env("SINGLEPAGE_DEPLOY_KEY", "old-key")
            .route(Route::prefix(
                "GET",
                "/api/sites/demo/stats",
                401,
                json!({ "error": "unauthorized" })
            ))
    );
}

#[test]
fn stats_days_out_of_range() {
    snap!(cli(&["stats", "--days", "91"]).config("demo"));
}
