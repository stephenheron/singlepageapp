//! The Rolldown plugin that maps Node built-ins onto the sandbox: shims,
//! polyfills, empty modules, and build errors for what can't work there. For
//! browser code it keeps only the polyfills and leaves URL imports alone.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use rolldown::ModuleType;
use rolldown_common::{ImportKind, ModuleInfo, NormalModule};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookNoopReturn, HookResolveIdArgs,
    HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext, PluginHookMeta,
    PluginOrder, SharedLoadPluginContext,
};

use crate::builtins::{
    EMPTY_BUILTINS, NODE_CRYPTO_SHIM, NODE_GLOBALS_SHIM, alias, builtin_name, polyfill, unavailable,
};

const SHIM_CRYPTO: &str = "\0sp-shim:node-crypto";
const SHIM_GLOBALS: &str = "\0sp-shim:node-globals";
const POLYFILL_PREFIX: &str = "\0sp-polyfill:";
const EMPTY_PREFIX: &str = "\0sp-empty:";
pub(crate) const NODE_GLOBALS_SPECIFIER: &str = "singlepage:node-globals";
/// The module the CLI's `singlepage.d.ts` declares: types only, so an import
/// of it that survives type stripping is an empty module.
const TYPES_SPECIFIER: &str = "singlepage";

/// State shared by the (up to two) builds of one `bundle_entry` call.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    /// Package directory -> the keys of its package.json `browser` object
    /// (`None`: no package.json there, keep walking up).
    browser_keys: Mutex<HashMap<PathBuf, Option<Arc<HashSet<String>>>>>,
}

impl Shared {
    /// Does the importer's nearest package.json `browser` object have a key for `spec`?
    fn browser_field_maps(&self, importer: &str, spec: &str) -> bool {
        let mut cache = self.browser_keys.lock().unwrap_or_else(|e| e.into_inner());
        let mut dir = Path::new(importer).parent();
        while let Some(d) = dir {
            let keys = cache
                .entry(d.to_path_buf())
                .or_insert_with(|| read_browser_keys(d));
            if let Some(keys) = keys {
                return keys.contains(spec);
            }
            dir = d.parent();
        }
        false
    }
}

fn read_browser_keys(dir: &Path) -> Option<Arc<HashSet<String>>> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let keys = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|json| {
            json.get("browser")
                .and_then(|b| b.as_object())
                .map(|b| b.keys().cloned().collect())
        })
        .unwrap_or_default();
    Some(Arc::new(keys))
}

/// Where the bundle will run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    /// The server's sandbox (`server/`, `cron/`).
    Sandbox,
    /// A visitor's browser (`client/`).
    Browser,
}

#[derive(Debug)]
pub(crate) struct SandboxGuard {
    pub(crate) entry: String,
    pub(crate) root: PathBuf,
    pub(crate) target: Target,
    /// Prepend the Node-globals shim import to the entry.
    pub(crate) node_globals: bool,
    pub(crate) shared: Arc<Shared>,
    /// Every real file parsed (tree-shaken ones too), for rebuild-on-change.
    pub(crate) inputs: Arc<Mutex<Vec<PathBuf>>>,
}

fn virtual_id(id: String) -> HookResolveIdReturn {
    Ok(Some(HookResolveIdOutput {
        id: id.into(),
        ..Default::default()
    }))
}

pub(crate) fn module_type_for(path: &str) -> ModuleType {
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

    /// Browser code: a URL or absolute-path import is the browser's to load
    /// (`/__inject.js`, a CDN module); a Node built-in is its polyfill when
    /// there is one, else an empty module for a package (which may only use
    /// it on a Node-only path) and a build error for the site's own code. A
    /// stylesheet import is a build error.
    fn resolve_for_browser(&self, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
        let spec = args.specifier;
        let Some(importer) = args.importer else {
            return Ok(None); // the entry itself
        };
        if spec.starts_with('/') || spec.starts_with("https://") || spec.starts_with("http://") {
            return Ok(Some(HookResolveIdOutput {
                id: spec.into(),
                external: Some(true.into()),
                ..Default::default()
            }));
        }
        // Rolldown doesn't bundle stylesheets (its own error for one is the
        // file's text and a link to an issue).
        if [".css", ".scss", ".sass", ".less"]
            .iter()
            .any(|ext| spec.ends_with(ext))
        {
            anyhow::bail!(
                "{}: \"{spec}\" can't be imported: stylesheets aren't bundled. Put it in public/ and link it from the page",
                self.rel(importer)
            );
        }
        let is_virtual = importer.starts_with('\0');
        let from_package = is_virtual
            || importer.contains("/node_modules/")
            || importer.contains("\\node_modules\\");
        let builtin = match builtin_name(spec) {
            Some(name) => name,
            None if spec == "bun" || spec.starts_with("bun:") => spec,
            None => return Ok(None),
        };
        if from_package && !is_virtual && self.shared.browser_field_maps(importer, spec) {
            return Ok(None);
        }
        let name = alias(builtin);
        if polyfill(name).is_some() {
            return virtual_id(format!("{POLYFILL_PREFIX}{name}"));
        }
        if from_package {
            return virtual_id(format!("{EMPTY_PREFIX}{name}"));
        }
        anyhow::bail!(
            "{}: \"{spec}\" isn't available in client code (it runs in the browser)",
            self.rel(importer)
        )
    }
}

impl Plugin for SandboxGuard {
    fn name(&self) -> Cow<'static, str> {
        "singlepage-sandbox-guard".into()
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if args.specifier == TYPES_SPECIFIER {
            return virtual_id(format!("{EMPTY_PREFIX}{TYPES_SPECIFIER}"));
        }
        if self.target == Target::Browser {
            return self.resolve_for_browser(args);
        }
        let spec = args.specifier;
        // node:crypto -> host-backed shim, for packages too.
        if spec == "crypto" || spec == "node:crypto" {
            return virtual_id(SHIM_CRYPTO.into());
        }
        if spec == NODE_GLOBALS_SPECIFIER {
            return virtual_id(SHIM_GLOBALS.into());
        }
        let importer = args.importer.unwrap_or_default();
        let is_virtual = importer.starts_with('\0');
        let from_package = is_virtual
            || importer.contains("/node_modules/")
            || importer.contains("\\node_modules\\");
        if spec == "bun" || spec.starts_with("bun:") {
            if from_package {
                return Ok(None); // same as Bun: left to fail resolution
            }
            anyhow::bail!(
                "{}: \"{spec}\" isn't available in server code (it runs in a sandbox, not Bun)",
                self.rel(importer)
            );
        }
        let Some(name) = builtin_name(spec) else {
            return Ok(None);
        };
        if !from_package && let Some(reason) = unavailable(name) {
            anyhow::bail!(
                "{}: \"{spec}\" isn't available in server code ({reason})",
                self.rel(importer)
            );
        }
        // A package's own `browser` field wins (e.g. iconv-lite: {"stream": false}),
        // as in Bun: defer to Rolldown's resolver, which applies the alias.
        if from_package && !is_virtual && self.shared.browser_field_maps(importer, spec) {
            return Ok(None);
        }
        let name = alias(name);
        if polyfill(name).is_some() {
            return virtual_id(format!("{POLYFILL_PREFIX}{name}"));
        }
        if EMPTY_BUILTINS.contains(&name) {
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
        Some(PluginHookMeta {
            order: Some(PluginOrder::Pre),
        })
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let id = args.id;
        let js = |code: &str| {
            Ok(Some(HookLoadOutput {
                code: code.into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }))
        };
        if id == SHIM_CRYPTO {
            return js(NODE_CRYPTO_SHIM);
        }
        if id == SHIM_GLOBALS {
            return js(NODE_GLOBALS_SHIM);
        }
        if let Some(name) = id.strip_prefix(POLYFILL_PREFIX) {
            return js(polyfill(name).unwrap_or_default());
        }
        if id.starts_with(EMPTY_PREFIX) {
            return js("module.exports = {};");
        }
        if self.node_globals && id == self.entry {
            // Same first line, so error positions in the entry still match the file.
            let source = std::fs::read_to_string(id)?;
            return Ok(Some(HookLoadOutput {
                code: format!("import \"{NODE_GLOBALS_SPECIFIER}\";{source}").into(),
                module_type: Some(module_type_for(id)),
                ..Default::default()
            }));
        }
        Ok(None)
    }

    async fn module_parsed(
        &self,
        _ctx: &PluginContext,
        info: Arc<ModuleInfo>,
        _module: &NormalModule,
    ) -> HookNoopReturn {
        let id = info.id.as_str();
        if Path::new(id).is_absolute() {
            self.inputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(PathBuf::from(id));
        }
        Ok(())
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::ModuleParsed
    }
}
