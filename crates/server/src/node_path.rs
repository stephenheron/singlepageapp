//! Lexical path handling with `node:path` (POSIX) semantics: `resolve` and
//! `join` normalise `.`/`..`/repeated slashes without touching the filesystem
//! (no symlink resolution), which is what the traversal guards compare against.

use std::path::{Component, Path, PathBuf};

/// `path.resolve(base, path)` for an OS path: absolute `path` wins, otherwise
/// it is appended to `base`; the result is normalised. `..` never climbs above `/`.
pub fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    let mut out = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        normalize(base)
    };
    push_components(&mut out, path);
    out
}

/// `path.resolve(base, rel)` where `rel` is a `/`-separated string (a decoded
/// URL path). Segments are taken literally: on POSIX a backslash is a filename
/// character, not a separator.
pub fn resolve_str(base: &Path, rel: &str) -> PathBuf {
    let mut out = if rel.starts_with('/') {
        PathBuf::from("/")
    } else {
        normalize(base)
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            name => out.push(name),
        }
    }
    out
}

/// `path.join(base, rel)` where `base` is already absolute and normalised.
pub fn join(base: &Path, rel: &str) -> PathBuf {
    resolve_str(base, rel.trim_start_matches('/'))
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    push_components(&mut out, path);
    out
}

fn push_components(out: &mut PathBuf, path: &Path) {
    for c in path.components() {
        match c {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_like_node() {
        let base = Path::new("/srv/sites/demo/public");
        assert_eq!(
            resolve_str(base, "./index.html"),
            PathBuf::from("/srv/sites/demo/public/index.html")
        );
        assert_eq!(
            resolve_str(base, "./a//b/./c/../d"),
            PathBuf::from("/srv/sites/demo/public/a/b/d")
        );
        assert_eq!(
            resolve_str(base, "./../../x"),
            PathBuf::from("/srv/sites/x")
        );
        assert_eq!(
            resolve_str(base, "./sub/.."),
            PathBuf::from("/srv/sites/demo/public")
        );
        assert_eq!(
            resolve_str(base, "./../../../../../../etc"),
            PathBuf::from("/etc")
        );
        assert_eq!(
            resolve_str(base, "./a\\..\\b"),
            PathBuf::from("/srv/sites/demo/public/a\\..\\b")
        );
        assert_eq!(
            resolve_path(Path::new("/w"), Path::new("x/../y/")),
            PathBuf::from("/w/y")
        );
        assert_eq!(
            resolve_path(Path::new("/w"), Path::new("/abs/./p")),
            PathBuf::from("/abs/p")
        );
        assert_eq!(
            join(Path::new("/srv/sites"), "."),
            PathBuf::from("/srv/sites")
        );
        assert_eq!(
            join(Path::new("/srv/sites"), "a.b"),
            PathBuf::from("/srv/sites/a.b")
        );
    }
}
