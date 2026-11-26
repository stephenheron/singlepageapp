//! `singlepage`: create, deploy and manage a single-page site.

use std::process::ExitCode;

use clap::Parser as _;
use singlepage_cli::Cli;

fn main() -> ExitCode {
    // Usage errors exit with 2, `--help` / `--version` with 0.
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(singlepage_cli::run(cli));
    // Don't wait for a bundle still building on a blocking thread.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
