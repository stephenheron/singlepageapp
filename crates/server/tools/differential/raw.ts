// Raw-socket HTTP/1.1 prober: sends exact request bytes, prints a canonical
// form of the response (status, sorted lowercase headers minus date, body).
// Usage: bun raw.ts <port> <cases.json> [--keep-cookie]
import { connect } from "node:net";
import { createHash } from "node:crypto";

type Case = {
  name: string;
  raw?: string; // full raw request (\r\n already in place); {PORT} substituted
  method?: string;
  path?: string;
  host?: string | null; // null = omit Host
  headers?: [string, string][];
  body?: string;
  bodyLen?: number; // send N 'a' bytes
};

function build(c: Case, port: number): Buffer {
  if (c.raw) return Buffer.from(c.raw.replaceAll("{PORT}", String(port)), "latin1");
  const lines = [`${c.method ?? "GET"} ${c.path ?? "/"} HTTP/1.1`];
  if (c.host !== null) lines.push(`Host: ${c.host ?? "localhost"}`);
  for (const [k, v] of c.headers ?? []) lines.push(`${k}: ${v}`);
  let body = Buffer.alloc(0);
  if (c.body !== undefined) body = Buffer.from(c.body);
  if (c.bodyLen !== undefined) body = Buffer.alloc(c.bodyLen, "a");
  if (body.length || c.body !== undefined) lines.push(`Content-Length: ${body.length}`);
  lines.push("Connection: close", "", "");
  return Buffer.concat([Buffer.from(lines.join("\r\n"), "latin1"), body]);
}

function send(port: number, data: Buffer): Promise<Buffer> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    const s = connect(port, "127.0.0.1", () => s.write(data));
    const done = () => resolve(Buffer.concat(chunks));
    s.on("data", (d) => chunks.push(d));
    s.on("end", done);
    s.on("error", done);
    s.setTimeout(3000, () => { s.destroy(); done(); });
  });
}

function dechunk(b: Buffer): Buffer {
  const out: Buffer[] = [];
  let i = 0;
  while (i < b.length) {
    const nl = b.indexOf("\r\n", i);
    if (nl < 0) break;
    const n = parseInt(b.subarray(i, nl).toString(), 16);
    if (!n) break;
    out.push(b.subarray(nl + 2, nl + 2 + n));
    i = nl + 2 + n + 2;
  }
  return Buffer.concat(out);
}

function canon(resp: Buffer, keepCookie: boolean): string {
  const sep = resp.indexOf("\r\n\r\n");
  if (sep < 0) return `<no response> ${JSON.stringify(resp.toString("latin1"))}`;
  const head = resp.subarray(0, sep).toString("latin1").split("\r\n");
  let body = resp.subarray(sep + 4);
  const status = head[0]!;
  const hdrs = head.slice(1).map((l) => {
    const i = l.indexOf(":");
    return [l.slice(0, i).toLowerCase(), l.slice(i + 1).trim()] as [string, string];
  });
  if (hdrs.some(([k, v]) => k === "transfer-encoding" && v === "chunked")) body = dechunk(body);
  const shown = hdrs
    .filter(([k]) => k !== "date" && k !== "connection")
    .filter(([k]) => keepCookie || k !== "set-cookie")
    .map(([k, v]) => (k === "set-cookie" ? [k, v.replace(/sp_uid=[^;]+/, "sp_uid=<id>")] : [k, v]))
    .map(([k, v]) => `${k}: ${v}`)
    .sort();
  const text = body.toString("utf8");
  const printable = !text.includes("�") && body.length < 3000;
  const bodyRepr = printable
    ? JSON.stringify(text)
    : `<${body.length} bytes sha256=${createHash("sha256").update(body).digest("hex").slice(0, 16)}>`;
  return [status, ...shown, `body: ${bodyRepr}`].join("\n  ");
}

const port = Number(process.argv[2]);
const cases: Case[] = JSON.parse(await Bun.file(process.argv[3]!).text());
const keepCookie = process.argv.includes("--keep-cookie");
for (const c of cases) {
  const resp = await send(port, build(c, port));
  console.log(`### ${c.name}\n  ${canon(resp, keepCookie)}`);
}
