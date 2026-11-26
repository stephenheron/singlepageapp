//! Node built-in names, which of them are polyfilled, and the embedded polyfill
//! and shim sources: the polyfills are checked-in artifacts under `generated/`
//! (written by `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler
//! --example regenerate`); the shims in `shims/` are hand-written source.

/// Node's `builtinModules` (Node 24 / Bun 1.4), without the `_`-prefixed internals.
pub(crate) const NODE_BUILTINS: &[&str] = &[
    "assert",
    "assert/strict",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "dns/promises",
    "domain",
    "events",
    "fs",
    "fs/promises",
    "http",
    "http2",
    "https",
    "inspector",
    "inspector/promises",
    "module",
    "net",
    "os",
    "path",
    "path/posix",
    "path/win32",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "readline/promises",
    "repl",
    "stream",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "string_decoder",
    "sys",
    "timers",
    "timers/promises",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "util/types",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

/// `node:x` / `x` -> `Some("x")` when it names a Node built-in.
pub(crate) fn builtin_name(specifier: &str) -> Option<&str> {
    let bare = specifier.strip_prefix("node:").unwrap_or(specifier);
    (NODE_BUILTINS.contains(&bare) || specifier.starts_with("node:")).then_some(bare)
}

/// Built-ins that are another built-in's polyfill under a second name.
pub(crate) fn alias(name: &str) -> &str {
    match name {
        "sys" => "util",
        _ => name,
    }
}

/// Built-ins that can't work in the sandbox. Imported from the site's own code
/// they fail the build with this reason (same table and wording as bundle.ts).
pub(crate) fn unavailable(name: &str) -> Option<&'static str> {
    Some(match name {
        "fs" | "fs/promises" => "server code has no filesystem; store data with ctx.kv",
        "child_process" | "cluster" => "server code can't start processes",
        "worker_threads" => "server code can't start threads",
        "net" | "tls" | "dgram" | "http" | "https" | "http2" | "dns" => {
            "use fetch for outbound requests"
        }
        "module" => "server code can't load modules dynamically",
        "vm" => "server code can't evaluate code in a new context",
        _ => return None,
    })
}

/// Built-ins that become an empty CommonJS module (`{}`) when a package
/// imports them, so packages that only use them on Node-only paths still
/// load. Site code importing them fails earlier, in the guard (all are in
/// `unavailable`). fs, fs/promises and net are `{}` in Bun too; http and https
/// have polyfills there (over XMLHttpRequest/fetch) that are dropped here:
/// server code uses fetch.
pub(crate) const EMPTY_BUILTINS: &[&str] = &["fs", "fs/promises", "net", "http", "https"];

macro_rules! polyfills {
    ($($name:literal => $spec:literal,)*) => {
        /// Polyfilled built-in -> the npm module (resolved from
        /// `polyfills/node_modules`) the generator pre-bundles for it.
        pub(crate) const POLYFILL_SOURCES: &[(&str, &str)] = &[$(($name, $spec)),*];
        /// Polyfilled built-in -> its pre-bundled CommonJS source.
        pub(crate) const POLYFILL_CODE: &[(&str, &str)] =
            &[$(($name, include_str!(concat!("../generated/polyfills/", $name, ".js")))),*];
    };
}

// Each maps to the module node-stdlib-browser uses for it (its `cjs/index.js`
// table). The set is Bun 1.4's browser polyfills, minus crypto (always the
// host-backed shim), sys (an alias of util) and http/https (EMPTY_BUILTINS).
// See README.md.
polyfills! {
    "assert" => "assert/",
    "buffer" => "buffer/",
    "console" => "console-browserify",
    "constants" => "constants-browserify",
    "domain" => "domain-browser",
    "events" => "events/",
    "os" => "os-browserify/browser.js",
    "path" => "path-browserify",
    "process" => "./node_modules/node-stdlib-browser/esm/proxy/process.js",
    "punycode" => "punycode/",
    "querystring" => "./node_modules/node-stdlib-browser/esm/proxy/querystring.js",
    "stream" => "stream-browserify",
    "string_decoder" => "string_decoder/",
    "timers" => "timers-browserify",
    "tty" => "tty-browserify",
    "url" => "./node_modules/node-stdlib-browser/esm/proxy/url.js",
    "util" => "util/util.js",
    "zlib" => "browserify-zlib",
}

pub(crate) fn polyfill(name: &str) -> Option<&'static str> {
    POLYFILL_CODE
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, code)| *code)
}

/// `node:crypto`. The obvious library, crypto-browserify, isn't practical: a
/// working build is ~1.4 MB that takes 55-100 ms to load in each new QuickJS
/// context and hashes ~250x slower than native (pbkdf2 at 100k iterations:
/// ~10 s). So this thin shim maps the commonly used, synchronous API (hashes,
/// HMAC, randomness, `KeyObject`, RSA and ECDSA signatures) onto the sandbox's
/// host crypto (the `__host_*` functions in `docs/host-calls.md`) and fails
/// loudly for the rest instead of half-working.
pub(crate) const NODE_CRYPTO_SHIM: &str = include_str!("../shims/node-crypto.js");
/// Node globals that code commonly uses without importing (`Buffer`).
/// Prepended (as an import) to every entry, so it evaluates before any of the
/// entry's modules.
pub(crate) const NODE_GLOBALS_SHIM: &str = include_str!("../shims/node-globals.js");
