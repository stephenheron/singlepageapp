//! Rolldown-as-a-library equivalent of src/bundle.ts `bundleEntry`.

mod core;

use std::{
  borrow::Cow,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};

use rolldown::{
  BundlerOptions, CodeSplittingMode, CommentsOptions, InputItem, ModuleType, OutputFormat, Platform, TsConfig,
};
use rolldown_common::{ImportKind, ModuleInfo, NormalModule};
use rolldown_plugin::{
  HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
  HookNoopReturn, HookResolveIdReturn, HookUsage, Plugin, PluginContext, PluginHookMeta, PluginOrder,
  SharedLoadPluginContext,
};

pub use crate::core::Built;

include!(concat!(env!("OUT_DIR"), "/polyfills.rs"));

const NODE_CRYPTO_SHIM: &str = include_str!("../shims/node-crypto.js");
const NODE_GLOBALS_SHIM: &str = include_str!("../shims/node-globals.js");

/// Same table and wording as bundle.ts.
fn unavailable(name: &str) -> Option<&'static str> {
  Some(match name {
    "fs" | "fs/promises" => "server code has no filesystem; store data with ctx.kv",
    "child_process" | "cluster" => "server code can't start processes",
    "worker_threads" => "server code can't start threads",
    "net" | "tls" | "dgram" | "http" | "https" | "http2" | "dns" => "use fetch for outbound requests",
    "module" => "server code can't load modules dynamically",
    "vm" => "server code can't evaluate code in a new context",
    _ => return None,
  })
}

const SHIM_CRYPTO: &str = "\0sp-shim:node-crypto";
const SHIM_GLOBALS: &str = "\0sp-shim:node-globals";
const POLYFILL_PREFIX: &str = "\0sp-polyfill:";
const EMPTY_PREFIX: &str = "\0sp-empty:";

#[derive(Debug)]
struct SandboxGuard {
  entry: String,
  root: PathBuf,
  node_globals: bool,
  /// Every real file parsed (tree-shaken ones too), for `watch`.
  inputs: Arc<Mutex<Vec<String>>>,
}

fn virtual_id(id: String) -> HookResolveIdReturn {
  Ok(Some(HookResolveIdOutput { id: id.into(), ..Default::default() }))
}

/// Does the importer's nearest package.json `browser` object have a key for `spec`?
fn browser_field_maps(importer: &str, spec: &str) -> bool {
  let mut dir = Path::new(importer).parent();
  while let Some(d) = dir {
    let pj = d.join("package.json");
    if let Ok(text) = std::fs::read_to_string(&pj) {
      let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
      return json.get("browser").and_then(|b| b.as_object()).is_some_and(|b| b.contains_key(spec));
    }
    dir = d.parent();
  }
  false
}

fn module_type_for(path: &str) -> ModuleType {
  match Path::new(path).extension().and_then(|e| e.to_str()) {
    Some("ts" | "mts" | "cts") => ModuleType::Ts,
    Some("tsx") => ModuleType::Tsx,
    Some("jsx") => ModuleType::Jsx,
    _ => ModuleType::Js,
  }
}

impl SandboxGuard {
  fn rel<'a>(&self, path: &'a str) -> Cow<'a, str> {
    match Path::new(path).strip_prefix(&self.root) {
      Ok(r) => r.to_string_lossy().into_owned().into(),
      Err(_) => path.into(),
    }
  }
}

impl Plugin for SandboxGuard {
  fn name(&self) -> Cow<'static, str> {
    "singlepage-sandbox-guard".into()
  }

  async fn resolve_id(&self, _ctx: &PluginContext, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
    let spec = args.specifier;
    // node:crypto -> host-backed shim, for packages too.
    if spec == "crypto" || spec == "node:crypto" {
      return virtual_id(SHIM_CRYPTO.into());
    }
    if spec == "singlepage:node-globals" {
      return virtual_id(SHIM_GLOBALS.into());
    }
    let importer = args.importer.unwrap_or_default();
    let from_package = importer.contains("/node_modules/") || importer.starts_with('\0');
    let is_bun = spec == "bun" || spec.starts_with("bun:");
    if is_bun {
      if from_package {
        return Ok(None); // same as Bun: left to fail resolution
      }
      anyhow::bail!("{}: \"{spec}\" isn't available in server code (it runs in a sandbox, not Bun)", self.rel(importer));
    }
    let Some(name) = core::builtin_name(spec) else { return Ok(None) };
    if !from_package {
      if let Some(reason) = unavailable(name) {
        anyhow::bail!("{}: \"{spec}\" isn't available in server code ({reason})", self.rel(importer));
      }
    }
    // A package's own `browser` field wins (e.g. iconv-lite: {"stream": false}),
    // as in Bun: defer to rolldown's resolver, which applies the alias.
    if from_package && !importer.starts_with('\0') && browser_field_maps(importer, spec) {
      return Ok(None);
    }
    if POLYFILL_CODE.iter().any(|(n, _)| *n == name) {
      return virtual_id(format!("{POLYFILL_PREFIX}{name}"));
    }
    if core::EMPTY_BUILTINS.contains(&name) {
      return virtual_id(format!("{EMPTY_PREFIX}{name}"));
    }
    // Bun: a package's require() of an unpolyfilled built-in becomes a require
    // that throws when (if) it runs; an ESM import of one fails the build.
    if from_package && matches!(args.kind, ImportKind::Require) {
      return Ok(Some(HookResolveIdOutput {
        id: spec.into(),
        external: Some(true.into()),
        ..Default::default()
      }));
    }
    anyhow::bail!(
      "{}: Browser build cannot import Node.js builtin: \"{spec}\". It isn't available in server code",
      self.rel(importer)
    )
  }

  fn resolve_id_meta(&self) -> Option<PluginHookMeta> {
    Some(PluginHookMeta { order: Some(PluginOrder::Pre) })
  }

  async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
    let id = args.id;
    let js = |code: String| Ok(Some(HookLoadOutput { code: code.into(), module_type: Some(ModuleType::Js), ..Default::default() }));
    if id == SHIM_CRYPTO {
      return js(NODE_CRYPTO_SHIM.into());
    }
    if id == SHIM_GLOBALS {
      return js(NODE_GLOBALS_SHIM.into());
    }
    if let Some(name) = id.strip_prefix(POLYFILL_PREFIX) {
      let code = POLYFILL_CODE.iter().find(|(n, _)| *n == name).map(|(_, c)| *c).unwrap();
      return js(code.into());
    }
    if id.strip_prefix(EMPTY_PREFIX).is_some() {
      return js("module.exports = {};".into());
    }
    if self.node_globals && id == self.entry {
      // Same first line, so error positions in the entry still match the file.
      let source = std::fs::read_to_string(id)?;
      return Ok(Some(HookLoadOutput {
        code: format!("import \"singlepage:node-globals\";{source}").into(),
        module_type: Some(module_type_for(id)),
        ..Default::default()
      }));
    }
    Ok(None)
  }

  async fn module_parsed(&self, _ctx: &PluginContext, info: Arc<ModuleInfo>, _m: &NormalModule) -> HookNoopReturn {
    let id = info.id.as_str();
    if Path::new(id).is_absolute() {
      self.inputs.lock().unwrap().push(id.to_string());
    }
    Ok(())
  }

  fn register_hook_usage(&self) -> HookUsage {
    HookUsage::ResolveId | HookUsage::Load | HookUsage::ModuleParsed
  }
}

fn site_options(project: &Path, entry: &Path) -> BundlerOptions {
  BundlerOptions {
    input: Some(vec![InputItem { name: None, import: entry.to_string_lossy().into_owned() }]),
    cwd: Some(project.to_path_buf()),
    platform: Some(Platform::Browser),
    format: Some(OutputFormat::Esm),
    code_splitting: Some(CodeSplittingMode::Bool(false)),
    define: Some([("process.env.NODE_ENV".to_string(), "\"production\"".to_string())].into_iter().collect()),
    tsconfig: Some(TsConfig::Auto(true)),
    // Bun drops JSDoc/ordinary comments and keeps legal + annotations; match it.
    comments: Some(CommentsOptions { legal: true, annotation: true, jsdoc: false }),
    ..Default::default()
  }
}

/// Bundle one entry (project-relative path) into a single sandbox-ready ES module.
pub async fn bundle_entry(rel: &str, project: &Path) -> Result<Built, String> {
  let plain = build_site(rel, project, false).await?;
  // Only if the output uses the global Buffer, build again with the Node-globals shim.
  if !has_word(&plain.code, "Buffer") {
    return Ok(plain);
  }
  build_site(rel, project, true).await
}

async fn build_site(rel: &str, project: &Path, node_globals: bool) -> Result<Built, String> {
  let entry = project.join(rel);
  let inputs = Arc::new(Mutex::new(Vec::new()));
  let guard = SandboxGuard { entry: entry.to_string_lossy().into_owned(), root: project.to_path_buf(), node_globals, inputs: inputs.clone() };
  let mut built = core::build(site_options(project, &entry), vec![Plugin::new_shared(guard)], project).await?;
  let mut inputs = std::mem::take(&mut *inputs.lock().unwrap());
  inputs.sort();
  inputs.dedup();
  built.inputs = inputs;
  built.code = format!("// Bundled by singlepage from {rel}\n{}", built.code);
  Ok(built)
}

fn has_word(code: &str, word: &str) -> bool {
  let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
  code.match_indices(word).any(|(i, _)| {
    !code[..i].chars().next_back().is_some_and(is_ident) && !code[i + word.len()..].chars().next().is_some_and(is_ident)
  })
}

/// The sandbox runtime (src/sandbox-runtime/index.js) as an IIFE, like sandbox.ts buildRuntime().
pub async fn bundle_runtime(entry: &Path) -> Result<Built, String> {
  let root: PathBuf = entry.parent().unwrap().to_path_buf();
  let options = BundlerOptions {
    input: Some(vec![InputItem { name: None, import: entry.to_string_lossy().into_owned() }]),
    cwd: Some(root.clone()),
    platform: Some(Platform::Browser),
    format: Some(OutputFormat::Iife),
    define: Some([("process.env.NODE_ENV".to_string(), "\"production\"".to_string())].into_iter().collect()),
    ..Default::default()
  };
  core::build(options, vec![], &root).await
}

pub fn polyfill_sizes() -> Vec<(&'static str, usize)> {
  POLYFILL_CODE.iter().map(|(n, c)| (*n, c.len())).collect()
}
