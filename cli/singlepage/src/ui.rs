//! Terminal I/O: exits, Bun-compatible `prompt()`, and the console sink the
//! sync engine logs through.

use std::io::{BufRead as _, Write as _};

/// `console.error(msg); process.exit(1)`.
pub fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

/// Bun's global `prompt(message)`: writes `message ` to stdout and reads one
/// line from stdin (TTY or not). Like Bun, returns `None` at end of input
/// without a newline and for an empty line; strips the `\n` (and a `\r`
/// before it). Invalid UTF-8 becomes U+FFFD.
pub fn prompt(message: &str) -> Option<String> {
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{message} ");
    let _ = out.flush();
    drop(out);
    let mut line = Vec::new();
    match std::io::stdin().lock().read_until(b'\n', &mut line) {
        Ok(_) if line.last() == Some(&b'\n') => {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&line).into_owned())
            }
        }
        _ => None,
    }
}

/// Where the sync engine writes its log lines (stdout / stderr in the CLI, a
/// buffer in tests). Each call is one `console.log` / `console.error`.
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
