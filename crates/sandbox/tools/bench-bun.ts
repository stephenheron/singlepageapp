// The scenarios of crates/sandbox/tests/bench.rs against the Bun sandbox
// (src/sandbox.ts's runModule), for comparison:
//
//   bun crates/sandbox/tools/bench-bun.ts
//
// Uses a temp sites dir (SINGLEPAGE_SITES_DIR must be set before config.ts loads,
// so the sandbox is imported dynamically).
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = mkdtempSync(join(tmpdir(), "sp-bench-"));
process.env.SINGLEPAGE_SITES_DIR = dir;
const { runModule, __allowFetchHostsForTests } = await import("../../../src/sandbox.ts");

const target = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response("x".repeat(1024 * 1024)) });
__allowFetchHostsForTests([`127.0.0.1:${target.port}`]);
const origin = `http://127.0.0.1:${target.port}`;

const SITE = "bench";
const write = (rel: string, src: string) => Bun.write(join(dir, SITE, rel), src);
const run = (rel: string, input: unknown = {}, deadlineMs = 10_000) => runModule(SITE, rel, input, { deadlineMs });
const pct = (v: number[], p: number) => [...v].sort((a, b) => a - b)[Math.round((v.length - 1) * p)]!;
const fmt = (ms: number) => (ms < 1 ? `${(ms * 1000).toFixed(1)}µs` : `${ms.toFixed(2)}ms`);

const cold: number[] = [];
for (let i = 0; i < 30; i++) {
  await write(`server/cold${i}.js`, "export default () => 1;");
  const t = performance.now();
  await run(`server/cold${i}.js`);
  cold.push(performance.now() - t);
}
console.log(`cold build: median ${fmt(pct(cold, 0.5))}, p90 ${fmt(pct(cold, 0.9))}`);

await write("server/warm.js", "export default (req) => ({ ok: true });");
await run("server/warm.js");
const warm: number[] = [];
for (let i = 0; i < 2000; i++) {
  const t = performance.now();
  await run("server/warm.js");
  warm.push(performance.now() - t);
}
console.log(`warm call: median ${fmt(pct(warm, 0.5))}, p99 ${fmt(pct(warm, 0.99))}`);

const CPU = "export default () => { let s = 0; for (let i = 0; i < 2e5; i++) s += i % 7; return s; };";
await write("server/cpu.js", CPU);
const many: string[] = [];
for (let i = 0; i < 64; i++) {
  await write(`server/many${i}.js`, CPU);
  many.push(`server/many${i}.js`);
}
async function throughput(rels: string[], c: number, ms = 2000): Promise<number> {
  const t0 = performance.now();
  let n = 0;
  await Promise.all(
    Array.from({ length: c }, async (_, i) => {
      while (performance.now() - t0 < ms) {
        const r = await run(rels[i % rels.length]!);
        if (!r.ok) throw new Error(JSON.stringify(r));
        n++;
      }
    }),
  );
  return n / ((performance.now() - t0) / 1000);
}
for (const c of [1, 8, 64]) {
  const a = await throughput(["server/warm.js"], c);
  const b = await throughput(["server/cpu.js"], c);
  const m = await throughput(many, c);
  console.log(`throughput c=${String(c).padStart(2)}: trivial one handler ${a.toFixed(0).padStart(8)}/s | cpu one handler ${b.toFixed(0).padStart(6)}/s | cpu 64 handlers ${m.toFixed(0).padStart(6)}/s`);
}

Bun.gc(true);
const before = process.memoryUsage().rss;
const n = 200;
for (let i = 0; i < n; i++) {
  await write(`server/mem${i}.js`, "export default () => 1;");
  await run(`server/mem${i}.js`);
}
Bun.gc(true);
const after = process.memoryUsage().rss;
console.log(`idle contexts: RSS +${((after - before) / 1024).toFixed(0)} KB for ${n} -> ${((after - before) / 1024 / n).toFixed(0)} KB each`);

const cases: [string, string][] = [
  ["TextEncoder.encode(2 MB string)", "const s = 'x'.repeat(2 * 1024 * 1024); const t = Date.now(); new TextEncoder().encode(s); return Date.now() - t;"],
  ["TextEncoder.encode(1 MB string)", "const s = 'x'.repeat(1024 * 1024); const t = Date.now(); new TextEncoder().encode(s); return Date.now() - t;"],
  ["TextEncoder.encode(256 KB string)", "const s = 'x'.repeat(256 * 1024); const t = Date.now(); new TextEncoder().encode(s); return Date.now() - t;"],
  ["Response.arrayBuffer() on 1 MB", `const r = await fetch('${origin}/'); const t = Date.now(); await r.arrayBuffer(); return Date.now() - t;`],
];
for (const [name, body] of cases) {
  const rel = `server/case${cases.findIndex((c) => c[0] === name)}.js`;
  await write(rel, `export default async () => { ${body} };`);
  const r = await run(rel, {}, 120_000);
  console.log(`${name}: ${r.ok ? `${r.value} ms` : `failed: ${r.error}`}`);
}
target.stop(true);
process.exit(0);
