//! Terminal I/O: prompts, and the console sink the sync engine logs through.

use std::io::{BufRead as _, IsTerminal as _, Write as _};

/// Print `message` (on stderr, keeping stdout for results) and read one line
/// from stdin. `None` at end of input or for a blank line; otherwise the line
/// with surrounding whitespace trimmed.
pub fn prompt(message: &str) -> Option<String> {
    let mut out = std::io::stderr().lock();
    let _ = write!(out, "{message} ");
    let _ = out.flush();
    drop(out);
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(_) => Some(line.trim().to_string()).filter(|l| !l.is_empty()),
        Err(_) => None,
    }
}

/// Ask for a secret on the terminal without echoing it. `None` when stdin or
/// stderr isn't a terminal (scripts, pipes: nobody to ask), at end of input,
/// or for a blank answer.
pub fn prompt_secret(message: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return None;
    }
    let mut out = std::io::stderr().lock();
    let _ = write!(out, "{message} ");
    let _ = out.flush();
    drop(out);
    rpassword::read_password()
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Where the sync engine writes its log lines (stdout / stderr in the CLI, a
/// buffer in tests).
pub trait Console: Send + Sync + 'static {
    fn out(&self, text: &str);
    fn err(&self, text: &str);
}

/// The real terminal.
pub struct Stdio;

impl Console for Stdio {
    fn out(&self, text: &str) {
        let _ = writeln!(std::io::stdout(), "{text}");
    }
    fn err(&self, text: &str) {
        let _ = writeln!(std::io::stderr(), "{text}");
    }
}
