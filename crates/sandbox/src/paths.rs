//! Path rules: which files a site's scripts and imports may reach, and how a
//! `/__fn/<rest>` URL path maps to a script. All checks are lexical (like
//! node's `path.resolve`), on the site root as the host reports it.

use std::path::{Component, Path, PathBuf};

/// The site root as an absolute, lexically normalised path.
pub(crate) fn site_root(dir: &Path) -> PathBuf {
    let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    normalize(&abs)
}

/// Lexically resolve `.` and `..` (never above the filesystem root).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Top-level entries of a site root that no script or import may reach: the
/// site's databases, its preview slot and its release archive. (A preview's
/// root is the `preview` directory itself, so it can't reach its parent.)
const PRIVATE_ROOTS: [&str; 3] = ["data", "preview", ".releases"];

/// The absolute path of a site-relative script (leading slashes
/// ignored), or `None` if it resolves outside the site root or into one of
/// its [`PRIVATE_ROOTS`].
pub(crate) fn resolve_script(root: &Path, relpath: &str) -> Option<PathBuf> {
    if relpath.contains('\0') {
        return None;
    }
    let abs = normalize(&root.join(relpath.trim_start_matches('/')));
    let first = abs.strip_prefix(root).ok()?.components().next();
    let private = first.is_some_and(|c| {
        PRIVATE_ROOTS
            .iter()
            .any(|p| c.as_os_str() == std::ffi::OsStr::new(p))
    });
    (!private).then_some(abs)
}

/// `relative(siteRoot, abs)` with `/` separators.
fn relative_to(root: &Path, abs: &Path) -> String {
    let rel = abs.strip_prefix(root).unwrap_or(abs);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// `posix.dirname`.
fn dirname(p: &str) -> &str {
    match p.trim_end_matches('/').rfind('/') {
        Some(0) => "/",
        Some(i) => &p[..i],
        None => ".",
    }
}

/// The module normaliser: `requested` imported from module `base` (both
/// site-relative names) -> the site-relative name of the imported module, or the
/// error message the import fails with.
pub(crate) fn resolve_import(root: &Path, base: &str, requested: &str) -> Result<String, String> {
    if requested.starts_with('/') || !(requested.starts_with("./") || requested.starts_with("../"))
    {
        return Err(format!(
            "only relative module imports are allowed: {requested}"
        ));
    }
    let joined = format!("{}/{}", dirname(base), requested);
    match resolve_script(root, &joined) {
        Some(abs) => Ok(relative_to(root, &abs)),
        None => Err(format!("module path not allowed: {requested}")),
    }
}

/// Why [`fn_relpath`] refused a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FnPathError {
    /// Not valid percent-encoding / UTF-8. Answer 400.
    Malformed,
    /// Normalises outside `server/` (e.g. `/__fn/..%2fcron%2fjob`). Answer 404.
    OutsideServerDir,
}

/// Map a `/__fn` URL pathname (still percent-encoded, as `URL.pathname` gives it)
/// to the site-relative script it runs: `/__fn` and `/__fn/` -> `server/index.js`,
/// `/__fn/a/b` -> `server/a/b.js`, `/__fn/a/` -> `server/a/index.js`, with the
/// rest percent-decoded before mapping (so `/__fn/a%2Fb` -> `server/a/b.js`).
///
/// The result is lexically normalised and must stay inside `server/`: encoded
/// traversal such as `/__fn/..%2fcron%2fjob` is rejected.
pub fn fn_relpath(pathname: &str) -> Result<String, FnPathError> {
    let rest = if pathname == "/__fn" {
        ""
    } else {
        pathname
            .strip_prefix("/__fn/")
            .ok_or(FnPathError::OutsideServerDir)?
    };
    let mut rest = percent_decode(rest).ok_or(FnPathError::Malformed)?;
    if rest.is_empty() || rest.ends_with('/') {
        rest.push_str("index");
    }
    if rest.contains('\0') {
        return Err(FnPathError::OutsideServerDir);
    }
    let joined = format!("server/{rest}.js");
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    if parts.len() < 2 || parts[0] != "server" {
        return Err(FnPathError::OutsideServerDir);
    }
    Ok(parts.join("/"))
}

/// Percent-decode; `None` on a bad escape or invalid UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fn_paths() {
        let ok = |p: &str| fn_relpath(p).unwrap_or_else(|e| panic!("{p}: {e:?}"));
        assert_eq!(ok("/__fn"), "server/index.js");
        assert_eq!(ok("/__fn/"), "server/index.js");
        assert_eq!(ok("/__fn/hello"), "server/hello.js");
        assert_eq!(ok("/__fn/a/b"), "server/a/b.js");
        assert_eq!(ok("/__fn/a/"), "server/a/index.js");
        assert_eq!(ok("/__fn/a/b/c"), "server/a/b/c.js");
        assert_eq!(ok("/__fn/a%2Fb"), "server/a/b.js");
        assert_eq!(ok("/__fn/a%2F"), "server/a/index.js");
        assert_eq!(ok("/__fn/hello.js"), "server/hello.js.js");
        assert_eq!(ok("/__fn/sp%20ace"), "server/sp ace.js");
        assert_eq!(ok("/__fn/a%2F..%2Fb"), "server/b.js");
        assert_eq!(ok("/__fn/a//b"), "server/a/b.js");
        assert_eq!(
            fn_relpath("/__fn/..%2fcron%2fjob"),
            Err(FnPathError::OutsideServerDir)
        );
        assert_eq!(
            fn_relpath("/__fn/..%2f..%2fescape"),
            Err(FnPathError::OutsideServerDir)
        );
        assert_eq!(
            fn_relpath("/__fn/..%2fpublic%2fx"),
            Err(FnPathError::OutsideServerDir)
        );
        assert_eq!(
            fn_relpath("/__fn/..%2F"),
            Err(FnPathError::OutsideServerDir)
        );
        assert_eq!(fn_relpath("/__fn/%00"), Err(FnPathError::OutsideServerDir));
        assert_eq!(fn_relpath("/__fn/%zz"), Err(FnPathError::Malformed));
        assert_eq!(fn_relpath("/__fn/%ff"), Err(FnPathError::Malformed));
        assert_eq!(fn_relpath("/__fnx"), Err(FnPathError::OutsideServerDir));
    }

    #[test]
    fn imports() {
        let root = Path::new("/sites/s");
        assert_eq!(
            resolve_import(root, "server/a.js", "./b.js"),
            Ok("server/b.js".into())
        );
        assert_eq!(
            resolve_import(root, "server/lib/m.js", "../../shared/f.js"),
            Ok("shared/f.js".into())
        );
        assert_eq!(resolve_import(root, "x.js", "./y.js"), Ok("y.js".into()));
        assert_eq!(
            resolve_import(root, "server/a.js", "../../../outside.js"),
            Err("module path not allowed: ../../../outside.js".into())
        );
        assert_eq!(
            resolve_import(root, "server/a.js", "lodash"),
            Err("only relative module imports are allowed: lodash".into())
        );
        assert_eq!(
            resolve_import(root, "server/a.js", "/etc/passwd"),
            Err("only relative module imports are allowed: /etc/passwd".into())
        );
        assert_eq!(
            resolve_import(root, "server/a.js", "../../s/x.js"),
            Ok("x.js".into())
        );
        assert_eq!(
            resolve_script(root, "/server/a.js"),
            Some(PathBuf::from("/sites/s/server/a.js"))
        );
        assert_eq!(resolve_script(root, "../x"), None);
        for private in [
            "data/kv.sqlite",
            "preview/server/x.js",
            ".releases/objects/ab/cd",
            "server/../data/site.sqlite",
            "/preview",
        ] {
            assert_eq!(resolve_script(root, private), None, "{private}");
        }
        assert_eq!(
            resolve_import(root, "server/a.js", "../preview/server/x.js"),
            Err("module path not allowed: ../preview/server/x.js".into())
        );
        assert_eq!(
            resolve_import(root, "server/a.js", "../.releases/manifests/1.json"),
            Err("module path not allowed: ../.releases/manifests/1.json".into())
        );
        // Only the top level is private.
        assert_eq!(
            resolve_script(root, "server/data/x.js"),
            Some(PathBuf::from("/sites/s/server/data/x.js"))
        );
        assert_eq!(
            resolve_script(root, "previewer/x.js"),
            Some(PathBuf::from("/sites/s/previewer/x.js"))
        );
        // A preview's root can't climb into its site.
        let preview = Path::new("/sites/s/preview");
        assert_eq!(resolve_script(preview, "../server/a.js"), None);
        assert_eq!(resolve_script(preview, "../.env"), None);
        assert_eq!(resolve_script(root, "../s2/x"), None);
    }
}
