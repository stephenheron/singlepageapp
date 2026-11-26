//! A site's code, as promote, rollback and preview reset move it around.
//! (The release archive itself is described in `docs/preview-slots.md`.)
//!
//! "Code" is what a release versions: [`CODE_ENTRIES`] at the top of a slot.
//! A site's `.env` and `data/` are never part of it.

use std::io;
use std::path::Path;

/// The top-level entries of a slot that make up its code.
pub const CODE_ENTRIES: [&str; 4] = ["public", "server", "cron", "singlepage.json"];

/// Hard-link `src` (a file or directory tree) to `dst`, copying where a link
/// isn't possible. Only regular files and directories are taken; `dst` must
/// not exist. Every write under a site root replaces files by rename, never
/// in place, so sharing inodes is safe.
pub fn link_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            link_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        link_or_copy(src, dst)
    } else {
        Ok(())
    }
}

/// `link(src, dst)`, or a copy where the filesystem refuses links.
pub fn link_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    match std::fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => std::fs::copy(src, dst).map(|_| ()),
    }
}

/// Link the code of the slot at `from` into the (existing, empty) slot
/// directory `to`.
pub fn link_code(from: &Path, to: &Path) -> io::Result<()> {
    for entry in CODE_ENTRIES {
        match link_tree(&from.join(entry), &to.join(entry)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_only_code() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (live, preview) = (dir.path().join("live"), dir.path().join("preview"));
        for f in ["public/a/b.html", "server/x.js", "data/kv.sqlite", "singlepage.json", ".env"] {
            let p = live.join(f);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(&p, f).expect("write");
        }
        std::fs::create_dir(&preview).expect("mkdir");
        link_code(&live, &preview).expect("link");
        assert_eq!(
            std::fs::read_to_string(preview.join("public/a/b.html")).expect("read"),
            "public/a/b.html"
        );
        assert!(preview.join("server/x.js").is_file());
        assert!(preview.join("singlepage.json").is_file());
        assert!(!preview.join("cron").exists());
        assert!(!preview.join("data").exists());
        assert!(!preview.join(".env").exists());
    }
}
