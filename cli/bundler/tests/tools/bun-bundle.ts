// The Bun side of tests/corpus.rs: bundle each entry with src/bundle.ts's
// bundleEntry (the bundler the Bun CLI uses today) and print the results as
// JSON on stdout: { "<rel>": { ok, code?, error?, inputs? }, ... }.
//
//   bun cli/bundler/tests/tools/bun-bundle.ts <project-dir> <rel>...
import { join } from "node:path";

const [project, ...rels] = process.argv.slice(2);
if (!project || rels.length === 0) {
  console.error("usage: bun-bundle.ts <project-dir> <rel>...");
  process.exit(2);
}
const { bundleEntry } = await import(join(import.meta.dir, "../../../../src/bundle.ts"));
const out: Record<string, unknown> = {};
for (const rel of rels) out[rel] = await bundleEntry(rel, project);
process.stdout.write(JSON.stringify(out));
