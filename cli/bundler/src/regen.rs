//! Generator for the checked-in artifacts the crate embeds (`generated/`) and
//! `THIRD_PARTY_NOTICES`. Not part of the bundler's API: used by
//! `examples/regenerate.rs` and the staleness tests (`tests/artifacts.rs`).
//!
//! - `generated/polyfills/<name>.js`: each Node polyfill pre-bundled into one
//!   CommonJS module from `polyfills/node_modules` (`npm ci --prefix
//!   cli/bundler/polyfills`). Built-ins a polyfill imports (stream ->
//!   buffer, events, util, ...) stay `require("node:x")`, so at site-bundle
//!   time they resolve through the guard again and every polyfill is included
//!   at most once per bundle (one Buffer class, one EventEmitter). CommonJS
//!   output keeps those as real requires; ESM output would turn them into a
//!   throwing `__require` shim.
//! - `generated/shims/*.js`: the shims from `src/bundle-shims.ts` (the single
//!   source while the Bun CLI exists), extracted verbatim.
//! - `THIRD_PARTY_NOTICES`: name, version, licence and licence text of every
//!   npm package whose code is in a polyfill, from the lockfile and the
//!   installed packages.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use rolldown::{BundlerOptions, InputItem, OutputFormat, Platform, RawMinifyOptions};
use rolldown_common::{ModuleInfo, NormalModule};
use rolldown_plugin::{
    HookNoopReturn, HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin,
    PluginContext,
};
use serde_json::Value;

use crate::builtins::{POLYFILL_SOURCES, builtin_name};

/// Licences that need no special handling beyond attribution.
const PERMISSIVE: &[&str] = &[
    "MIT",
    "ISC",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "Zlib",
    "Apache-2.0",
];

/// One generated file: path relative to the crate directory, and contents.
pub struct Artifact {
    pub path: PathBuf,
    pub contents: String,
}

/// The polyfilled built-ins, in `generated/polyfills/<name>.js`.
pub fn polyfill_names() -> Vec<&'static str> {
    POLYFILL_SOURCES.iter().map(|(n, _)| *n).collect()
}

/// Generated files that are not polyfills (and need no node_modules).
pub fn shim_artifacts(repo: &Path) -> Result<Vec<Artifact>, String> {
    let ts_path = repo.join("src/bundle-shims.ts");
    let ts =
        std::fs::read_to_string(&ts_path).map_err(|e| format!("{}: {e}", ts_path.display()))?;
    Ok(vec![
        Artifact {
            path: "generated/shims/node-crypto.js".into(),
            contents: ts_template(&ts, "NODE_CRYPTO_SHIM")?,
        },
        Artifact {
            path: "generated/shims/node-globals.js".into(),
            contents: ts_template(&ts, "NODE_GLOBALS_SHIM")?,
        },
    ])
}

/// The value of `export const NAME = String.raw\`...\`;` or `` `...` `` in
/// bundle-shims.ts. A plain template must contain no escapes or
/// substitutions, so its text is its value.
fn ts_template(ts: &str, name: &str) -> Result<String, String> {
    let decl = format!("export const {name} = ");
    let start = ts
        .find(&decl)
        .ok_or_else(|| format!("bundle-shims.ts: no `{decl}`"))?
        + decl.len();
    let rest = &ts[start..];
    let (raw, body) = if let Some(b) = rest.strip_prefix("String.raw`") {
        (true, b)
    } else if let Some(b) = rest.strip_prefix('`') {
        (false, b)
    } else {
        return Err(format!("bundle-shims.ts: {name} is not a template literal"));
    };
    let end = body
        .find("`;\n")
        .ok_or_else(|| format!("bundle-shims.ts: {name} has no closing \"`;\""))?;
    let text = &body[..end];
    if text.contains("${") || (!raw && text.contains('\\')) {
        return Err(format!(
            "bundle-shims.ts: {name} uses escapes or substitutions; extend regen.rs to evaluate them"
        ));
    }
    Ok(text.to_string())
}

#[derive(Debug)]
struct ExternalBuiltins {
    inputs: Arc<Mutex<Vec<PathBuf>>>,
}

impl Plugin for ExternalBuiltins {
    fn name(&self) -> Cow<'static, str> {
        "singlepage-prebuild-external-builtins".into()
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        // "buffer/" (trailing slash) is the browserify idiom for "the npm
        // package, not the built-in", so only exact built-in names are external.
        if args.is_entry {
            return Ok(None);
        }
        Ok(
            builtin_name(args.specifier).map(|name| HookResolveIdOutput {
                id: format!("node:{name}").into(),
                external: Some(true.into()),
                ..Default::default()
            }),
        )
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
        HookUsage::ResolveId | HookUsage::ModuleParsed
    }
}

/// Every artifact: the polyfills (pre-bundled from `<crate>/polyfills/node_modules`),
/// the shims and THIRD_PARTY_NOTICES.
pub fn all_artifacts(crate_dir: &Path, repo: &Path) -> Result<Vec<Artifact>, String> {
    let polyfills = crate_dir.join("polyfills");
    if !polyfills.join("node_modules").is_dir() {
        return Err(format!(
            "{} is missing: run `npm ci --prefix cli/bundler/polyfills` first",
            polyfills.join("node_modules").display()
        ));
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut packages = BTreeMap::new(); // package dir -> polyfills using it
    for (name, spec) in POLYFILL_SOURCES {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let options = BundlerOptions {
            input: Some(vec![InputItem {
                name: None,
                import: spec.to_string(),
            }]),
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
        let plugin = ExternalBuiltins {
            inputs: inputs.clone(),
        };
        let code = rt
            .block_on(crate::build::build(
                options,
                vec![Plugin::new_shared(plugin)],
                &polyfills,
            ))
            .map_err(|e| format!("pre-bundling polyfill {name} ({spec}) failed:\n{e}"))?;
        for input in inputs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            if let Some(dir) = package_dir(input) {
                packages.entry(dir).or_insert_with(Vec::new).push(*name);
            }
        }
        out.push(Artifact {
            path: format!("generated/polyfills/{name}.js").into(),
            contents: code,
        });
    }
    out.extend(shim_artifacts(repo)?);
    out.push(Artifact {
        path: "THIRD_PARTY_NOTICES".into(),
        contents: notices(&polyfills, &packages)?,
    });
    Ok(out)
}

/// `/x/node_modules/a/node_modules/@s/b/lib/c.js` -> `/x/node_modules/a/node_modules/@s/b`.
fn package_dir(file: &Path) -> Option<PathBuf> {
    let s = file.to_str()?;
    let i = s.rfind("/node_modules/")? + "/node_modules/".len();
    let rest = &s[i..];
    let mut parts = rest.splitn(3, '/');
    let first = parts.next()?;
    let len = if first.starts_with('@') {
        first.len() + 1 + parts.next()?.len()
    } else {
        first.len()
    };
    Some(PathBuf::from(&s[..i + len]))
}

fn notices(polyfills: &Path, packages: &BTreeMap<PathBuf, Vec<&str>>) -> Result<String, String> {
    let lock_path = polyfills.join("package-lock.json");
    let lock: Value = std::fs::read_to_string(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))
        .and_then(|t| {
            serde_json::from_str(&t).map_err(|e| format!("{}: {e}", lock_path.display()))
        })?;
    let mut entries = Vec::new();
    for (dir, used_by) in packages {
        let key = dir
            .strip_prefix(polyfills)
            .map_err(|_| format!("{} is outside polyfills/", dir.display()))?
            .to_string_lossy()
            .into_owned();
        let locked = &lock["packages"][&key];
        let version = locked["version"]
            .as_str()
            .ok_or_else(|| format!("package-lock.json has no version for {key}"))?;
        let manifest: Value = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        // The lockfile copies `license`; older packages only have the legacy
        // `licenses: [{type}]` array in their package.json.
        let license = match locked["license"].as_str() {
            Some(l) => l.to_string(),
            None => manifest["licenses"]
                .as_array()
                .map(|ls| {
                    let types: Vec<&str> = ls.iter().filter_map(|l| l["type"].as_str()).collect();
                    types.join(" OR ")
                })
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| "UNKNOWN".into()),
        };
        let name = manifest["name"].as_str().unwrap_or(&key).to_string();
        if manifest["version"].as_str() != Some(version) {
            return Err(format!(
                "{key}: installed version differs from package-lock.json ({version}): run `npm ci --prefix cli/bundler/polyfills`"
            ));
        }
        let text = license_text(dir)
            .ok_or_else(|| format!("{name}@{version}: no LICENSE file in the package"))?;
        let mut used_by = used_by.clone();
        used_by.sort_unstable();
        used_by.dedup();
        entries.push((name, version.to_string(), license, used_by, text));
    }
    entries.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    entries.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

    let mut out = String::from(
        "Third-party notices for the Node.js polyfills embedded in singlepage-bundler\n\
         \n\
         Generated by `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate` from\n\
         cli/bundler/polyfills/package-lock.json. Do not edit.\n",
    );
    let unusual: Vec<String> = entries
        .iter()
        .filter(|e| !is_permissive(&e.2))
        .map(|e| format!("{}@{} ({})", e.0, e.1, e.2))
        .collect();
    if !unusual.is_empty() {
        let _ = write!(
            out,
            "\nLicences other than {}: {}\n",
            PERMISSIVE.join(", "),
            unusual.join(", ")
        );
    } else {
        let _ = writeln!(out, "\nAll licences are {}.", PERMISSIVE.join(", "));
    }
    let _ = writeln!(out, "\nPackages ({}):", entries.len());
    for (name, version, license, used_by, _) in &entries {
        let _ = writeln!(
            out,
            "  {name}@{version} ({license}), in: {}",
            used_by.join(", ")
        );
    }
    for (name, version, license, _, text) in &entries {
        let _ = write!(
            out,
            "\n{}\n{name}@{version} ({license})\n{}\n\n{}\n",
            "=".repeat(78),
            "=".repeat(78),
            text.trim_end()
        );
    }
    Ok(out)
}

/// An SPDX expression made only of permissive licences (`(MIT AND Zlib)`).
fn is_permissive(expr: &str) -> bool {
    expr.replace(['(', ')'], " ")
        .split_whitespace()
        .filter(|t| !matches!(*t, "AND" | "OR"))
        .all(|t| PERMISSIVE.contains(&t))
}

fn license_text(dir: &Path) -> Option<String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    let n = n.to_ascii_lowercase();
                    n.starts_with("license") || n.starts_with("licence") || n.starts_with("copying")
                })
        })
        .collect();
    files.sort();
    if let Some(file) = files.first() {
        let text = std::fs::read_to_string(file).ok()?;
        return Some(text.replace("\r\n", "\n"));
    }
    // Some packages carry the licence only in the README's "License" section.
    let readme = ["README.md", "readme.md", "Readme.md", "README.markdown"]
        .iter()
        .find_map(|f| std::fs::read_to_string(dir.join(f)).ok())?
        .replace("\r\n", "\n");
    let mut lines = readme.lines().peekable();
    lines.find(|l| {
        let title = l.trim_start_matches('#').trim().to_ascii_lowercase();
        matches!(title.as_str(), "license" | "licence")
    })?;
    // A setext heading's underline.
    lines.next_if(|l| !l.is_empty() && l.chars().all(|c| c == '-' || c == '='));
    let section: Vec<&str> = lines.take_while(|l| !l.starts_with('#')).collect();
    let text = section.join("\n").trim().to_string();
    (!text.is_empty()).then(|| format!("(from the package's README)\n\n{text}"))
}
