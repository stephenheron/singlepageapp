//! Bundling scenarios (first ported from the Bun CLI's bundle tests), run in
//! the Rust sandbox, plus the behaviours the Rust bundler adds or pins. Needs no network or npm install: packages
//! are fakes written into a temp project's node_modules.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::OnceLock;

use common::{Project, SandboxEnv, body};
use serde_json::{Value, json};
use singlepage_bundler::{Bundle, bundle_entry, bundled_path, is_code_entry};

const SITE: &str = "_bundle_test_site";

/// The project from bundle.test.ts's beforeAll.
fn project() -> &'static Project {
    static P: OnceLock<Project> = OnceLock::new();
    P.get_or_init(|| {
        let p = Project::new();
        p.write("package.json", r#"{"name":"p","private":true}"#);
        // A package with a browser build (used) and a Node build (must not be picked).
        p.write(
            "node_modules/fakepkg/package.json",
            r#"{"name":"fakepkg","type":"module","exports":{".":{"browser":"./browser.js","default":"./node.js"}}}"#,
        );
        p.write(
            "node_modules/fakepkg/browser.js",
            "export const id = () => crypto.randomUUID().length;
             export const bytes = (s) => new TextEncoder().encode(s).length;",
        );
        p.write(
            "node_modules/fakepkg/node.js",
            r#"import fs from "node:fs"; export const id = () => fs; export const bytes = () => -1;"#,
        );
        // A package that imports fs on a path the browser build never takes.
        p.write(
            "node_modules/optional-fs/package.json",
            r#"{"name":"optional-fs","type":"module","main":"index.js"}"#,
        );
        p.write(
            "node_modules/optional-fs/index.js",
            r#"import * as fs from "fs"; export const hasFs = () => typeof fs.readFileSync === "function";"#,
        );
        p.write(
            "shared/format.ts",
            r#"export const shout = (s: string): string => s.toUpperCase() + "!";"#,
        );
        p
    })
}

fn ok(rel: &str) -> Bundle {
    bundle_entry(rel, &project().root).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn err(rel: &str) -> String {
    match bundle_entry(rel, &project().root) {
        Ok(_) => panic!("{rel} unexpectedly built"),
        Err(e) => e.message,
    }
}

async fn run(rel: &str, code: &str, req: Value) -> Value {
    body(
        &SandboxEnv::new()
            .run(SITE, &bundled_path(rel), code, req)
            .await,
    )
}

#[test]
fn is_code_entry_and_bundled_path() {
    assert!(is_code_entry("server/hello.js"));
    assert!(is_code_entry("server/lib/x.ts"));
    assert!(is_code_entry("cron/nightly.mjs"));
    assert!(is_code_entry("server/page.tsx"));
    assert!(is_code_entry("server/page.jsx"));
    assert!(is_code_entry("server/x.mts"));
    assert!(!is_code_entry("server/types.d.ts"));
    assert!(!is_code_entry("server/data.json"));
    assert!(!is_code_entry("server/x.cjs"));
    assert!(!is_code_entry("public/app.js"));
    assert!(!is_code_entry("shared/x.ts"));
    assert!(!is_code_entry("serverless/x.ts"));
    assert!(!is_code_entry("server"));
    assert_eq!(bundled_path("server/hello.ts"), "server/hello.js");
    assert_eq!(bundled_path("cron/a.mjs"), "cron/a.js");
    assert_eq!(bundled_path("server/a.tsx"), "server/a.js");
    assert_eq!(bundled_path("server/a.mts"), "server/a.js");
    assert_eq!(bundled_path("server/a.js"), "server/a.js");
    // Browser code: only the files directly in client/ are entries, and
    // their bundles go under public/.
    assert!(is_code_entry("client/app.tsx"));
    assert!(is_code_entry("client/editor.js"));
    assert!(!is_code_entry("client/parts/button.tsx"));
    assert!(!is_code_entry("client/types.d.ts"));
    assert!(!is_code_entry("client/style.css"));
    assert!(!is_code_entry("clients/app.ts"));
    assert_eq!(bundled_path("client/app.tsx"), "public/app.js");
    assert_eq!(bundled_path("client/editor.js"), "public/editor.js");
    assert_eq!(
        bundled_path("client/parts/button.tsx"),
        "client/parts/button.js"
    );
}

/// A project with a JSX runtime and the packages a browser bundle may meet.
fn client_project() -> Project {
    let p = Project::new();
    p.write("package.json", r#"{"name":"c","private":true}"#);
    p.write(
        "node_modules/react/package.json",
        r#"{"name":"react","exports":{"./jsx-runtime":"./jsx-runtime.js"}}"#,
    );
    p.write(
        "node_modules/react/jsx-runtime.js",
        "export const jsx = (type, props) =>
           typeof type === \"function\" ? type(props) : { type, props, env: process.env.NODE_ENV };
         export const jsxs = jsx;
         export const Fragment = \"fragment\";",
    );
    p.write(
        "node_modules/optional-fs/package.json",
        r#"{"name":"optional-fs","type":"module","main":"index.js"}"#,
    );
    p.write(
        "node_modules/optional-fs/index.js",
        r#"import * as fs from "fs"; import { createHash } from "node:crypto";
           export const node = () => typeof fs.readFileSync + "," + typeof createHash;"#,
    );
    p.write(
        "shared/format.ts",
        r#"export const shout = (s: string): string => s.toUpperCase() + "!";"#,
    );
    p
}

#[tokio::test]
async fn client_entries_are_bundled_for_the_browser() {
    let p = client_project();
    p.write(
        "client/parts/title.tsx",
        r#"import { shout } from "../../shared/format";
           export const Title = (props: { text: string }) => <h1>{shout(props.text)}</h1>;"#,
    );
    // JSX compiles to React's automatic runtime with no tsconfig.
    p.write(
        "client/app.tsx",
        r#"import { join } from "node:path";
           import { node } from "optional-fs";
           import { Title } from "./parts/title";
           export default () => ({ page: <Title text="hi" />, path: join("a", "b"), node: node() });"#,
    );
    let b = bundle_entry("client/app.tsx", &p.root).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        b.code
            .starts_with("// Bundled by singlepage from client/app.tsx\n")
    );
    assert!(b.inputs.contains(&p.root.join("client/parts/title.tsx")));
    assert!(b.inputs.contains(&p.root.join("shared/format.ts")));
    assert!(
        !b.code.contains("__host_"),
        "no sandbox shims in the browser"
    );
    // Self-contained, so it also runs in the sandbox, which stands in for
    // the browser here.
    let out = body(
        &SandboxEnv::new()
            .run(SITE, "server/app.js", &b.code, json!({}))
            .await,
    );
    assert_eq!(
        out,
        json!({
            "page": { "type": "h1", "props": { "children": "HI!" }, "env": "production" },
            "path": "a/b",
            "node": "undefined,undefined",
        })
    );
}

#[tokio::test]
async fn the_types_module_is_empty_when_an_import_of_it_survives() {
    let p = client_project();
    // `import type` is erased; a plain import of a type may not be.
    p.write(
        "server/typed.ts",
        r#"import type { Handler } from "singlepage";
           import { Ctx } from "singlepage";
           import "singlepage";
           const handler: Handler = (req, ctx: Ctx) => ctx.json({ ok: req.method });
           export default handler;"#,
    );
    let b = bundle_entry("server/typed.ts", &p.root).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        run("server/typed.ts", &b.code, json!({ "method": "GET" })).await,
        json!({ "ok": "GET" })
    );
    p.write(
        "client/typed.ts",
        r#"import "singlepage"; export default () => 1;"#,
    );
    bundle_entry("client/typed.ts", &p.root).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn client_code_leaves_url_imports_to_the_browser() {
    let p = client_project();
    p.write(
        "client/app.ts",
        r#"import { kv } from "/__inject.js";
           import confetti from "https://esm.example/confetti.js";
           kv.set("a", 1); confetti();"#,
    );
    let b = bundle_entry("client/app.ts", &p.root).unwrap_or_else(|e| panic!("{e}"));
    assert!(b.code.contains(r#"from "/__inject.js""#), "{}", b.code);
    assert!(
        b.code.contains(r#"from "https://esm.example/confetti.js""#),
        "{}",
        b.code
    );
    // Server code is still bundled whole: there the same import is an error.
    p.write(
        "server/a.ts",
        r#"import { kv } from "/__inject.js"; export default () => kv;"#,
    );
    assert!(bundle_entry("server/a.ts", &p.root).is_err());
}

#[test]
fn client_code_importing_node_only_modules_fails_with_a_reason() {
    let p = client_project();
    for (spec, file) in [("node:fs", "a"), ("crypto", "b"), ("bun:sqlite", "c")] {
        let rel = format!("client/{file}.ts");
        p.write(
            &rel,
            &format!(r#"import * as x from "{spec}"; console.log(x);"#),
        );
        let e = bundle_entry(&rel, &p.root).expect_err(spec).message;
        assert_eq!(
            e,
            format!(r#"{rel}: "{spec}" isn't available in client code (it runs in the browser)"#)
        );
    }
    p.write(
        "client/d.ts",
        r#"import x from "left-pad"; console.log(x);"#,
    );
    let e = bundle_entry("client/d.ts", &p.root)
        .expect_err("missing")
        .message;
    assert!(e.contains(r#"Could not resolve: "left-pad""#), "{e}");
    // Stylesheets aren't bundled.
    p.write("client/app.css", "body { color: red }");
    p.write("client/e.ts", r#"import "./app.css"; console.log(1);"#);
    assert_eq!(
        bundle_entry("client/e.ts", &p.root)
            .expect_err("css")
            .message,
        r#"client/e.ts: "./app.css" can't be imported: stylesheets aren't bundled. Put it in public/ and link it from the page"#
    );
}

#[tokio::test]
async fn bundles_packages_shared_code_and_typescript_into_one_module() {
    let p = project();
    p.write(
        "server/hello.ts",
        r#"import { id, bytes } from "fakepkg";
     import { hasFs } from "optional-fs";
     import { shout } from "../shared/format";
     export default (req: { query: { name: string } }, ctx: any) =>
       ctx.json({ greeting: shout(req.query.name), id: id(), bytes: bytes("héllo"), hasFs: hasFs() });"#,
    );
    let b = ok("server/hello.ts");
    assert!(
        b.code
            .starts_with("// Bundled by singlepage from server/hello.ts\n")
    );
    // Self-contained: no imports left for the sandbox's module loader to follow.
    assert!(
        !b.code
            .lines()
            .any(|l| l.trim_start().starts_with("import ")),
        "{}",
        b.code
    );
    assert!(b.inputs.contains(&p.root.join("shared/format.ts")));
    assert!(b.inputs.contains(&p.root.join("server/hello.ts")));
    assert!(
        b.inputs
            .iter()
            .any(|i| i.ends_with("node_modules/fakepkg/browser.js"))
    );
    assert!(b.inputs.iter().all(|i| i.is_absolute()));
    let out = run(
        "server/hello.ts",
        &b.code,
        json!({ "query": { "name": "ada" } }),
    )
    .await;
    assert_eq!(
        out,
        json!({ "greeting": "ADA!", "id": 36, "bytes": 6, "hasFs": false })
    );
}

#[test]
fn site_code_importing_unavailable_builtins_fails_with_a_reason() {
    let p = project();
    for (name, spec, reason) in [
        ("fs", "node:fs", "no filesystem"),
        ("fsp", "fs/promises", "no filesystem"),
        ("cp", "child_process", "can't start processes"),
        ("http", "node:http", "use fetch"),
        ("sqlite", "bun:sqlite", "runs in a sandbox"),
        ("vm", "vm", "new context"),
    ] {
        let rel = format!("server/bad-{name}.js");
        p.write(
            &rel,
            &format!("import x from \"{spec}\";\nexport default () => typeof x;"),
        );
        let e = err(&rel);
        assert!(
            e.contains(&format!("\"{spec}\" isn't available in server code")),
            "{e}"
        );
        assert!(e.contains(reason), "{e}");
        // Bun's shape: the importer's path first.
        assert!(e.starts_with(&format!("{rel}: ")), "{e}");
    }
}

#[test]
fn a_missing_package_and_a_syntax_error_are_reported_with_their_location() {
    let p = project();
    p.write(
        "server/missing.js",
        "import x from \"not-installed\";\nexport default () => x;",
    );
    let e = err("server/missing.js");
    assert!(e.starts_with("server/missing.js:1:"), "{e}");
    assert!(e.contains("not-installed"), "{e}");

    p.write("server/broken.ts", "export default () => {");
    let e = err("server/broken.ts");
    assert!(e.starts_with("server/broken.ts:"), "{e}");
}

#[tokio::test]
async fn node_crypto_is_the_host_backed_shim() {
    let p = project();
    p.write(
        "server/crypto.js",
        r#"import crypto, { createHash, createHmac, randomBytes, timingSafeEqual, randomInt } from "node:crypto";
     export default (req, ctx) => {
       let unsupported = null;
       try { crypto.createCipheriv("aes-256-gcm"); } catch (e) { unsupported = e.message; }
       return ctx.json({
         sha256: createHash("sha256").update("ab").update("c").digest("hex"),
         hmacB64: createHmac("sha1", "key").update(new Uint8Array([1, 2, 3])).digest("base64"),
         rnd: randomBytes(70000).length,
         int: [0, 1, 2, 3, 4, 5, 6, 7].every(() => { const n = randomInt(3, 6); return n >= 3 && n < 6; }),
         eq: [timingSafeEqual(Buffer.from("ab"), Buffer.from("ab")), timingSafeEqual(Buffer.from("ab"), Buffer.from("ac"))],
         unsupported,
       });
     };"#,
    );
    let b = ok("server/crypto.js");
    let out = run("server/crypto.js", &b.code, json!({})).await;
    assert_eq!(
        out,
        json!({
            // sha256("abc"), HMAC-SHA1(key, [1,2,3]) as computed by Bun's node:crypto.
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "hmacB64": "OCiKzXN5tJGq7Nrei51nf86ohBo=",
            "rnd": 70000,
            "int": true,
            "eq": [true, false],
            "unsupported": "node:crypto.createCipheriv isn't supported in server code (hashes, HMAC, random, KeyObject, RSA and ECDSA signatures, and crypto.subtle are)",
        })
    );
}

// --- beyond bundle.test.ts -------------------------------------------------

#[tokio::test]
async fn buffer_global_gets_the_node_globals_shim_only_when_used() {
    let p = project();
    p.write(
        "server/no-buffer.js",
        "export default (req, ctx) => ctx.json({ ok: typeof globalThis[req.global] });",
    );
    let plain = ok("server/no-buffer.js");
    assert!(!plain.code.contains("Buffer"), "{}", plain.code);
    assert_eq!(
        run(
            "server/no-buffer.js",
            &plain.code,
            json!({ "global": "Buffer" })
        )
        .await,
        json!({ "ok": "undefined" })
    );

    p.write(
        "server/buffer.ts",
        "export default (req: unknown, ctx: any) => ctx.json({ b64: Buffer.from(\"hi\").toString(\"base64\") });",
    );
    let b = ok("server/buffer.ts");
    assert_eq!(
        run("server/buffer.ts", &b.code, json!({})).await,
        json!({ "b64": "aGk=" })
    );
}

#[tokio::test]
async fn process_env_node_env_is_production() {
    let p = project();
    p.write(
        "server/env.js",
        "export default (req, ctx) => ctx.json({ env: process.env.NODE_ENV });",
    );
    let b = ok("server/env.js");
    assert!(!b.code.contains("process.env"), "{}", b.code);
    assert_eq!(
        run("server/env.js", &b.code, json!({})).await,
        json!({ "env": "production" })
    );
}

#[tokio::test]
async fn commonjs_packages_and_polyfills() {
    let p = project();
    p.write(
        "node_modules/cjs-pkg/package.json",
        r#"{"name":"cjs-pkg","main":"index.js"}"#,
    );
    p.write(
        "node_modules/cjs-pkg/index.js",
        r#"const path = require("path"); const { EventEmitter } = require("events");
           const util = require("sys");
           exports.join = (...a) => path.join(...a);
           exports.emit = () => { const e = new EventEmitter(); let n = 0; e.on("x", () => n++); e.emit("x"); e.emit("x"); return n; };
           exports.fmt = (...a) => util.format(...a);"#,
    );
    p.write(
        "server/cjs.js",
        r#"import pkg, { join } from "cjs-pkg";
           import { parse } from "node:querystring";
           export default (req, ctx) => ctx.json({ join: join("a", "../b", "c"), emit: pkg.emit(), fmt: pkg.fmt("%s=%d", "n", 4), qs: parse("a=1&b=2") });"#,
    );
    let b = ok("server/cjs.js");
    assert_eq!(
        run("server/cjs.js", &b.code, json!({})).await,
        json!({ "join": "b/c", "emit": 2, "fmt": "n=4", "qs": { "a": "1", "b": "2" } })
    );
}

#[test]
fn packages_may_import_unavailable_builtins_site_code_may_not_import_unpolyfilled_ones() {
    let p = project();
    // A package requiring an unpolyfilled built-in builds (it throws only if it runs).
    p.write(
        "node_modules/needs-v8/package.json",
        r#"{"name":"needs-v8","main":"index.js"}"#,
    );
    p.write(
        "node_modules/needs-v8/index.js",
        r#"exports.heap = () => require("v8").getHeapStatistics();"#,
    );
    p.write(
        "server/v8pkg.js",
        "import { heap } from \"needs-v8\"; export default () => typeof heap;",
    );
    ok("server/v8pkg.js");
    // Site code importing it directly fails, as with Bun.
    p.write(
        "server/v8.js",
        "import v8 from \"node:v8\";\nexport default () => typeof v8;",
    );
    let e = err("server/v8.js");
    assert!(e.starts_with("server/v8.js: "), "{e}");
    assert!(e.contains("\"node:v8\""), "{e}");
}

#[tokio::test]
async fn browser_field_false_for_a_builtin_is_honoured() {
    let p = project();
    p.write(
        "node_modules/no-stream/package.json",
        r#"{"name":"no-stream","main":"index.js","browser":{"stream":false}}"#,
    );
    p.write(
        "node_modules/no-stream/index.js",
        r#"const s = require("stream"); exports.kind = () => typeof s.Readable;"#,
    );
    p.write(
        "server/nostream.js",
        r#"import { kind } from "no-stream"; export default (req, ctx) => ctx.json({ kind: kind() });"#,
    );
    let b = ok("server/nostream.js");
    assert_eq!(
        run("server/nostream.js", &b.code, json!({})).await,
        json!({ "kind": "undefined" })
    );
}

#[tokio::test]
async fn jsx_and_tsx_honour_tsconfig_jsx_factory() {
    let p = Project::new();
    p.write("package.json", r#"{"name":"jsx","private":true}"#);
    p.write(
        "tsconfig.json",
        r#"{ "compilerOptions": { "jsx": "react", "jsxFactory": "h", "jsxFragmentFactory": "Frag" } }"#,
    );
    p.write(
        "lib/h.ts",
        "export const h = (tag: any, props: any, ...children: any[]) => ({ tag, props, children });\nexport const Frag = \"frag\";",
    );
    for file in ["server/page.jsx", "server/page.tsx"] {
        p.write(
            file,
            r#"import { h, Frag } from "../lib/h";
               export default (req, ctx) => ctx.json(<><p id="x">hi</p></>);"#,
        );
        let b = bundle_entry(file, &p.root).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(
            run(file, &b.code, json!({})).await,
            json!({ "tag": "frag", "props": null, "children": [{ "tag": "p", "props": { "id": "x" }, "children": ["hi"] }] }),
            "{file}"
        );
    }
}

#[test]
fn errors_from_several_files_are_one_line_each() {
    let p = project();
    p.write("shared/bad-a.ts", "export const a = ;");
    p.write(
        "server/two-errors.ts",
        "import { a } from \"../shared/bad-a\";\nimport fs from \"fs\";\nexport default () => a;",
    );
    let e = err("server/two-errors.ts");
    assert!(
        e.lines().all(|l| l.contains(": ")),
        "every line is `where: message`: {e}"
    );
}

#[test]
fn concurrent_calls_and_calls_from_inside_a_runtime() {
    let p = project();
    p.write(
        "server/simple.js",
        "export default (req, ctx) => ctx.json(1);",
    );
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| ok("server/simple.js"));
        }
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async { ok("server/simple.js") });
}

#[tokio::test]
async fn dropped_and_empty_builtins_still_let_packages_load() {
    let p = project();
    p.write(
        "node_modules/node-bits/package.json",
        r#"{"name":"node-bits","type":"module","main":"index.js"}"#,
    );
    // ESM imports from a package: an import of a built-in with no module at
    // all would fail the build, so these must resolve to something.
    p.write(
        "node_modules/node-bits/index.js",
        r#"import http from "http"; import https from "node:https"; import net from "net"; import zlib from "zlib";
           export const kinds = () => [typeof http.request, typeof https.request, typeof net.connect];
           export const gzip = (s) => zlib.gunzipSync(zlib.gzipSync(s)).toString();"#,
    );
    p.write(
        "server/node-bits.js",
        r#"import { kinds, gzip } from "node-bits"; export default (req, ctx) => ctx.json({ kinds: kinds(), gzip: gzip("zip me") });"#,
    );
    let b = ok("server/node-bits.js");
    assert_eq!(
        run("server/node-bits.js", &b.code, json!({})).await,
        json!({ "kinds": ["undefined", "undefined", "undefined"], "gzip": "zip me" })
    );
}

#[test]
fn third_party_notices_are_embedded() {
    let n = singlepage_bundler::THIRD_PARTY_NOTICES;
    assert!(n.contains("buffer@"), "{n}");
    assert!(n.contains("Permission is hereby granted"));
}

#[test]
fn a_relative_project_dir_behaves_like_an_absolute_one() {
    let p = project();
    p.write(
        "server/rel-dir.js",
        "import { hasFs } from \"optional-fs\";\nexport default () => hasFs();",
    );
    let abs = ok("server/rel-dir.js");
    let cwd = std::env::current_dir().unwrap();
    let parent = p.root.parent().unwrap();
    let relative = pathdiff(&p.root, &cwd)
        .unwrap_or_else(|| p.root.strip_prefix(parent).unwrap().to_path_buf());
    // Run relative to the current directory (tests don't chdir: no races).
    let rel = bundle_entry("server/rel-dir.js", &relative).unwrap();
    assert_eq!(rel.code, abs.code);
    assert_eq!(rel.inputs, abs.inputs);
}

/// `to` relative to `from`, via `..` components.
fn pathdiff(to: &std::path::Path, from: &std::path::Path) -> Option<std::path::PathBuf> {
    let (to, from) = (
        to.components().collect::<Vec<_>>(),
        from.components().collect::<Vec<_>>(),
    );
    let common = to.iter().zip(&from).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut out = std::path::PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for c in &to[common..] {
        out.push(c);
    }
    Some(out)
}

#[tokio::test]
async fn an_imported_wasm_file_is_inlined_as_its_bytes() {
    let p = project();
    // (module (func (export "add") (param i32 i32) (result i32)
    //   local.get 0 local.get 1 i32.add))
    let add: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f,
        0x01, 0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, 0x00,
        0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
    ];
    let wasm = p.root.join("node_modules/wasmpkg/add.wasm");
    std::fs::create_dir_all(wasm.parent().unwrap()).unwrap();
    std::fs::write(&wasm, add).unwrap();
    p.write(
        "node_modules/wasmpkg/package.json",
        r#"{"name":"wasmpkg","exports":{"./add.wasm":"./add.wasm"}}"#,
    );
    p.write(
        "server/wasm.js",
        r#"import bytes from "wasmpkg/add.wasm";
           export default async () => {
             const { instance } = await WebAssembly.instantiate(bytes);
             return [bytes instanceof Uint8Array, bytes.length, instance.exports.add(2, 3)];
           };"#,
    );
    let b = ok("server/wasm.js");
    assert_eq!(run("server/wasm.js", &b.code, json!({})).await, json!([true, 41, 5]));
}
