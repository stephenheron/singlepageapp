//! One Rolldown build to a single in-memory chunk, and diagnostics rendering.

use std::path::Path;

use rolldown::{BundlerBuilder, BundlerOptions};
use rolldown_common::Output;
use rolldown_error::{BatchedBuildDiagnostic, BuildDiagnostic, DiagnosticOptions, EventKind};
use rolldown_plugin::__inner::SharedPluginable;

/// Build `options` (with `plugins`) to one chunk's code. Error and warning
/// paths are shown relative to `root`.
pub(crate) async fn build(
    options: BundlerOptions,
    plugins: Vec<SharedPluginable>,
    root: &Path,
) -> Result<String, String> {
    let mut bundler = BundlerBuilder::default()
        .with_options(options)
        .with_plugins(plugins)
        .build()
        .map_err(|e| format_diagnostics(e, root))?;
    let result = bundler.generate().await;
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
    let mut chunks = out.assets.iter().filter_map(|o| match o {
        Output::Chunk(c) => Some(c.clone()),
        Output::Asset(_) => None,
    });
    let chunk = chunks.next().ok_or("build produced no output")?;
    if chunks.next().is_some() {
        return Err("build produced more than one chunk".into());
    }
    Ok(chunk.code.clone())
}

/// `file:line:col: message` per diagnostic (paths relative to `root`), like bundle.ts.
fn format_diagnostics(errors: BatchedBuildDiagnostic, root: &Path) -> String {
    let lines: Vec<String> = errors.into_vec().iter().map(|d| render(d, root)).collect();
    if lines.is_empty() {
        "build failed".into()
    } else {
        lines.join("\n")
    }
}

fn render(d: &BuildDiagnostic, root: &Path) -> String {
    let opts = DiagnosticOptions {
        cwd: root.to_path_buf(),
    };
    let message = match d.kind() {
        // Our guard's messages are complete (`file: message`, as Bun's). The
        // text is anyhow's Debug rendering: "plugin `x` threw an error\n\n
        // Caused by:\n    <ours>", maybe followed by a backtrace.
        EventKind::PluginError => {
            let text = d.to_message_with(&opts);
            let text = text
                .split("\n\nStack backtrace:")
                .next()
                .unwrap_or_default();
            let cause = text.split_once("Caused by:").map_or(text, |(_, c)| c);
            let lines: Vec<&str> = cause
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            return lines.join(" ");
        }
        // Bun's wording, rather than "Could not resolve 'x' in <importer>".
        EventKind::UnresolvedImport | EventKind::ResolveError if let Some(spec) = d.exporter() => {
            let bare = !(spec.starts_with('.') || spec.starts_with('/'));
            let hint = if bare {
                ". Maybe you need to \"npm install\" it?"
            } else {
                ""
            };
            format!("Could not resolve: \"{spec}\"{hint}")
        }
        _ => d.to_message_with(&opts),
    };
    // One line per diagnostic; the code frame and help text are left out.
    let message = message.lines().next().unwrap_or_default().trim();
    let diag = d.to_diagnostic_with(&opts);
    match diag.get_primary_location() {
        // Line 1-based, column 0-based UTF-16: Bun reports both 1-based.
        Some((file, line, col, _)) => {
            format!("{}:{}:{}: {message}", rel(&file, root), line, col + 1)
        }
        None => match d.id() {
            Some(id) if !id.starts_with('\0') => format!("{}: {message}", rel(&id, root)),
            _ => message.to_string(),
        },
    }
}

/// `path` relative to `root` when inside it (diagnostic files may already be relative).
fn rel(path: &str, root: &Path) -> String {
    Path::new(path)
        .strip_prefix(root)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}
