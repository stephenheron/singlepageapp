//! The `singlepage` CLI: a Rust port of src/cli.ts at behavioural parity.
//! Files it writes are byte-identical to the Bun CLI's for the same inputs,
//! and it makes the same HTTP requests, so either CLI works with either
//! server and with projects created by the other.

pub mod commands;
pub mod docs;
pub mod dotenv;
pub mod http;
pub mod js;
pub mod project;
pub mod sync;
pub mod ui;
pub mod watch;

pub const USAGE: &str = "Usage: singlepage <init|watch|rotate-key|regen-docs|delete|domain>";

/// Run the CLI with `args` (without the program name); returns the exit code
/// for the usage path (commands exit the process themselves on failure).
pub async fn run(args: &[String]) -> i32 {
    // Bun loads dotenv files from the working directory at startup.
    let env = dotenv::DotEnv::load(&std::env::current_dir().unwrap_or_default());
    let cmd = args.first().map(String::as_str).unwrap_or("");
    match cmd {
        "init" => commands::init(&env).await,
        "watch" => watch::watch(&env).await,
        "rotate-key" => commands::rotate_key(&env).await,
        "regen-docs" => commands::regen_docs(),
        "delete" => commands::delete(&env).await,
        "domain" => commands::domain(&args[1..], &env).await,
        _ => {
            println!("{USAGE}");
            // `process.exit(cmd ? 1 : 0)`: no command (or "") is not an error.
            return i32::from(!cmd.is_empty());
        }
    }
    0
}
