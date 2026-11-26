//! Regenerate the checked-in JavaScript artifacts built with Rolldown (see
//! `src/regen.rs`): the bundler's pre-bundled Node polyfills and the sandbox
//! runtime, each with its THIRD_PARTY_NOTICES.
//!
//!   npm ci --prefix cli/bundler/polyfills
//!   npm ci --prefix crates/sandbox/runtime
//!   cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate            # write
//!   cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate -- --check # exit 1 if stale
//!
//! `--polyfills` or `--runtime` limits it to one set (and its npm install).

use std::{path::Path, process::ExitCode};

use singlepage_bundler::regen;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let check = has("--check");
    let (polyfills, runtime) = match (has("--polyfills"), has("--runtime")) {
        (false, false) => (true, true),
        flags => flags,
    };
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut artifacts = Vec::new();
    for (wanted, generate) in [
        (polyfills, regen::polyfill_artifacts as fn(&Path) -> _),
        (runtime, regen::runtime_artifacts),
    ] {
        if !wanted {
            continue;
        }
        match generate(&repo) {
            Ok(a) => artifacts.extend(a),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let mut stale = 0;
    for a in &artifacts {
        let path = repo.join(&a.path);
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current == a.contents {
            continue;
        }
        stale += 1;
        if check {
            eprintln!("stale: {}", a.path.display());
        } else {
            if let Some(dir) = path.parent()
                && let Err(e) = std::fs::create_dir_all(dir)
            {
                eprintln!("{}: {e}", dir.display());
                return ExitCode::FAILURE;
            }
            if let Err(e) = std::fs::write(&path, &a.contents) {
                eprintln!("{}: {e}", path.display());
                return ExitCode::FAILURE;
            }
            println!("wrote {} ({} bytes)", a.path.display(), a.contents.len());
        }
    }
    if check && stale > 0 {
        eprintln!(
            "run `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`"
        );
        return ExitCode::FAILURE;
    }
    println!(
        "{} artifacts, {} {}",
        artifacts.len(),
        stale,
        if check { "stale" } else { "updated" }
    );
    ExitCode::SUCCESS
}
