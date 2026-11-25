// Pure-JS Node built-ins straight from site code.
import path from "node:path";
import { EventEmitter } from "events";
// Named imports: Bun's own util fallback has no `format` on its default export.
import { format, inspect, promisify } from "util";
import { URL as NodeURL, parse as parseUrl } from "url";
import querystring from "querystring";
import { StringDecoder } from "string_decoder";
import assert from "assert";
import { Readable } from "stream";
import { Buffer } from "node:buffer";
export default async (req: any, ctx: any) => {
  const e = new EventEmitter(); let got: any[] = []; e.on("x", (...a) => got.push(...a)); e.emit("x", 1, 2);
  const dec = new StringDecoder("utf8"); const euro = Buffer.from("€");
  const parts = dec.write(euro.subarray(0, 1)) + dec.write(euro.subarray(1)) + dec.end();
  let assertMsg = ""; try { assert.strictEqual(1, 2, "nope"); } catch (err: any) { assertMsg = err.message; }
  const chunks: string[] = []; const rs = new Readable({ read() {} }); rs.push("a"); rs.push("bc"); rs.push(null);
  for await (const c of rs) chunks.push(String(c));
  return ctx.json({
    join: path.join("/a/b", "../c", "d.txt"), ext: path.extname("x.tar.gz"), rel: path.relative("/a/b", "/a/c/d"),
    events: got, fmt: format("%s=%d %j", "n", 42, { a: 1 }), inspect: inspect({ a: [1, { b: 2 }] }),
    promisify: typeof promisify, url: parseUrl("http://u:p@host:8080/p/a?x=1#h").port, nodeURL: new NodeURL("http://x/y?z=1").searchParams.get("z"),
    qs: querystring.stringify({ a: [1, 2], b: "c d" }), qsParse: querystring.parse("a=1&a=2&b=c%20d"),
    decoder: parts, assertMsg, stream: chunks.join(""),
  });
};
