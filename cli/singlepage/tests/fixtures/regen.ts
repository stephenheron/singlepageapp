#!/usr/bin/env bun
/**
 * Regenerates the golden files in ./golden from the Bun CLI (src/cli.ts).
 *
 *   bun cli/singlepage/tests/fixtures/regen.ts            # all scenarios
 *   bun cli/singlepage/tests/fixtures/regen.ts init-fresh # some
 *
 * Each scenario in scenarios.json runs `bun src/cli.ts <args>` in a fresh temp
 * project (seeded with `files`, stdin from `stdin`, env = PATH + HOME + `env`)
 * against a stub management API that answers from the scenario's `routes` and
 * records every request. The golden captures the exit code, stdout, stderr,
 * every file in the project afterwards and the requests. cli/singlepage/tests/
 * golden.rs replays the same scenarios against the Rust binary and compares.
 *
 * The stub's port is written as `PORT` (inputs and outputs). File uploads
 * omit content-type (the Bun CLI sends a MIME type per extension, the Rust
 * CLI none; neither server reads it), and bundle bodies are reduced to their
 * first line (Bun.build and Rolldown output differ; the bundler crate has its
 * own comparison).
 */
import { mkdtempSync, mkdirSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const HERE = import.meta.dir;
const REPO = resolve(HERE, "../../../..");
const CLI = join(REPO, "src/cli.ts");

type Route = { method: string; path?: string; prefix?: string; status: number; json?: unknown; text?: string };
type Scenario = {
  name: string;
  dir?: string;
  args: string[];
  stdin?: string;
  env?: Record<string, string>;
  files?: Record<string, string>;
  routes?: Route[];
  watch?: boolean;
  stderr?: "first-line";
};
type Req = { method: string; path: string; authorization: string | null; contentType?: string | null; body: string };

const scenarios: Scenario[] = JSON.parse(readFileSync(join(HERE, "scenarios.json"), "utf8"));
const only = process.argv.slice(2);

let current: Scenario | null = null;
let requests: Req[] = [];
const server = Bun.serve({
  port: 0,
  hostname: "127.0.0.1",
  async fetch(req) {
    const u = new URL(req.url);
    const path = u.pathname + u.search;
    const isFile = u.pathname.endsWith("/files");
    let body = await req.text();
    const m = /^\/\/ Bundled by singlepage from .*/.exec(body);
    if (isFile && m) body = m[0];
    requests.push({
      method: req.method,
      path,
      authorization: req.headers.get("authorization"),
      ...(isFile ? {} : { contentType: req.headers.get("content-type") }),
      body: norm(body),
    });
    const route = current?.routes?.find(
      (r) => r.method === req.method && (r.path === path || (r.prefix !== undefined && path.startsWith(r.prefix))),
    );
    if (!route) return Response.json({ error: "no stub route" }, { status: 599 });
    if (route.text !== undefined) return new Response(route.text, { status: route.status });
    return Response.json(route.json ?? {}, { status: route.status });
  },
});
const PORT = String(server.port);
const norm = (s: string) => s.replaceAll(`127.0.0.1:${PORT}`, "127.0.0.1:PORT");
const denorm = (s: string) => s.replaceAll("127.0.0.1:PORT", `127.0.0.1:${PORT}`);

function listFiles(root: string, rel = ""): string[] {
  const out: string[] = [];
  for (const name of readdirSync(join(root, rel)).sort()) {
    const r = rel ? `${rel}/${name}` : name;
    if (statSync(join(root, r)).isDirectory()) out.push(...listFiles(root, r));
    else out.push(r);
  }
  return out;
}

async function run(s: Scenario) {
  const tmp = realpathSync(mkdtempSync(join(tmpdir(), "sp-golden-")));
  const project = join(tmp, s.dir ?? "proj");
  mkdirSync(project, { recursive: true });
  for (const [rel, text] of Object.entries(s.files ?? {})) {
    mkdirSync(dirname(join(project, rel)), { recursive: true });
    writeFileSync(join(project, rel), denorm(text));
  }
  current = s;
  requests = [];
  const proc = Bun.spawn(["bun", CLI, ...s.args], {
    cwd: project,
    env: { PATH: process.env.PATH!, HOME: tmp, ...(s.env ?? {}) },
    stdin: new TextEncoder().encode(denorm(s.stdin ?? "")),
    stdout: "pipe",
    stderr: "pipe",
  });
  let stdout = "";
  const outDone = (async () => {
    const dec = new TextDecoder();
    for await (const chunk of proc.stdout as ReadableStream<Uint8Array>) stdout += dec.decode(chunk);
  })();
  if (s.watch) {
    const deadline = Date.now() + 20_000;
    while (!stdout.includes("Ctrl-C to stop.") && proc.exitCode === null) {
      if (Date.now() > deadline) { proc.kill(); throw new Error(`${s.name}: watch never got ready:\n${stdout}\n${JSON.stringify(requests)}\n${await new Response(proc.stderr as ReadableStream).text()}`); }
      await Bun.sleep(20);
    }
    proc.kill("SIGINT");
  }
  const exit = await proc.exited;
  await outDone;
  let stderr = await new Response(proc.stderr as ReadableStream).text();
  if (s.stderr === "first-line") stderr = stderr.split("\n")[0]!;
  const files: Record<string, string> = {};
  for (const rel of listFiles(project)) files[rel] = norm(readFileSync(join(project, rel), "utf8"));
  rmSync(tmp, { recursive: true, force: true });

  const golden: Record<string, unknown> = { exit };
  if (s.watch) {
    golden.stdoutLines = norm(stdout).split("\n").sort();
    golden.stderrLines = norm(stderr).split("\n").sort();
    requests.sort((a, b) => (a.method + a.path < b.method + b.path ? -1 : 1));
  } else {
    golden.stdout = norm(stdout);
    golden.stderr = norm(stderr);
  }
  golden.files = files;
  golden.requests = requests;
  mkdirSync(join(HERE, "golden"), { recursive: true });
  writeFileSync(join(HERE, "golden", `${s.name}.json`), JSON.stringify(golden, null, 2) + "\n");
  console.log(`${s.name}: exit ${exit}, ${requests.length} request(s)`);
}

for (const s of scenarios) if (!only.length || only.includes(s.name)) await run(s);
server.stop(true);
