// bun test --preload: make sandbox.ts's startup Bun.build of the sandbox runtime
// return the Rolldown-built IIFE instead (spbundle runtime ...). Everything
// else still goes to the real Bun.build. Lets the repo's own sandbox tests run
// unmodified against the Rolldown runtime.
import { resolve } from "node:path";
const BIN = resolve(import.meta.dir, "../target/release/spbundle");
const realBuild = Bun.build.bind(Bun);
const out = resolve(process.env.TMPDIR ?? "/tmp", `rolldown-runtime-${process.pid}.js`);
(Bun as any).build = async (opts: any) => {
  const entry = String(opts?.entrypoints?.[0] ?? "");
  if (!entry.endsWith("sandbox-runtime/index.js")) return realBuild(opts);
  const p = Bun.spawnSync([BIN, "runtime", entry, out]);
  if (p.exitCode !== 0) throw new Error("rolldown runtime build failed: " + p.stderr.toString());
  const code = await Bun.file(out).text();
  console.error(`[preload] sandbox runtime built by Rolldown (${code.length} bytes)`);
  return { success: true, logs: [], outputs: [{ kind: "entry-point", text: async () => code }] };
};
