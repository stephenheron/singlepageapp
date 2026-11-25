import { mkdtempSync, writeFileSync, mkdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
const dir = mkdtempSync(join(tmpdir(), "bun-builtins-nm-"));
mkdirSync(join(dir, "node_modules/p"), { recursive: true });
writeFileSync(join(dir, "node_modules/p/package.json"), `{"name":"p","main":"i.js"}`);
for (const [style, name] of [["esm","node:fs"],["esm","node:path"],["esm","child_process"],["cjs","child_process"],["cjs","fs"],["esm","http2"],["cjs","worker_threads"],["esm","node:buffer"],["esm","async_hooks"],["cjs","node:crypto"],["esm","util/types"]]) {
  writeFileSync(join(dir, "node_modules/p/i.js"), style === "esm" ? `import * as m from "${name}"; export default m;` : `module.exports = function(){ try { return require("${name}") } catch { return null } }`);
  writeFileSync(join(dir, "e.js"), `import m from "p"; export default m;`);
  const r = await Bun.build({ entrypoints: [join(dir, "e.js")], target: "browser", format: "esm", throw: false });
  const code = r.success ? await r.outputs[0]!.text() : "";
  console.log(style, name, r.success ? `ok ${code.length} ${/__require|require\(/.test(code) ? "(has require)" : ""}` : "FAIL " + r.logs[0]?.message);
}
writeFileSync(join(dir, "e.js"), `import * as m from "node:fs"; export default m;`);
const r = await Bun.build({ entrypoints: [join(dir, "e.js")], target: "browser", format: "esm", throw: false });
console.log(await r.outputs[0]!.text());
rmSync(dir, { recursive: true });
