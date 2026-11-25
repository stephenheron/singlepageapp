//! spbundle bundle <project-dir> <entry-rel>   -> JSON {ok, code, inputs, warnings, ms} | {ok:false, error}
//! spbundle runtime <entry.js> <out.js>       -> IIFE build of the sandbox runtime
//! spbundle polyfills                          -> embedded polyfill sizes (JSON)

use std::{path::Path, time::Instant};

use serde_json::json;

#[tokio::main]
async fn main() {
  let args: Vec<String> = std::env::args().collect();
  match args.get(1).map(String::as_str) {
    Some("bundle") if args.len() == 4 => {
      let start = Instant::now();
      let project = std::fs::canonicalize(&args[2]).expect("project dir");
      let out = match rolldown_bundler_spike::bundle_entry(&args[3], &project).await {
        Ok(b) => json!({ "ok": true, "code": b.code, "inputs": b.inputs, "warnings": b.warnings,
                         "ms": start.elapsed().as_secs_f64() * 1000.0 }),
        Err(e) => json!({ "ok": false, "error": e, "ms": start.elapsed().as_secs_f64() * 1000.0 }),
      };
      println!("{out}");
    }
    Some("runtime") if args.len() == 4 => {
      let start = Instant::now();
      match rolldown_bundler_spike::bundle_runtime(&std::fs::canonicalize(&args[2]).unwrap()).await {
        Ok(b) => {
          std::fs::write(Path::new(&args[3]), b.code).unwrap();
          for w in b.warnings {
            eprintln!("warning: {w}");
          }
          eprintln!("runtime built in {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
        }
        Err(e) => {
          eprintln!("{e}");
          std::process::exit(1);
        }
      }
    }
    Some("polyfills") => {
      let sizes: serde_json::Map<_, _> =
        rolldown_bundler_spike::polyfill_sizes().into_iter().map(|(n, s)| (n.to_string(), json!(s))).collect();
      println!("{}", serde_json::Value::Object(sizes));
    }
    _ => {
      eprintln!("usage: spbundle bundle <project-dir> <entry-rel> | runtime <entry.js> <out.js> | polyfills");
      std::process::exit(2);
    }
  }
}
