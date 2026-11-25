// exports conditions + browser field (nanoid's browser build, uuid's non-node build).
import { nanoid, customAlphabet } from "nanoid";
import { v4, v5, validate, version } from "uuid";
export default (req: any, ctx: any) => {
  const id = nanoid();
  const u = v4();
  return ctx.json({
    nanoid: id.length, custom: /^[ab]{8}$/.test(customAlphabet("ab", 8)()),
    v4: validate(u) && version(u), v5: v5("hello", "6ba7b810-9dad-11d1-80b4-00c04fd430c8"),
  });
};
