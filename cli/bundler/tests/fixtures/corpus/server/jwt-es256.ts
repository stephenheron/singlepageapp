// jsonwebtoken ES256 / ES384: ECDSA through createSign/createVerify (DER
// signatures, converted to JOSE form by ecdsa-sig-formatter).
import jwt from "jsonwebtoken";
import crypto from "crypto";
import { EC_PRIVATE, EC_PUBLIC, EC384_JWK_PUBLIC, NODE_ES256, NODE_ES384 } from "../keys";
export default (req: any, ctx: any) => {
  const token = jwt.sign({ sub: "u1" }, EC_PRIVATE, { algorithm: "ES256", noTimestamp: true });
  const sub = (jwt.verify(token, EC_PUBLIC) as any).sub;
  const p384 = crypto.createPublicKey({ key: EC384_JWK_PUBLIC, format: "jwk" });
  const err = (f: () => unknown) => { try { f(); return "verified"; } catch (e: any) { return e.name + ": " + e.message; } };
  return ctx.json({
    token, sub,
    fromNode: (jwt.verify(NODE_ES256, EC_PUBLIC) as any).sub,
    es384: (jwt.verify(NODE_ES384, p384) as any).sub,
    details: [p384.asymmetricKeyType, p384.asymmetricKeyDetails],
    wrongCurve: err(() => jwt.verify(NODE_ES384, EC_PUBLIC)),
    tampered: err(() => jwt.verify(NODE_ES256.slice(0, -6) + "AAAAAA", EC_PUBLIC)),
  });
};
