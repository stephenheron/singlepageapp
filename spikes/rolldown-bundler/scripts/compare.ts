// Bundle every fixtures/corpus/server/* entry with Bun (src/bundle.ts) and with
// the Rolldown spike binary, run both bundles in the real QuickJS sandbox
// (src/sandbox.ts), and diff the results.
//
//   bun scripts/compare.ts [--release] [--runs N]
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const SPIKE = resolve(import.meta.dir, "..");
const REPO = resolve(SPIKE, "../..");
const sitesDir = mkdtempSync(join(tmpdir(), "spike-sites-"));
process.env.SINGLEPAGE_SITES_DIR = sitesDir; // read by src/config.ts at import time
const { bundleEntry } = await import(join(REPO, "src/bundle.ts"));
const { runModule } = await import(join(REPO, "src/sandbox.ts"));

const release = process.argv.includes("--release");
const runs = Number(process.argv[process.argv.indexOf("--runs") + 1]) || 3;
const BIN = join(SPIKE, "target", release ? "release" : "debug", "spbundle");
const project = join(SPIKE, process.env.FIXTURE ?? "fixtures/corpus");

type Out = { ok: boolean; code?: string; error?: string; inputs?: string[]; ms?: number };
function rolldown(rel: string): Out & { wallMs: number } {
  const t = performance.now();
  const p = Bun.spawnSync([BIN, "bundle", project, rel]);
  const wallMs = performance.now() - t;
  if (p.exitCode !== 0) return { ok: false, error: p.stderr.toString(), wallMs };
  return { ...(JSON.parse(p.stdout.toString()) as Out), wallMs };
}

async function run(site: string, rel: string, code: string) {
  const out = rel.replace(/\.(m?js|jsx|ts|mts|tsx)$/, ".js");
  await Bun.write(join(sitesDir, site, out), code);
  const r = await runModule(site, out, { query: {}, method: "GET", headers: {} }, { deadlineMs: 5000 });
  if (!r.ok) return { error: r.error };
  const v = r.value as { body?: string };
  try { return JSON.parse(v.body ?? "null"); } catch { return v; }
}

const median = (xs: number[]) => xs.sort((a, b) => a - b)[Math.floor(xs.length / 2)]!;
const rows: string[] = [];
const details: string[] = [];
const kb = (n?: number) => (n === undefined ? "-" : (n / 1024).toFixed(1));
const entries = readdirSync(join(project, "server")).filter((f) => /\.(m?js|ts|tsx|jsx|mts)$/.test(f)).sort();
for (const file of entries) {
  const rel = `server/${file}`;
  const bunMs: number[] = [], rdMs: number[] = [], rdWall: number[] = [];
  let b: any, r: any;
  for (let i = 0; i < runs; i++) {
    const t = performance.now();
    b = await bundleEntry(rel, project);
    bunMs.push(performance.now() - t);
    r = rolldown(rel);
    rdMs.push(r.ms ?? NaN);
    rdWall.push(r.wallMs);
  }
  const bunRes = b.ok ? await run("bun-site", rel, b.code) : { buildError: b.error };
  const rdRes = r.ok ? await run("rd-site", rel, r.code) : { buildError: r.error };
  const same = JSON.stringify(bunRes) === JSON.stringify(rdRes);
  const bunIn = b.ok ? b.inputs.length : 0, rdIn = r.ok ? r.inputs.length : 0;
  rows.push(
    `| ${file} | ${kb(b.code?.length)} | ${kb(r.code?.length)} | ${median(bunMs).toFixed(0)} | ${median(rdMs).toFixed(0)} (${median(rdWall).toFixed(0)}) | ${bunIn}/${rdIn} | ${same ? "same" : "**DIFF**"} |`,
  );
  if (!same || process.env.VERBOSE) {
    details.push(`### ${file}\nBun:      ${JSON.stringify(bunRes)}\nRolldown: ${JSON.stringify(rdRes)}\n`);
  }
}
console.log("| fixture | Bun KB | Rolldown KB | Bun ms | Rolldown ms in-process (wall incl. spawn) | inputs Bun/Rolldown | sandbox result |");
console.log("| --- | --- | --- | --- | --- | --- | --- |");
console.log(rows.join("\n"));
if (details.length) console.log("\n" + details.join("\n"));
rmSync(sitesDir, { recursive: true, force: true });
process.exit(0);
