import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
const dir = mkdtempSync(join(tmpdir(), "bun-fb-"));
for (const name of ["assert","buffer","console","constants","crypto","domain","events","http","https","net","os","path","process","punycode","querystring","stream","string_decoder","sys","timers","tty","url","util","zlib"]) {
  writeFileSync(join(dir, "e.js"), `import * as m from "${name}"; export default m;`);
  const r = await Bun.build({ entrypoints: [join(dir, "e.js")], target: "browser", format: "esm" });
  const code = await r.outputs[0]!.text();
  const comments = [...new Set([...code.matchAll(/^\/\/ (.*)$/gm)].map((m) => m[1]!.replace(/.*node-fallbacks\//, "").replace(/.*node_modules\//, "nm:")))].slice(0, 6);
  console.log(name.padEnd(15), comments.join(" | "));
}
rmSync(dir, { recursive: true });
