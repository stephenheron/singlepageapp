// jsonwebtoken RS256: KeyObject, createSign/createVerify, PEM keys and an
// X.509 certificate (how identity providers often publish keys).
import jwt from "jsonwebtoken";
import { RSA_PRIVATE, RSA_PUBLIC, RSA_CERT, NODE_RS256 } from "../keys";
export default (req: any, ctx: any) => {
  const token = jwt.sign({ sub: "u1" }, RSA_PRIVATE, { algorithm: "RS256", noTimestamp: true });
  const sub = (jwt.verify(token, RSA_PUBLIC, { algorithms: ["RS256"] }) as any).sub;
  const fromNode = (jwt.verify(NODE_RS256, RSA_CERT) as any).sub;
  const err = (f: () => unknown) => { try { f(); return "verified"; } catch (e: any) { return e.name + ": " + e.message; } };
  return ctx.json({
    token, sub, fromNode,
    tampered: err(() => jwt.verify(token.slice(0, -6) + "AAAAAA", RSA_PUBLIC)),
    secretForRsa: err(() => jwt.verify(token, "s3cret")),
    publicForHs: err(() => jwt.verify(jwt.sign({}, "s3cret"), RSA_PUBLIC)),
  });
};
