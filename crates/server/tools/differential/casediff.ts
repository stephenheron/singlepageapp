// Per-case diff summary of two raw.ts outputs.
const parse = (f: string) => {
  const m = new Map<string, string>();
  for (const block of (require("fs").readFileSync(f, "utf8") as string).split("### ").slice(1)) {
    const nl = block.indexOf("\n");
    m.set(block.slice(0, nl), block.slice(nl + 1));
  }
  return m;
};
const a = parse(process.argv[2]!), b = parse(process.argv[3]!);
let same = 0;
for (const [k, v] of a) {
  if (b.get(k) === v) { same++; continue; }
  const sa = v.split("\n")[0]!.trim(), sb = (b.get(k) ?? "").split("\n")[0]!.trim();
  console.log(`${k.padEnd(34)} | bun: ${sa.padEnd(40)} | rust: ${sb}`);
}
console.log(`${same}/${a.size} identical`);
