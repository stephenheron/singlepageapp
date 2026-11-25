//! Regenerate the checked-in artifacts the crate embeds: `generated/polyfills/`
//! (pre-bundled from `polyfills/node_modules`), `generated/shims/` (from
//! src/bundle-shims.ts) and `THIRD_PARTY_NOTICES`.
//!
//!   npm ci --prefix cli/bundler/polyfills
//!   cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate            # write
//!   cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate -- --check # exit 1 if stale
//!
//! `--shims-only` skips the polyfills and notices (no node_modules needed).

use std::{path::Path, process::ExitCode};

use singlepage_bundler::regen;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check = args.iter().any(|a| a == "--check");
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = crate_dir.join("../..");
    let artifacts = if args.iter().any(|a| a == "--shims-only") {
        regen::shim_artifacts(&repo)
    } else {
        regen::all_artifacts(crate_dir, &repo)
    };
    let artifacts = match artifacts {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut stale = 0;
    for a in &artifacts {
        let path = crate_dir.join(&a.path);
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
