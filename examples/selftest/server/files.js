// ctx.files, the site's stored files. GET ?run=<prefix> runs every check
// and returns { name: { ok, got? } }; GET ?op=response&key= answers with
// ctx.files.response(key) (a private object, streamed by the server); POST
// { op: "publish", run } stores the objects the page then fetches from
// /__files, and { op: "cleanup", run } deletes everything under the run.

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const text = (bytes) => new TextDecoder().decode(bytes);

function checks(files, run) {
  const k = (name) => `${run}files/${name}`;
  return {
    "put and get: a string, then bytes": () => {
      const a = files.put(k("a.txt"), "héllo");
      const got = files.get(k("a.txt"));
      const b = files.put(k("b.bin"), new Uint8Array([0, 1, 255]));
      const bin = files.get(k("b.bin"));
      return (
        (a.size === 6 && a.contentType === "text/plain; charset=utf-8" && !a.public &&
          text(got.bytes) === "héllo" && got.sha256 === a.sha256 &&
          b.contentType === "application/octet-stream" && same([...bin.bytes], [0, 1, 255])) ||
        JSON.stringify({ a, b })
      );
    },
    "a ranged get reads part of an object": () => {
      const part = files.get(k("a.txt"), { offset: 1, length: 3 });
      return same([...part.bytes], [195, 169, 108]) || JSON.stringify([...part.bytes]);
    },
    "missing objects are null / false, never a throw": () => {
      const r = [files.get(k("nope")), files.head(k("nope")), files.delete(k("nope"))];
      return same(r, [null, null, false]) || JSON.stringify(r);
    },
    "list: one level with a delimiter, then everything": () => {
      files.put(k("dir/c.txt"), "c");
      const top = files.list({ prefix: k(""), delimiter: "/" });
      const all = files.list({ prefix: k("") });
      return (
        (same(top.prefixes, [k("dir/")]) && same(top.objects.map((o) => o.key), [k("a.txt"), k("b.bin")]) &&
          all.objects.length === 3 && all.next === null) ||
        JSON.stringify({ top, all })
      );
    },
    "copy keeps the bytes; setPublic flips the flag": () => {
      const c = files.copy(k("a.txt"), k("copy.txt"));
      files.setPublic(k("copy.txt"), true);
      const h = files.head(k("copy.txt"));
      return (c.sha256 === files.head(k("a.txt")).sha256 && h.public === true) || JSON.stringify({ c, h });
    },
    "ifNoneMatch: '*' refuses an existing key": () => {
      try {
        files.put(k("a.txt"), "x", { ifNoneMatch: "*" });
        return "did not throw";
      } catch (e) {
        return e.message === "precondition failed" || e.message;
      }
    },
    "url percent-encodes each segment": () =>
      files.url("a b/c?d") === "/__files/a%20b/c%3Fd" || files.url("a b/c?d"),
    "more than 16 MiB per call is a RangeError": () => {
      try {
        files.put(k("big"), new Uint8Array(16 * 1024 * 1024 + 1));
        return "did not throw";
      } catch (e) {
        return e instanceof RangeError || String(e);
      }
    },
  };
}

export default async (req, ctx) => {
  if (req.method === "POST") {
    const { op, run } = JSON.parse(req.body || "{}");
    if (op === "publish") {
      const pub = ctx.files.put(`${run}pub/hello.txt`, "public hello", { public: true });
      ctx.files.put(`${run}pub/page.html`, "<script>parent.pwned = 1</script>", { contentType: "text/html", public: true });
      ctx.files.put(`${run}pub/secret.txt`, "private");
      return ctx.json({
        hello: ctx.files.url(pub.key),
        page: ctx.files.url(`${run}pub/page.html`),
        secret: ctx.files.url(`${run}pub/secret.txt`),
        etag: `"${pub.sha256}"`,
      });
    }
    if (op === "cleanup") {
      let removed = 0;
      for (let after = null; ; ) {
        const page = ctx.files.list({ prefix: run, after });
        for (const o of page.objects) removed += ctx.files.delete(o.key) ? 1 : 0;
        if (!page.next) break;
        after = page.next;
      }
      return ctx.json({ removed });
    }
    return ctx.json({ error: `unknown op ${op}` }, { status: 400 });
  }
  if (req.query.op === "response") {
    return ctx.files.response(req.query.key, { download: req.query.download });
  }
  const run = req.query.run;
  if (!run) return ctx.json({ error: "?run= is required" }, { status: 400 });
  const results = {};
  for (const [name, check] of Object.entries(checks(ctx.files, run))) {
    try {
      const v = check();
      results[name] = v === true ? { ok: true } : { ok: false, got: String(v) };
    } catch (e) {
      results[name] = { ok: false, got: String(e?.message ?? e) };
    }
  }
  return ctx.json(results);
};
