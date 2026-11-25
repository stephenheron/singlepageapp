// Probe: what does Bun.build (target browser) do with each Node built-in?
import { builtinModules } from "node:module";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
const dir = mkdtempSync(join(tmpdir(), "bun-builtins-"));
const rows: string[] = [];
for (const name of builtinModules.filter((n) => !n.startsWith("_"))) {
  const f = join(dir, "e.js");
  writeFileSync(f, `import * as m from "${name}"; export default m;`);
  const r = await Bun.build({ entrypoints: [f], target: "browser", format: "esm", throw: false });
  if (!r.success) { rows.push(`${name}\tFAIL\t${r.logs[0]?.message}`); continue; }
  const code = await r.outputs[0]!.text();
  const kind = /^\s*import .* from ["']/m.test(code) ? "external" : code.length < 600 ? "empty" : "polyfill";
  rows.push(`${name}\t${kind}\t${code.length}`);
}
console.log(rows.join("\n"));
rmSync(dir, { recursive: true });
