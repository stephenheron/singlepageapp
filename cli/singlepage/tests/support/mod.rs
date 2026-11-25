//! Shared helpers for the integration tests.
#![allow(dead_code)] // each test crate uses a subset

pub mod e2e;
pub mod stub;

use std::time::{Duration, Instant};

/// Send SIGINT (Ctrl-C) to a process.
pub fn sigint(pid: u32) {
    let ok = std::process::Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "kill -INT {pid} failed");
}

/// Bounded poll: return `f`'s first `Some`, or panic after `timeout`.
pub fn poll<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}
