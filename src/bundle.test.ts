import { test, expect, afterAll, beforeAll } from "bun:test";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { bundleEntry, bundledPath, isCodeEntry } from "./bundle.ts";
import { runModule } from "./sandbox.ts";
import { SITES_DIR } from "./config.ts";

// A throwaway project with a fake npm package, so no network install is needed.
let project: string;
const SITE = "_bundle_test_site";

const write = (rel: string, content: string) => Bun.write(join(project, rel), content);

beforeAll(async () => {
  project = realpathSync(mkdtempSync(join(tmpdir(), "singlepage-bundle-")));
  await write("package.json", JSON.stringify({ name: "p", private: true }));
  // A package with a browser build (used) and a Node build (must not be picked).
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
  // A package that imports fs on a path the browser build never takes.
  await write("node_modules/optional-fs/package.json", JSON.stringify({ name: "optional-fs", type: "module", main: "index.js" }));
  await write(
    "node_modules/optional-fs/index.js",
    `import * as fs from "fs"; export const hasFs = () => typeof fs.readFileSync === "function";`,
  );
  await write("shared/format.ts", `export const shout = (s: string): string => s.toUpperCase() + "!";`);
});

afterAll(() => {
  rmSync(project, { recursive: true, force: true });
  rmSync(join(SITES_DIR, SITE), { recursive: true, force: true });
});

test("isCodeEntry / bundledPath", () => {
  expect(isCodeEntry("server/hello.js")).toBe(true);
  expect(isCodeEntry("server/lib/x.ts")).toBe(true);
  expect(isCodeEntry("cron/nightly.mjs")).toBe(true);
  expect(isCodeEntry("server/types.d.ts")).toBe(false);
  expect(isCodeEntry("server/data.json")).toBe(false);
  expect(isCodeEntry("public/app.js")).toBe(false);
  expect(isCodeEntry("shared/x.ts")).toBe(false);
  expect(bundledPath("server/hello.ts")).toBe("server/hello.js");
  expect(bundledPath("cron/a.mjs")).toBe("cron/a.js");
});

test("bundles npm packages, shared code and TypeScript into one module that runs in the sandbox", async () => {
  await write(
    "server/hello.ts",
    `import { id, bytes } from "fakepkg";
     import { hasFs } from "optional-fs";
     import { shout } from "../shared/format";
     export default (req: { query: { name: string } }, ctx: any) =>
       ctx.json({ greeting: shout(req.query.name), id: id(), bytes: bytes("héllo"), hasFs: hasFs() });`,
  );
  const r = await bundleEntry("server/hello.ts", project);
  expect(r.ok).toBe(true);
  if (!r.ok) return;

  // Self-contained: no imports left for the sandbox's module loader to follow.
  expect(r.code).not.toMatch(/^\s*import\s/m);
  expect(r.inputs).toContain(join(project, "shared/format.ts"));
  expect(r.inputs.some((p) => p.endsWith("node_modules/fakepkg/browser.js"))).toBe(true);

  await Bun.write(join(SITES_DIR, SITE, "server/hello.js"), r.code);
  const out = await runModule(SITE, "server/hello.js", { query: { name: "ada" } }, { deadlineMs: 3000 });
  expect(out.ok).toBe(true);
  if (out.ok) expect(JSON.parse((out.value as any).body)).toEqual({ greeting: "ADA!", id: 36, bytes: 6, hasFs: false });
});

test("site code importing the filesystem, processes, sockets or bun fails the build with a reason", async () => {
  for (const [name, spec, reason] of <[string, string, string][]>[
    ["fs", "node:fs", "no filesystem"],
    ["fsp", "fs/promises", "no filesystem"],
    ["cp", "child_process", "can't start processes"],
    ["http", "node:http", "use fetch"],
    ["sqlite", "bun:sqlite", "runs in a sandbox"],
  ]) {
    await write(`server/bad-${name}.js`, `import x from "${spec}";\nexport default () => typeof x;`);
    const r = await bundleEntry(`server/bad-${name}.js`, project);
    expect(r.ok).toBe(false);
    if (!r.ok) {
      expect(r.error).toContain(`"${spec}" isn't available in server code`);
      expect(r.error).toContain(reason);
    }
  }
});

test("a missing package and a syntax error are reported with their location", async () => {
  await write("server/missing.js", `import x from "not-installed";\nexport default () => x;`);
  const missing = await bundleEntry("server/missing.js", project);
  expect(missing.ok).toBe(false);
  if (!missing.ok) expect(missing.error).toMatch(/server\/missing\.js:1:\d+: .*not-installed/);

  await write("server/broken.ts", `export default () => {`);
  const broken = await bundleEntry("server/broken.ts", project);
  expect(broken.ok).toBe(false);
  if (!broken.ok) expect(broken.error).toContain("server/broken.ts:");
});

test("node:crypto is the host-backed shim: hashes, HMAC, random, timingSafeEqual", async () => {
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
  const r = await bundleEntry("server/crypto.js", project);
  expect(r.ok).toBe(true);
  if (!r.ok) return;
  await Bun.write(join(SITES_DIR, SITE, "server/crypto.js"), r.code);
  const out = await runModule(SITE, "server/crypto.js", {}, { deadlineMs: 3000 });
  expect(out.ok).toBe(true);
  if (!out.ok) return;
  const { createHash, createHmac } = await import("node:crypto");
  expect(JSON.parse((out.value as any).body)).toEqual({
    sha256: createHash("sha256").update("abc").digest("hex"),
    hmacB64: createHmac("sha1", "key").update(new Uint8Array([1, 2, 3])).digest("base64"),
    rnd: 70000,
    int: true,
    eq: [true, false],
    unsupported: "node:crypto.createCipheriv isn't supported in server code (hashes, HMAC, random and crypto.subtle digest/HMAC are)",
  });
});
