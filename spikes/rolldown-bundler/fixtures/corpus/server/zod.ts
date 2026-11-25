import { z } from "zod";
const User = z.object({ name: z.string().min(2), age: z.number().int().positive(), email: z.string().email() });
export default (req: any, ctx: any) => {
  const ok = User.safeParse({ name: "Ada", age: 36, email: "ada@example.com" });
  const bad = User.safeParse({ name: "A", age: -1, email: "nope" });
  return ctx.json({ ok: ok.success, issues: bad.success ? [] : bad.error.issues.map((i) => i.path.join(".") + ":" + i.code) });
};
