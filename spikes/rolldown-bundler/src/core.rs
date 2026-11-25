// Shared by build.rs (polyfill pre-bundling) and the library (site bundling).
#![allow(dead_code)]

use std::path::Path;

use rolldown::{BundlerBuilder, BundlerOptions};
use rolldown_common::Output;
use rolldown_error::{BatchedBuildDiagnostic, DiagnosticOptions, EventKind};
use rolldown_plugin::__inner::SharedPluginable;

/// Node's `builtinModules` (Node 24 / Bun 1.4), without the `_`-prefixed internals.
pub const NODE_BUILTINS: &[&str] = &[
  "assert", "assert/strict", "async_hooks", "buffer", "child_process", "cluster", "console",
  "constants", "crypto", "dgram", "diagnostics_channel", "dns", "dns/promises", "domain", "events",
  "fs", "fs/promises", "http", "http2", "https", "inspector", "inspector/promises", "module", "net",
  "os", "path", "path/posix", "path/win32", "perf_hooks", "process", "punycode", "querystring",
  "readline", "readline/promises", "repl", "stream", "stream/consumers", "stream/promises",
  "stream/web", "string_decoder", "sys", "timers", "timers/promises", "tls", "trace_events", "tty",
  "url", "util", "util/types", "v8", "vm", "wasi", "worker_threads", "zlib",
];

/// Built-ins Bun 1.4 polyfills for `target: "browser"` (measured with
/// scripts/bun-builtins.ts), minus crypto, which is always our host-backed shim.
/// Each maps to the module node-stdlib-browser 1.3.1 uses for it (its
/// `cjs/index.js` table), resolved from polyfills/node_modules at Rust build time.
pub const POLYFILLS: &[(&str, &str)] = &[
  ("assert", "assert/"),
  ("buffer", "buffer/"),
  ("console", "console-browserify"),
  ("constants", "constants-browserify"),
  ("domain", "domain-browser"),
  ("events", "events/"),
  ("http", "stream-http"),
  ("https", "https-browserify"),
  ("os", "os-browserify/browser.js"),
  ("path", "path-browserify"),
  ("process", "./node_modules/node-stdlib-browser/esm/proxy/process.js"),
  ("punycode", "punycode/"),
  ("querystring", "./node_modules/node-stdlib-browser/esm/proxy/querystring.js"),
  ("stream", "stream-browserify"),
  ("string_decoder", "string_decoder/"),
  ("sys", "util/util.js"),
  ("timers", "timers-browserify"),
  ("tty", "tty-browserify"),
  ("url", "./node_modules/node-stdlib-browser/esm/proxy/url.js"),
  ("util", "util/util.js"),
  ("zlib", "browserify-zlib"),
];

/// Built-ins Bun turns into an empty object for the browser (packages only;
/// site code importing them fails earlier, in the guard).
pub const EMPTY_BUILTINS: &[&str] = &["fs", "fs/promises", "net"]; // net: node-stdlib-browser maps it to an empty mock

/// `node:x` / `x` -> `Some("x")` when it names a Node built-in.
pub fn builtin_name(specifier: &str) -> Option<&str> {
  let bare = specifier.strip_prefix("node:").unwrap_or(specifier);
  (NODE_BUILTINS.contains(&bare) || specifier.starts_with("node:")).then_some(bare)
}

pub struct Built {
  pub code: String,
  /// Absolute paths of every module the bundler loaded (virtual modules excluded).
  pub inputs: Vec<String>,
  pub warnings: Vec<String>,
}

/// One rolldown build to a single chunk, in memory.
pub async fn build(
  options: BundlerOptions,
  plugins: Vec<SharedPluginable>,
  root: &Path,
) -> Result<Built, String> {
  let mut bundler = BundlerBuilder::default()
    .with_options(options)
    .with_plugins(plugins)
    .build()
    .map_err(|e| format_diagnostics(e, root))?;
  let result = bundler.generate().await;
  // Filled in by callers that need it (watch_files() is only populated in watch mode).
  let inputs = Vec::new();
  let _ = bundler.close().await;
  let out = result.map_err(|e| format_diagnostics(e, root))?;
  // Rollup semantics: an unresolvable bare import is only a warning and stays
  // an external `import`. bundle.ts treats it as an error (the sandbox can't load it).
  let unresolved: Vec<String> = out
    .warnings
    .iter()
    .filter(|w| matches!(w.kind(), EventKind::UnresolvedImport))
    .map(|w| render(w, root))
    .collect();
  if !unresolved.is_empty() {
    return Err(unresolved.join("\n"));
  }
  let warnings = out.warnings.iter().map(|w| render(w, root)).collect();
  let mut chunks = out.assets.iter().filter_map(|o| match o {
    Output::Chunk(c) => Some(c.clone()),
    Output::Asset(_) => None,
  });
  let chunk = chunks.next().ok_or("build produced no output")?;
  if chunks.next().is_some() {
    return Err("build produced more than one chunk".into());
  }
  Ok(Built { code: chunk.code.clone(), inputs, warnings })
}

/// `file:line:col: message` per diagnostic (paths relative to `root`), like bundle.ts.
pub fn format_diagnostics(errors: BatchedBuildDiagnostic, root: &Path) -> String {
  let lines: Vec<String> = errors.into_vec().iter().map(|d| render(d, root)).collect();
  if lines.is_empty() { "build failed".into() } else { lines.join("\n") }
}

fn render(d: &rolldown_error::BuildDiagnostic, root: &Path) -> String {
  let opts = DiagnosticOptions { cwd: root.to_path_buf() };
  let diag = d.to_diagnostic_with(&opts);
  // The message is the first line of the rendered report, minus ariadne's
  // "[KIND] Error:" prefix; plugin errors carry their text in the anyhow chain.
  let rendered = diag.convert_to_string(false);
  // Plugin errors render as "plugin `x` threw an error ... Caused by: <our message>".
  if matches!(d.kind(), EventKind::PluginError) {
    if let Some((_, cause)) = rendered.split_once("Caused by:") {
      let msg: Vec<&str> = cause.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('─') && !l.starts_with('╭') && !l.starts_with('│')).collect();
      return msg.join(" ");
    }
  }
  let first = rendered.lines().next().unwrap_or_default();
  let message = first
    .split_once("Error: ")
    .or_else(|| first.split_once("Warning: "))
    .map_or(first, |(_, m)| m)
    .trim()
    .to_string();
  let rel = |f: &str| {
    let p = Path::new(f);
    p.strip_prefix(root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| f.to_string())
  };
  match diag.get_primary_location() {
    // Both 1-based, as Bun reports them.
    Some((file, line, col, _)) => format!("{}:{}:{}: {}", rel(&file), line, col + 1, message),
    None => match d.id() {
      Some(id) if !id.starts_with('\0') => format!("{}: {}", rel(&id), message),
      _ => message,
    },
  }
}
