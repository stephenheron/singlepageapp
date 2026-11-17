import { isAbsolute, join, resolve, sep } from "node:path";
import type { BunPlugin } from "bun";
import { NODE_CRYPTO_SHIM, NODE_GLOBALS_SHIM } from "./bundle-shims.ts";

/**
 * CLI-side bundling of server/ and cron/ code (used by `singlepage watch`).
 *
 * The server runs site code in a QuickJS sandbox whose module loader only
 * follows relative imports inside the site. So the CLI bundles each entry file
 * locally — npm packages from the project's node_modules, shared code from
 * anywhere in the project, TypeScript — into ONE self-contained ES module and
 * uploads that in place of the source. The server and sandbox don't change.
 *
 * Packages are resolved with browser conditions (`target: "browser"`), which
 * picks their portable builds and lets Bun polyfill the Node built-ins that
 * have pure-JS versions (buffer, path, events, …); node:crypto is swapped for a
 * host-backed shim (bundle-shims.ts). The sandbox provides
 * the web globals those builds expect (URL, TextEncoder, fetch, crypto, timers;
 * see sandbox-runtime/).
 */

/** Directories whose code is bundled; everything else syncs byte-for-byte. */
export const CODE_DIRS = ["server", "cron"] as const;

const ENTRY_EXT = /\.(m?js|jsx|ts|mts|tsx)$/;

/** Is `rel` (project-relative, "/"-separated) a server/cron source file to bundle? */
export function isCodeEntry(rel: string): boolean {
  return CODE_DIRS.some((d) => rel.startsWith(d + "/")) && ENTRY_EXT.test(rel) && !rel.endsWith(".d.ts");
}

/** Where a bundled entry is uploaded: same path, always `.js` (server/hello.ts -> server/hello.js). */
export function bundledPath(rel: string): string {
  return rel.replace(ENTRY_EXT, ".js");
}

// Built-ins that can't work in the sandbox. Imported from the site's own code
// they fail the build with a reason; Bun would otherwise swap them for an empty
// object that only breaks at runtime. Imports from inside node_modules are left
// alone, since packages often import these on Node-only paths they never take
// in a browser build.
const UNAVAILABLE: Record<string, string> = {
  fs: "server code has no filesystem; store data with ctx.kv",
  "fs/promises": "server code has no filesystem; store data with ctx.kv",
  child_process: "server code can't start processes",
  cluster: "server code can't start processes",
  worker_threads: "server code can't start threads",
  net: "use fetch for outbound requests",
  tls: "use fetch for outbound requests",
  dgram: "use fetch for outbound requests",
  http: "use fetch for outbound requests",
  https: "use fetch for outbound requests",
  http2: "use fetch for outbound requests",
  dns: "use fetch for outbound requests",
  module: "server code can't load modules dynamically",
  vm: "server code can't evaluate code in a new context",
};

const escapeRe = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const LOADERS = { ".ts": "ts", ".mts": "ts", ".tsx": "tsx", ".jsx": "jsx" } as const;

function sandboxGuard(entryAbs: string, nodeGlobals: boolean): BunPlugin {
  return {
    name: "singlepage-sandbox-guard",
    setup(build) {
      // Shims (see bundle-shims.ts): node:crypto -> host-backed crypto, for
      // packages too; and Node globals (Buffer) set up before the entry runs.
      const SHIMS: Record<string, string> = { "node-crypto": NODE_CRYPTO_SHIM, "node-globals": NODE_GLOBALS_SHIM };
      build.onResolve({ filter: /^(node:)?crypto$/ }, () => ({ path: "node-crypto", namespace: "singlepage-shim" }));
      build.onResolve({ filter: /^singlepage:node-globals$/ }, () => ({ path: "node-globals", namespace: "singlepage-shim" }));
      build.onLoad({ filter: /.*/, namespace: "singlepage-shim" }, (args) => ({ contents: SHIMS[args.path]!, loader: "js" }));
      if (nodeGlobals) build.onLoad({ filter: new RegExp("^" + escapeRe(entryAbs) + "$") }, async (args) => {
        const ext = args.path.slice(args.path.lastIndexOf("."));
        const loader = LOADERS[ext as keyof typeof LOADERS] ?? "js";
        // Same first line, so error positions in the entry still match the file.
        const source = await Bun.file(args.path).text();
        return { contents: 'import "singlepage:node-globals";' + source, loader };
      });

      build.onResolve({ filter: /^(node:)?[a-z_/]+$|^bun(:.*)?$/ }, (args) => {
        if (args.importer.includes(`${sep}node_modules${sep}`)) return undefined;
        if (args.path === "bun" || args.path.startsWith("bun:")) {
          throw new Error(`"${args.path}" isn't available in server code (it runs in a sandbox, not Bun)`);
        }
        const reason = UNAVAILABLE[args.path.replace(/^node:/, "")];
        if (reason) throw new Error(`"${args.path}" isn't available in server code (${reason})`);
        return undefined;
      });
    },
  };
}

export type BundleResult =
  | { ok: true; code: string; inputs: string[] } // inputs: absolute paths of every file bundled
  | { ok: false; error: string };

/** Bundle one entry (project-relative path) into a single sandbox-ready ES module. */
export async function bundleEntry(rel: string, projectDir = process.cwd()): Promise<BundleResult> {
  // Build once; only if the result uses the global Buffer, build again with the
  // Node-globals shim (it adds ~50 KB that most handlers don't need).
  const plain = await build(rel, projectDir, false);
  if (!plain.ok || !/\bBuffer\b/.test(plain.code)) return plain;
  return build(rel, projectDir, true);
}

async function build(rel: string, projectDir: string, nodeGlobals: boolean): Promise<BundleResult> {
  const entryAbs = join(projectDir, rel);
  let result: Awaited<ReturnType<typeof Bun.build>>;
  try {
    result = await Bun.build({
      entrypoints: [entryAbs],
      root: projectDir,
      target: "browser",
      format: "esm",
      splitting: false,
      packages: "bundle",
      throw: false,
      define: { "process.env.NODE_ENV": '"production"' },
      plugins: [sandboxGuard(entryAbs, nodeGlobals)],
      metafile: true,
    } as Parameters<typeof Bun.build>[0]);
  } catch (e) {
    return { ok: false, error: (e as Error).message };
  }
  if (!result.success) {
    const error = result.logs
      .map((log) => {
        const pos = log.position;
        const file = pos?.file.replace(projectDir + sep, "");
        // Errors raised by our plugin carry the file but no real position (0:0).
        const where = !pos ? "" : pos.line > 0 ? `${file}:${pos.line}:${pos.column}: ` : `${file}: `;
        return where + log.message;
      })
      .join("\n");
    return { ok: false, error: error || "build failed" };
  }
  const output = result.outputs.find((o) => o.kind === "entry-point") ?? result.outputs[0];
  if (!output) return { ok: false, error: "build produced no output" };
  const metafile = (result as { metafile?: { inputs?: Record<string, unknown> } }).metafile;
  const inputs = Object.keys(metafile?.inputs ?? {}).map((f) => (isAbsolute(f) ? f : resolve(f)));
  return { ok: true, code: `// Bundled by singlepage from ${rel}\n${await output.text()}`, inputs };
}
