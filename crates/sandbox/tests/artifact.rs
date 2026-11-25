//! Guards against drift from the Bun sandbox's JS: the embedded runtime bundle
//! must be what `tools/build-runtime.ts` builds today, and the prelude/driver
//! must be byte-identical to src/sandbox.ts's.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

#[test]
fn runtime_artifact_is_fresh() {
    let Ok(out) = Command::new("bun")
        .arg("crates/sandbox/tools/build-runtime.ts")
        .arg("--check")
        .current_dir(repo())
        .output()
    else {
        eprintln!("skipped: bun is not on PATH");
        return;
    };
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The text between `start` and the next "`;\n" in src/sandbox.ts.
fn ts_template(src: &str, start: &str) -> String {
    let i = src.find(start).unwrap() + start.len();
    let j = src[i..].find("`;\n").unwrap();
    src[i..i + j].to_owned()
}

#[test]
fn prelude_and_driver_match_src_sandbox_ts() {
    let Ok(ts) = std::fs::read_to_string(repo().join("src/sandbox.ts")) else {
        eprintln!("skipped: src/sandbox.ts is gone");
        return;
    };
    let rs =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/js.rs")).unwrap();
    for name in ["PRELUDE", "DRIVER"] {
        let want = ts_template(&ts, &format!("const {name} = `"));
        let start = format!("pub(crate) const {name}: &str = r#\"");
        let i = rs.find(&start).unwrap() + start.len();
        let j = rs[i..].find("\"#;").unwrap();
        assert_eq!(&rs[i..i + j], want, "{name} differs from src/sandbox.ts");
    }
}
