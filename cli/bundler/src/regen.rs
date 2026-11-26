//! Generator for the checked-in JavaScript artifacts built with Rolldown, and
//! their third-party notices. Not part of the bundler's API: used by
//! `examples/regenerate.rs` and the staleness tests (`tests/artifacts.rs`).
//! Paths are relative to the repo root.
//!
//! Polyfills (needs `npm ci --prefix cli/bundler/polyfills`):
//!
//! - `cli/bundler/generated/polyfills/<name>.js`: each Node polyfill
//!   pre-bundled into one CommonJS module from `polyfills/node_modules`.
//!   Built-ins a polyfill imports (stream -> buffer, events, util, ...) stay
//!   `require("node:x")`, so at site-bundle time they resolve through the
//!   guard again and every polyfill is included at most once per bundle (one
//!   Buffer class, one EventEmitter). CommonJS output keeps those as real
//!   requires; ESM output would turn them into a throwing `__require` shim.
//! - `cli/bundler/THIRD_PARTY_NOTICES`.
//!
//! The sandbox runtime (needs `npm ci --prefix crates/sandbox/runtime`):
//!
//! - `crates/sandbox/src/js/sandbox-runtime.js`: `crates/sandbox/runtime/index.js`
//!   and its npm polyfills as one IIFE script, which the sandbox crate embeds
//!   and evaluates into every context. Its first line records
//!   [`runtime_inputs_digest`] of the sources, which the sandbox crate's own
//!   tests check without Rolldown (the server workspace can't depend on it).
//! - `crates/sandbox/THIRD_PARTY_NOTICES`.
//!
//! Each notices file lists the name, version, licence and licence text of
//! every npm package whose code is in the artifacts, from the lockfile and the
//! installed packages.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use rolldown::{
    BundlerOptions, CodeSplittingMode, InputItem, OutputFormat, Platform, RawMinifyOptions,
};
use rolldown_common::{ModuleInfo, ModuleType, NormalModule};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookNoopReturn, HookResolveIdArgs,
    HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext,
    SharedLoadPluginContext,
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

/// One generated file: path relative to the repo root, and contents.
pub struct Artifact {
    pub path: PathBuf,
    pub contents: String,
}

/// The polyfilled built-ins, in `generated/polyfills/<name>.js`.
pub fn polyfill_names() -> Vec<&'static str> {
    POLYFILL_SOURCES.iter().map(|(n, _)| *n).collect()
}

/// Records every file a build parses (for the notices), for the polyfills
/// keeps Node built-ins external, and for the runtime minifies the
/// `*.lazy.js` sources it embeds as text.
#[derive(Debug)]
struct Prebuild {
    external_builtins: bool,
    minify_lazy: bool,
    inputs: Arc<Mutex<Vec<PathBuf>>>,
}

impl Plugin for Prebuild {
    fn name(&self) -> Cow<'static, str> {
        "singlepage-prebuild".into()
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        // "buffer/" (trailing slash) is the browserify idiom for "the npm
        // package, not the built-in", so only exact built-in names are external.
        if args.is_entry || !self.external_builtins {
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

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        if !self.minify_lazy || !args.id.ends_with(".lazy.js") {
            return Ok(None);
        }
        let source = std::fs::read_to_string(args.id)?;
        let code = minify_expression(&source).map_err(|e| anyhow::anyhow!("{}: {e}", args.id))?;
        Ok(Some(HookLoadOutput {
            code: code.into(),
            module_type: Some(ModuleType::Text),
            ..Default::default()
        }))
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::ModuleParsed | HookUsage::Load
    }
}

/// A `*.lazy.js` source (one JavaScript expression, evaluated by the runtime
/// with an indirect eval) minified like the rest of the runtime: comments and
/// whitespace dropped, local names mangled, function and class names kept.
fn minify_expression(source: &str) -> Result<String, String> {
    use oxc_allocator::Allocator;
    use oxc_codegen::{Codegen, CodegenOptions};
    use oxc_minifier::{MangleOptions, MangleOptionsKeepNames, Minifier, MinifierOptions};
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    // As a module's default export, so the minifier keeps the expression.
    const PREFIX: &str = "export default ";
    let wrapped = format!("{PREFIX}{source}");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::mjs()).parse();
    if let Some(e) = parsed.diagnostics.first() {
        return Err(format!("does not parse: {e}"));
    }
    let mut program = parsed.program;
    let options = MinifierOptions {
        mangle: Some(MangleOptions {
            keep_names: MangleOptionsKeepNames {
                function: true,
                class: true,
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let ret = Minifier::new(options).minify(&allocator, &mut program);
    let code = Codegen::new()
        .with_options(CodegenOptions::minify())
        .with_scoping(ret.scoping)
        .with_private_member_mappings(ret.class_private_mappings)
        .build(&program)
        .code;
    code.trim_end()
        .strip_prefix(PREFIX.trim_end())
        .map(|c| c.trim_start().strip_suffix(';').unwrap_or(c).to_owned())
        .ok_or_else(|| format!("unexpected minifier output: {code:.80}"))
}

fn require_installed(dir: &Path, repo: &Path) -> Result<(), String> {
    if dir.join("node_modules").is_dir() {
        return Ok(());
    }
    let rel = dir.strip_prefix(repo).unwrap_or(dir);
    Err(format!(
        "{}/node_modules is missing: run `npm ci --prefix {}` first",
        rel.display(),
        rel.display()
    ))
}

/// Module ids are canonical paths, so the directories they are compared with
/// must be too.
fn canonical(dir: &Path) -> Result<PathBuf, String> {
    dir.canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

/// One build of `options`; returns the code and the files it parsed.
fn prebuild(
    rt: &tokio::runtime::Runtime,
    options: BundlerOptions,
    external_builtins: bool,
    root: &Path,
) -> Result<(String, Vec<PathBuf>), String> {
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let plugin = Prebuild {
        external_builtins,
        minify_lazy: !external_builtins,
        inputs: inputs.clone(),
    };
    let code = rt.block_on(crate::build::build(
        options,
        vec![Plugin::new_shared(plugin)],
        root,
    ))?;
    let inputs = std::mem::take(&mut *inputs.lock().unwrap_or_else(|e| e.into_inner()));
    Ok((code, inputs))
}

fn defines<C: FromIterator<(String, String)>>(pairs: &[(&str, &str)]) -> Option<C> {
    Some(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// The polyfills (pre-bundled from `cli/bundler/polyfills/node_modules`) and
/// `cli/bundler/THIRD_PARTY_NOTICES`.
pub fn polyfill_artifacts(repo: &Path) -> Result<Vec<Artifact>, String> {
    let repo = &canonical(repo)?;
    let polyfills = repo.join("cli/bundler/polyfills");
    require_installed(&polyfills, repo)?;
    let rt = runtime()?;
    let mut out = Vec::new();
    let mut packages = BTreeMap::new(); // package dir -> polyfills using it
    for (name, spec) in POLYFILL_SOURCES {
        let options = BundlerOptions {
            input: Some(vec![InputItem {
                name: None,
                import: spec.to_string(),
            }]),
            cwd: Some(polyfills.clone()),
            platform: Some(Platform::Browser),
            format: Some(OutputFormat::Cjs),
            minify: Some(RawMinifyOptions::Bool(true)),
            define: defines(&[
                ("process.env.NODE_DEBUG", "false"),
                ("process.env.READABLE_STREAM", "'enable'"),
                ("global", "globalThis"),
            ]),
            ..Default::default()
        };
        let (code, inputs) = prebuild(&rt, options, true, &polyfills)
            .map_err(|e| format!("pre-bundling polyfill {name} ({spec}) failed:\n{e}"))?;
        for input in &inputs {
            if let Some(dir) = package_dir(input) {
                packages.entry(dir).or_insert_with(Vec::new).push(*name);
            }
        }
        out.push(Artifact {
            path: format!("cli/bundler/generated/polyfills/{name}.js").into(),
            contents: code,
        });
    }
    out.push(Artifact {
        path: "cli/bundler/THIRD_PARTY_NOTICES".into(),
        contents: notices(
            "the Node.js polyfills embedded in singlepage-bundler",
            "cli/bundler/polyfills",
            &polyfills,
            &packages,
        )?,
    });
    Ok(out)
}

/// The sandbox runtime source directory, relative to the repo root.
pub const RUNTIME_DIR: &str = "crates/sandbox/runtime";

/// The sandbox runtime (`crates/sandbox/src/js/sandbox-runtime.js`, built from
/// `crates/sandbox/runtime/` and its `node_modules`) and
/// `crates/sandbox/THIRD_PARTY_NOTICES`.
pub fn runtime_artifacts(repo: &Path) -> Result<Vec<Artifact>, String> {
    let repo = &canonical(repo)?;
    let dir = repo.join(RUNTIME_DIR);
    require_installed(&dir, repo)?;
    let rt = runtime()?;
    let options = BundlerOptions {
        input: Some(vec![InputItem {
            name: None,
            import: "./index.js".into(),
        }]),
        cwd: Some(dir.clone()),
        platform: Some(Platform::Browser),
        format: Some(OutputFormat::Iife),
        // Parsed again into every new context: minified, a context builds as
        // fast as with Bun's unminified bundle did and idles ~10% smaller.
        // keep_names: classes and functions keep their `name` (site code and
        // packages check `x.constructor.name`).
        minify: Some(RawMinifyOptions::Bool(true)),
        keep_names: Some(true),
        code_splitting: Some(CodeSplittingMode::Bool(false)),
        define: defines(&[("process.env.NODE_ENV", "\"production\"")]),
        // `*.lazy.js` sources are imported as text and compiled by the
        // runtime on first use (`crypto.subtle`), not in every context.
        module_types: Some([("lazy.js".into(), ModuleType::Text)].into_iter().collect()),
        ..Default::default()
    };
    let (code, inputs) = prebuild(&rt, options, false, &dir)
        .map_err(|e| format!("building the sandbox runtime failed:\n{e}"))?;
    let mut packages = BTreeMap::new();
    for input in &inputs {
        if let Some(pkg) = package_dir(input) {
            packages.entry(pkg).or_insert_with(Vec::new).push("runtime");
        }
    }
    let header = format!(
        "// @generated from {RUNTIME_DIR} (inputs sha256:{}) by\n\
         // `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`. Do not edit.\n",
        runtime_inputs_digest(&dir)?
    );
    Ok(vec![
        Artifact {
            path: "crates/sandbox/src/js/sandbox-runtime.js".into(),
            contents: header + &code,
        },
        Artifact {
            path: "crates/sandbox/THIRD_PARTY_NOTICES".into(),
            contents: notices(
                "the JavaScript packages in the sandbox runtime embedded in singlepage-server",
                RUNTIME_DIR,
                &dir,
                &packages,
            )?,
        },
    ])
}

/// SHA-256 (hex) over the files directly in `dir` (the runtime's sources,
/// `package.json` and `package-lock.json`; not `node_modules`), in name order,
/// each as `name\0len\0contents`. Kept identical to the sandbox crate's
/// `tests/artifact.rs`, which recomputes it to catch a source edited without
/// regenerating.
pub fn runtime_inputs_digest(dir: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    let mut h = Sha256::new();
    for f in &files {
        let bytes = std::fs::read(f).map_err(|e| format!("{}: {e}", f.display()))?;
        let name = f
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        h.update(name.as_bytes());
        h.update(b"\0");
        h.update(bytes.len().to_string().as_bytes());
        h.update(b"\0");
        h.update(&bytes);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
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

fn notices(
    what: &str,
    rel_dir: &str,
    dir: &Path,
    packages: &BTreeMap<PathBuf, Vec<&str>>,
) -> Result<String, String> {
    let lock_path = dir.join("package-lock.json");
    let lock: Value = std::fs::read_to_string(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))
        .and_then(|t| {
            serde_json::from_str(&t).map_err(|e| format!("{}: {e}", lock_path.display()))
        })?;
    let mut entries = Vec::new();
    for (pkg, used_by) in packages {
        let key = pkg
            .strip_prefix(dir)
            .map_err(|_| format!("{} is outside {rel_dir}/", pkg.display()))?
            .to_string_lossy()
            .into_owned();
        let locked = &lock["packages"][&key];
        let version = locked["version"]
            .as_str()
            .ok_or_else(|| format!("package-lock.json has no version for {key}"))?;
        let manifest: Value = std::fs::read_to_string(pkg.join("package.json"))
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
                "{key}: installed version differs from package-lock.json ({version}): run `npm ci --prefix {rel_dir}`"
            ));
        }
        let text = license_text(pkg)
            .ok_or_else(|| format!("{name}@{version}: no LICENSE file in the package"))?;
        let mut used_by = used_by.clone();
        used_by.sort_unstable();
        used_by.dedup();
        entries.push((name, version.to_string(), license, used_by, text));
    }
    entries.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    entries.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

    let mut out = format!(
        "Third-party notices for {what}\n\
         \n\
         Generated by `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate` from\n\
         {rel_dir}/package-lock.json. Do not edit.\n",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_sources_minify_to_one_expression() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(RUNTIME_DIR);
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).expect("runtime dir") {
            let path = entry.expect("entry").path();
            if !path.to_string_lossy().ends_with(".lazy.js") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("source");
            let out =
                minify_expression(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                out.len() < source.len() * 2 / 3,
                "{}: {} of {}",
                path.display(),
                out.len(),
                source.len()
            );
            assert!(
                !out.contains("//") || out.contains("://"),
                "{}",
                path.display()
            );
            seen += 1;
        }
        assert!(seen >= 3);
        assert_eq!(
            minify_expression("(() => { const longName = 1; return longName; })").as_deref(),
            Ok("(()=>1)")
        );
    }
}
