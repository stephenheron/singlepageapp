// Builds the sandbox's web-platform runtime (src/sandbox-runtime/index.js and its
// npm polyfills) into one IIFE script, as src/sandbox.ts's buildRuntime() does at
// Bun server startup, and writes it to the checked-in artifact the Rust crate
// embeds with include_str!.
//
// One difference: modules with a Rust-sandbox version in crates/sandbox/runtime/
// are bundled in place of the shared ones (src/ stays as the live Bun server
// needs it). They move the byte work of TextEncoder/TextDecoder, atob/btoa and
// the base64 host crossing to native code; see each file's header.
//
//   bun crates/sandbox/tools/build-runtime.ts          # regenerate the artifact
//   bun crates/sandbox/tools/build-runtime.ts --check  # exit 1 if it is stale
//
// The crate's `runtime_artifact_is_fresh` test runs the --check mode (when bun is
// on PATH). Later this is replaced by an embedded Rolldown build; see
// spikes/rolldown-bundler/FINDINGS.md.
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import type { BunPlugin } from "bun";

const root = join(import.meta.dir, "..", "..", "..");
const artifact = join(import.meta.dir, "..", "src", "js", "sandbox-runtime.js");
const shared = join(root, "src", "sandbox-runtime");
const overrides = join(import.meta.dir, "..", "runtime");
// Shared module -> its Rust-sandbox replacement (for imports from src/sandbox-runtime/).
const replaced = new Map(
  ["text.js", "small.js", "host-bridges.js"].map((f) => [join(shared, f), join(overrides, f)]),
);

const rustOverrides: BunPlugin = {
  name: "rust-sandbox-overrides",
  setup(build) {
    build.onResolve({ filter: /^\.\.?\// }, (args) => {
      if (dirname(args.importer) !== shared) return undefined;
      const to = replaced.get(resolve(shared, args.path));
      return to ? { path: to } : undefined;
    });
  },
};

const result = await Bun.build({
  entrypoints: [join(shared, "index.js")],
  target: "browser",
  format: "iife",
  define: { "process.env.NODE_ENV": '"production"' },
  plugins: [rustOverrides],
});
if (!result.success || !result.outputs[0]) {
  throw new AggregateError(result.logs, "the sandbox runtime failed to build");
}
const text = await result.outputs[0].text();

if (process.argv.includes("--check")) {
  let current = "";
  try {
    current = readFileSync(artifact, "utf8");
  } catch {}
  if (current !== text) {
    console.error(`${artifact} is stale: run \`bun crates/sandbox/tools/build-runtime.ts\``);
    process.exit(1);
  }
  console.log("sandbox runtime artifact is up to date");
} else {
  writeFileSync(artifact, text);
  console.log(`wrote ${artifact} (${text.length} bytes)`);
}
