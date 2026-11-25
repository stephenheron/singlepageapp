// Pre-bundles the Node built-in polyfills (npm packages pinned by
// polyfills/package-lock.json, installed with `npm ci --prefix polyfills`) into
// one CommonJS module each, and embeds them via $OUT_DIR/polyfills.rs.
//
// Built-ins imported by a polyfill (stream -> buffer, events, util, ...) are
// left as `require("node:x")`, so at site-bundle time they resolve through the
// guard plugin again and every polyfill is included at most once (one Buffer
// class, one EventEmitter). CJS output keeps those requires as real requires;
// ESM output would turn them into a throwing `__require` shim.

use std::{borrow::Cow, fmt::Write as _, path::PathBuf};

use rolldown::{BundlerOptions, InputItem, OutputFormat, Platform, RawMinifyOptions};
use rolldown_plugin::{HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext};

#[path = "src/core.rs"]
mod core;

#[derive(Debug)]
struct ExternalBuiltins;

impl Plugin for ExternalBuiltins {
  fn name(&self) -> Cow<'static, str> {
    "prebuild-external-builtins".into()
  }
  async fn resolve_id(&self, _ctx: &PluginContext, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
    // "buffer/" (trailing slash) is the browserify idiom for "the npm package,
    // not the built-in", so only exact built-in names are externalised.
    if args.is_entry {
      return Ok(None);
    }
    Ok(core::builtin_name(args.specifier).map(|name| HookResolveIdOutput {
      id: format!("node:{name}").into(),
      external: Some(true.into()),
      ..Default::default()
    }))
  }
  fn register_hook_usage(&self) -> HookUsage {
    HookUsage::ResolveId
  }
}

fn main() {
  let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
  let polyfills = manifest.join("polyfills");
  let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
  println!("cargo:rerun-if-changed=polyfills/package-lock.json");
  println!("cargo:rerun-if-changed=src/core.rs");
  println!("cargo:rerun-if-changed=build.rs");
  assert!(
    polyfills.join("node_modules").is_dir(),
    "polyfills/node_modules is missing: run `npm ci --prefix polyfills` first"
  );

  let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
  let mut table = String::from("pub static POLYFILL_CODE: &[(&str, &str)] = &[\n");
  for (name, spec) in core::POLYFILLS {
    let options = BundlerOptions {
      input: Some(vec![InputItem { name: None, import: spec.to_string() }]),
      cwd: Some(polyfills.clone()),
      platform: Some(Platform::Browser),
      format: Some(OutputFormat::Cjs),
      minify: Some(RawMinifyOptions::Bool(true)),
      define: Some(
        [
          ("process.env.NODE_DEBUG", "false"),
          ("process.env.READABLE_STREAM", "'enable'"),
          ("global", "globalThis"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
      ),
      ..Default::default()
    };
    let built = rt
      .block_on(core::build(options, vec![Plugin::new_shared(ExternalBuiltins)], &polyfills))
      .unwrap_or_else(|e| panic!("pre-bundling polyfill {name} ({spec}) failed:\n{e}"));
    let file = out.join(format!("polyfill-{}.js", name.replace('/', "_")));
    std::fs::write(&file, &built.code).unwrap();
    writeln!(table, "  ({name:?}, include_str!({:?})),", file.display().to_string()).unwrap();
  }
  table.push_str("];\n");
  std::fs::write(out.join("polyfills.rs"), table).unwrap();
}
