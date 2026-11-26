// Outbound fetch: a public host works; loopback, private and metadata hosts
// are refused by the SSRF guard.
export default async (req, ctx) => {
  const pub = await ctx.fetch("https://example.com/");
  const text = await pub.text();
  const blocked = {};
  for (const url of [
    "http://127.0.0.1/",
    "http://localhost/",
    "http://10.0.0.1/",
    "http://192.168.1.1/",
    "http://169.254.169.254/latest/meta-data/",
    "http://[::1]/",
  ]) {
    try {
      const r = await fetch(url);
      blocked[url] = `NOT BLOCKED: ${r.status}`;
    } catch (e) {
      blocked[url] = String(e.message ?? e);
    }
  }
  return ctx.json({
    public: { status: pub.status, ok: pub.ok, type: pub.headers.get("content-type"), hasTitle: text.includes("Example Domain") },
    blocked,
  });
};
