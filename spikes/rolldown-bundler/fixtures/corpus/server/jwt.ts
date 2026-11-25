// node:crypto HMAC + Buffer + stream/util polyfills (jws/jwa), CommonJS.
import jwt from "jsonwebtoken";
export default (req: any, ctx: any) => {
  const token = jwt.sign({ sub: "u1", role: "admin" }, "s3cret", { algorithm: "HS256", noTimestamp: true });
  const decoded = jwt.verify(token, "s3cret") as any;
  let bad = "";
  try { jwt.verify(token, "wrong"); } catch (e: any) { bad = e.name + ": " + e.message; }
  return ctx.json({ token, sub: decoded.sub, bad });
};
