//! Test support: throwaway projects, and running bundles in the real Rust
//! sandbox (`singlepage-sandbox` over `MemoryHost`).
#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use singlepage_sandbox::{MemoryHost, RunOptions, RunResult, Sandbox, SandboxConfig};

/// A project directory (canonicalised, like bundle.test.ts's realpath).
pub struct Project {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
}

impl Project {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self { _dir: dir, root }
    }

    pub fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
}

/// A sandbox over a temp sites dir; `run` writes a bundle and calls it.
pub struct SandboxEnv {
    dir: tempfile::TempDir,
    sb: Sandbox,
}

impl SandboxEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(MemoryHost::new(dir.path()));
        let sb = Sandbox::new(SandboxConfig::default(), host);
        Self { dir, sb }
    }

    /// Run `code` as `site`'s `rel` with `req`; the handler's return value.
    pub async fn run(&self, site: &str, rel: &str, code: &str, req: Value) -> RunResult {
        let path = self.dir.path().join(site).join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, code).unwrap();
        self.sb
            .run_module(
                site,
                rel,
                &req.to_string(),
                RunOptions::new(Duration::from_secs(5)),
            )
            .await
    }
}

/// The parsed `body` of a `ctx.json(...)` response; panics unless `Ok`.
pub fn body(r: &RunResult) -> Value {
    match r {
        RunResult::Ok(reply) => {
            let v: Value = serde_json::from_str(&reply.json).unwrap();
            match v.get("body").and_then(Value::as_str) {
                Some(b) => serde_json::from_str(b).unwrap_or(Value::String(b.into())),
                None => v,
            }
        }
        other => panic!("handler failed: {other:?}"),
    }
}

pub fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}
