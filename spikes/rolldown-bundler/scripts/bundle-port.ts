// src/bundle.test.ts, ported to run against the Rolldown spike binary (same
// fixtures, same assertions), plus the sandbox runs. A plain script rather than
// a *.test.ts so the repo's own `bun test` never picks it up.
//
//   bun scripts/bundle-port.ts [--release]
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createHash, createHmac } from "node:crypto";
import { expect } from "bun:test";

const SPIKE = resolve(import.meta.dir, "..");
const sitesDir = mkdtempSync(join(tmpdir(), "spike-port-sites-"));
process.env.SINGLEPAGE_SITES_DIR = sitesDir;
const { runModule } = await import(join(SPIKE, "../../src/sandbox.ts"));
const BIN = join(SPIKE, "target", process.argv.includes("--release") ? "release" : "debug", "spbundle");

const project = realpathSync(mkdtempSync(join(tmpdir(), "singlepage-bundle-")));
const SITE = "_bundle_test_site";
const write = (rel: string, content: string) => Bun.write(join(project, rel), content);
type R = { ok: true; code: string; inputs: string[] } | { ok: false; error: string };
const bundleEntry = (rel: string): R => JSON.parse(Bun.spawnSync([BIN, "bundle", project, rel]).stdout.toString());

let failed = 0;
async function test(name: string, fn: () => Promise<void> | void) {
  try {
    await fn();
    console.log(`PASS ${name}`);
  } catch (e) {
    failed++;
    console.log(`FAIL ${name}\n  ${(e as Error).message.split("\n").join("\n  ")}`);
  }
}

await write("package.json", JSON.stringify({ name: "p", private: true }));
await write(
  "node_modules/fakepkg/package.json",
  JSON.stringify({ name: "fakepkg", type: "module", exports: { ".": { browser: "./browser.js", default: "./node.js" } } }),
);
await write(
  "node_modules/fakepkg/browser.js",
  `export const id = () => crypto.randomUUID().length;
   export const bytes = (s) => new TextEncoder().encode(s).length;`,
);
await write("node_modules/fakepkg/node.js", `import fs from "node:fs"; export const id = () => fs; export const bytes = () => -1;`);
await write("node_modules/optional-fs/package.json", JSON.stringify({ name: "optional-fs", type: "module", main: "index.js" }));
await write(
  "node_modules/optional-fs/index.js",
  `import * as fs from "fs"; export const hasFs = () => typeof fs.readFileSync === "function";`,
);
await write("shared/format.ts", `export const shout = (s: string): string => s.toUpperCase() + "!";`);

await test("bundles npm packages, shared code and TypeScript into one module that runs in the sandbox", async () => {
  await write(
    "server/hello.ts",
    `import { id, bytes } from "fakepkg";
     import { hasFs } from "optional-fs";
     import { shout } from "../shared/format";
     export default (req: { query: { name: string } }, ctx: any) =>
       ctx.json({ greeting: shout(req.query.name), id: id(), bytes: bytes("héllo"), hasFs: hasFs() });`,
  );
  const r = bundleEntry("server/hello.ts");
  expect(r.ok).toBe(true);
  if (!r.ok) return;
  expect(r.code).not.toMatch(/^\s*import\s/m);
  expect(r.inputs).toContain(join(project, "shared/format.ts"));
  expect(r.inputs.some((p) => p.endsWith("node_modules/fakepkg/browser.js"))).toBe(true);
  await Bun.write(join(sitesDir, SITE, "server/hello.js"), r.code);
  const out = await runModule(SITE, "server/hello.js", { query: { name: "ada" } }, { deadlineMs: 3000 });
  expect(out.ok).toBe(true);
  if (out.ok) expect(JSON.parse((out.value as any).body)).toEqual({ greeting: "ADA!", id: 36, bytes: 6, hasFs: false });
});

await test("site code importing the filesystem, processes, sockets or bun fails the build with a reason", async () => {
  for (const [name, spec, reason] of <[string, string, string][]>[
    ["fs", "node:fs", "no filesystem"],
    ["fsp", "fs/promises", "no filesystem"],
    ["cp", "child_process", "can't start processes"],
    ["http", "node:http", "use fetch"],
    ["sqlite", "bun:sqlite", "runs in a sandbox"],
  ]) {
    await write(`server/bad-${name}.js`, `import x from "${spec}";\nexport default () => typeof x;`);
    const r = bundleEntry(`server/bad-${name}.js`);
    expect(r.ok).toBe(false);
    if (!r.ok) {
      console.log(`    ${spec}: ${r.error}`);
      expect(r.error).toContain(`"${spec}" isn't available in server code`);
      expect(r.error).toContain(reason);
    }
  }
});

await test("a missing package and a syntax error are reported with their location", async () => {
  await write("server/missing.js", `import x from "not-installed";\nexport default () => x;`);
  const missing = bundleEntry("server/missing.js");
  expect(missing.ok).toBe(false);
  if (!missing.ok) {
    console.log(`    missing: ${missing.error}`);
    expect(missing.error).toMatch(/server\/missing\.js:1:\d+: .*not-installed/);
  }
  await write("server/broken.ts", `export default () => {`);
  const broken = bundleEntry("server/broken.ts");
  expect(broken.ok).toBe(false);
  if (!broken.ok) {
    console.log(`    broken: ${broken.error}`);
    expect(broken.error).toContain("server/broken.ts:");
  }
});

await test("node:crypto is the host-backed shim: hashes, HMAC, random, timingSafeEqual", async () => {
  await write(
    "server/crypto.js",
    `import crypto, { createHash, createHmac, randomBytes, timingSafeEqual, randomInt } from "node:crypto";
     export default (req, ctx) => {
       let unsupported = null;
       try { crypto.createCipheriv("aes-256-gcm"); } catch (e) { unsupported = e.message; }
       return ctx.json({
         sha256: createHash("sha256").update("ab").update("c").digest("hex"),
         hmacB64: createHmac("sha1", "key").update(new Uint8Array([1, 2, 3])).digest("base64"),
         rnd: randomBytes(70000).length,
         int: [0, 1, 2, 3, 4, 5, 6, 7].every(() => { const n = randomInt(3, 6); return n >= 3 && n < 6; }),
         eq: [timingSafeEqual(Buffer.from("ab"), Buffer.from("ab")), timingSafeEqual(Buffer.from("ab"), Buffer.from("ac"))],
         unsupported,
       });
     };`,
  );
  const r = bundleEntry("server/crypto.js");
  expect(r.ok).toBe(true);
  if (!r.ok) return;
  await Bun.write(join(sitesDir, SITE, "server/crypto.js"), r.code);
  const out = await runModule(SITE, "server/crypto.js", {}, { deadlineMs: 3000 });
  expect(out.ok).toBe(true);
  if (!out.ok) return;
  expect(JSON.parse((out.value as any).body)).toEqual({
    sha256: createHash("sha256").update("abc").digest("hex"),
    hmacB64: createHmac("sha1", "key").update(new Uint8Array([1, 2, 3])).digest("base64"),
    rnd: 70000,
    int: true,
    eq: [true, false],
    unsupported: "node:crypto.createCipheriv isn't supported in server code (hashes, HMAC, random and crypto.subtle digest/HMAC are)",
  });
});

// Extra: error formats for the other failure kinds, printed for the report.
await test("(extra) other error shapes", async () => {
  for (const [file, src] of [
    ["server/ts-type-error.ts", `const x: number = ;\nexport default () => x;`],
    ["server/missing-rel.js", `import { y } from "./nope.js";\nexport default () => y;`],
    ["server/missing-export.js", `import { nope } from "../shared/format.ts";\nexport default () => nope;`],
    ["server/async-hooks.js", `import { AsyncLocalStorage } from "node:async_hooks";\nexport default () => typeof AsyncLocalStorage;`],
  ]) {
    await write(file, src);
    const r = bundleEntry(file);
    console.log(`    ${file}: ${r.ok ? "ok (no error)" : r.error}`);
  }
});

rmSync(project, { recursive: true, force: true });
rmSync(sitesDir, { recursive: true, force: true });
console.log(failed ? `${failed} failed` : "all passed");
process.exit(failed ? 1 : 0);
