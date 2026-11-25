//! Bundles single-page `server/` and `cron/` code with Rolldown: the Rust port
//! of `src/bundle.ts` (`bundleEntry`), used by the `singlepage` CLI.
//!
//! The server runs site code in a QuickJS sandbox whose module loader only
//! follows relative imports inside the site. So each entry file is bundled
//! locally — npm packages from the project's `node_modules` (browser
//! conditions), shared code from anywhere in the project, TypeScript, JSX —
//! into ONE self-contained ES module that is uploaded in place of the source.
//!
//! Node built-ins with pure-JS versions (buffer, path, events, ...) are
//! replaced by polyfills from maintained npm packages, pre-bundled and embedded
//! (`generated/`, see README.md); `node:crypto` becomes a shim over the
//! sandbox's host crypto. Built-ins that can't work in the sandbox fail the
//! build when the site's own code imports them.

mod build;
mod builtins;
mod guard;
#[doc(hidden)]
pub mod regen;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use rolldown::{
    BundlerOptions, CodeSplittingMode, CommentsOptions, InputItem, OutputFormat, Platform, TsConfig,
};
use rolldown_common::BundlerTransformOptions;
use rolldown_plugin::Plugin;

use crate::guard::{SandboxGuard, Shared};

/// Attribution for the npm packages embedded as polyfills (name, version,
/// licence and licence text), for the CLI to ship or print.
pub const THIRD_PARTY_NOTICES: &str = include_str!("../THIRD_PARTY_NOTICES");

/// Directories whose code is bundled; everything else syncs byte-for-byte.
pub const CODE_DIRS: [&str; 2] = ["server", "cron"];

const ENTRY_EXTS: [&str; 6] = [".mjs", ".js", ".jsx", ".ts", ".mts", ".tsx"];

fn entry_ext(rel: &str) -> Option<&'static str> {
    ENTRY_EXTS.into_iter().find(|ext| rel.ends_with(ext))
}

/// Is `rel` (project-relative, `/`-separated) a server/cron source file to bundle?
pub fn is_code_entry(rel: &str) -> bool {
    CODE_DIRS
        .iter()
        .any(|d| rel.strip_prefix(d).is_some_and(|r| r.starts_with('/')))
        && entry_ext(rel).is_some()
        && !rel.ends_with(".d.ts")
}

/// Where a bundled entry is uploaded: same path, always `.js`
/// (`server/hello.ts` -> `server/hello.js`).
pub fn bundled_path(rel: &str) -> String {
    match entry_ext(rel) {
        Some(ext) => format!("{}.js", &rel[..rel.len() - ext.len()]),
        None => rel.to_string(),
    }
}

/// A successful build.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// One self-contained ES module, starting `// Bundled by singlepage from <rel>`.
    pub code: String,
    /// Absolute paths of every project file the bundler read (the entry, its
    /// imports and the `node_modules` files they pulled in, including
    /// tree-shaken ones), sorted and deduplicated: rebuild when one changes.
    pub inputs: Vec<PathBuf>,
}

/// A failed build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleError {
    /// Human-readable, one line per problem, each `file:line:col: message`
    /// (1-based, path relative to the project) or `file: message` when there
    /// is no position.
    pub message: String,
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BundleError {}

impl From<String> for BundleError {
    fn from(message: String) -> Self {
        Self { message }
    }
}

/// Bundle one entry (`rel`, project-relative, `/`-separated) into a single
/// sandbox-ready ES module.
///
/// Blocking. It may be called from any thread, including from inside a tokio
/// runtime (the build runs on a fresh thread driving a crate-private
/// multi-threaded tokio runtime, so it never nests in the caller's), but it
/// blocks the calling thread for the build's duration (typically 5-30 ms), so
/// async callers should prefer `tokio::task::spawn_blocking`. Concurrent calls
/// are fine. A panic inside Rolldown is returned as a `BundleError`.
pub fn bundle_entry(rel: &str, project_dir: &Path) -> Result<Bundle, BundleError> {
    // Module ids, package detection and `inputs` all assume absolute paths.
    let project_dir = &std::path::absolute(project_dir)
        .map_err(|e| BundleError::from(format!("{}: {e}", project_dir.display())))?;
    std::thread::scope(|s| {
        s.spawn(|| runtime().block_on(bundle_entry_async(rel, project_dir)))
            .join()
            .unwrap_or_else(|panic| {
                let what = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                Err(BundleError::from(format!(
                    "{rel}: internal bundler error: {what}"
                )))
            })
    })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .thread_name("singlepage-bundler")
            .enable_all()
            .build()
            .expect("failed to start the bundler's tokio runtime")
    })
}

async fn bundle_entry_async(rel: &str, project_dir: &Path) -> Result<Bundle, BundleError> {
    let shared = Arc::new(Shared::default());
    // Build once; only if the result uses the global Buffer, build again with
    // the Node-globals shim (it adds ~50 KB that most handlers don't need).
    let plain = build_site(rel, project_dir, false, &shared).await?;
    if !has_word(&plain.code, "Buffer") {
        return Ok(plain);
    }
    build_site(rel, project_dir, true, &shared).await
}

/// JSX settings for `.jsx` files, which Rolldown compiles without tsconfig
/// options (TypeScript only applies a tsconfig to `.js`/`.jsx` with `allowJs`).
/// Bun applies the nearest tsconfig.json / jsconfig.json to them, so: the
/// nearest one from the entry's directory up to the project root, merged
/// exactly as Rolldown merges it for `.tsx` files. Rolldown still applies each
/// `.ts`/`.tsx` file's own tsconfig, but these explicit options win over its
/// JSX settings, so a nested tsconfig with different JSX settings than the
/// entry's is not honoured (Bun would honour it).
fn tsconfig_transform(project: &Path, entry: &Path) -> Option<BundlerTransformOptions> {
    let resolver = oxc_resolver::Resolver::new(oxc_resolver::ResolveOptions::default());
    let mut dir = entry.parent();
    while let Some(d) = dir {
        for name in ["tsconfig.json", "jsconfig.json"] {
            let path = d.join(name);
            if path.is_file() {
                // An invalid tsconfig is reported by Rolldown itself for TS files.
                let tsconfig = resolver.resolve_tsconfig(&path).ok()?;
                let (merged, _) = rolldown_common::merge_tsconfig(
                    BundlerTransformOptions::default(),
                    &tsconfig,
                    false,
                );
                return Some(merged);
            }
        }
        if d == project {
            break;
        }
        dir = d.parent();
    }
    None
}

fn site_options(project: &Path, entry: &Path) -> BundlerOptions {
    BundlerOptions {
        transform: tsconfig_transform(project, entry),
        input: Some(vec![InputItem {
            name: None,
            import: entry.to_string_lossy().into_owned(),
        }]),
        cwd: Some(project.to_path_buf()),
        platform: Some(Platform::Browser),
        format: Some(OutputFormat::Esm),
        code_splitting: Some(CodeSplittingMode::Bool(false)),
        define: Some(
            [(
                "process.env.NODE_ENV".to_string(),
                "\"production\"".to_string(),
            )]
            .into_iter()
            .collect(),
        ),
        tsconfig: Some(TsConfig::Auto(true)),
        // Bun drops JSDoc/ordinary comments and keeps legal + annotations; match it.
        comments: Some(CommentsOptions {
            legal: true,
            annotation: true,
            jsdoc: false,
        }),
        ..Default::default()
    }
}

async fn build_site(
    rel: &str,
    project: &Path,
    node_globals: bool,
    shared: &Arc<Shared>,
) -> Result<Bundle, BundleError> {
    let entry = project.join(rel);
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let guard = SandboxGuard {
        entry: entry.to_string_lossy().into_owned(),
        root: project.to_path_buf(),
        node_globals,
        shared: shared.clone(),
        inputs: inputs.clone(),
    };
    let code = build::build(
        site_options(project, &entry),
        vec![Plugin::new_shared(guard)],
        project,
    )
    .await?;
    let mut inputs = std::mem::take(&mut *inputs.lock().unwrap_or_else(|e| e.into_inner()));
    inputs.sort();
    inputs.dedup();
    Ok(Bundle {
        code: format!("// Bundled by singlepage from {rel}\n{code}"),
        inputs,
    })
}

/// `/\bword\b/`, as bundle.ts tests it (JS `\b`: ASCII letters, digits, `_`).
fn has_word(code: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    code.match_indices(word).any(|(i, _)| {
        !code[..i].chars().next_back().is_some_and(is_ident)
            && !code[i + word.len()..].chars().next().is_some_and(is_ident)
    })
}
