// The caller's identity and private store, seen from the server.
// GET ?key=k reads ctx.user.kv; POST { key, value } writes it.
export default async (req, ctx) => {
  if (!ctx.user) return ctx.json({ error: "no user" }, { status: 500 });
  if (req.method === "POST") {
    const { key, value } = JSON.parse(req.body);
    await ctx.user.kv.set(key, value);
  }
  return ctx.json({
    id: ctx.user.id,
    value: req.query.key ? ((await ctx.user.kv.get(req.query.key)) ?? null) : null,
    keys: await ctx.user.kv.keys(),
  });
};
