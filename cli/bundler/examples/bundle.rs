//! Bundle one entry and print the result (a debugging aid):
//!
//!   cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example bundle -- <project-dir> <entry-rel> [--code]
//!
//! Prints the error, or the size, input count and time (and the code with `--code`).

use std::{path::Path, process::ExitCode, time::Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [project, rel, rest @ ..] = args.as_slice() else {
        eprintln!("usage: bundle <project-dir> <entry-rel> [--code]");
        return ExitCode::from(2);
    };
    let start = Instant::now();
    match singlepage_bundler::bundle_entry(rel, Path::new(project)) {
        Ok(b) => {
            if rest.iter().any(|a| a == "--code") {
                println!("{}", b.code);
            }
            eprintln!(
                "{} bytes, {} inputs, {:.1} ms",
                b.code.len(),
                b.inputs.len(),
                start.elapsed().as_secs_f64() * 1000.0
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
