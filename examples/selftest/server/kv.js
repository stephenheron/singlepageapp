// Server-side KV with full access (classes, private keys), driven by the page:
// POST { op, key, value?, class?, prefix? }.
export default async (req, ctx) => {
  const { op, key, value, class: cls, prefix } = JSON.parse(req.body || "{}");
  switch (op) {
    case "set":
      await ctx.kv.set(key, value, cls ? { class: cls } : undefined);
      return ctx.json({ ok: true });
    case "get":
      return ctx.json({ value: (await ctx.kv.get(key)) ?? null });
    case "setClass":
      await ctx.kv.setClass(key, cls);
      return ctx.json({ ok: true });
    case "keys":
      return ctx.json({ keys: await ctx.kv.keys() });
    case "removePrefix": {
      const keys = (await ctx.kv.keys()).filter((k) => k.startsWith(prefix));
      for (const k of keys) await ctx.kv.remove(k);
      return ctx.json({ removed: keys.length });
    }
    default:
      return ctx.json({ error: `unknown op ${op}` }, { status: 400 });
  }
};
