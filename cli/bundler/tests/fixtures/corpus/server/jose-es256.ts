// jose ES256 / ES384 over crypto.subtle (ECDSA): JWKs (private and public),
// SPKI, and tokens signed by Node.
import { SignJWT, jwtVerify, importJWK, importSPKI, exportJWK } from "jose";
import { EC_JWK_PRIVATE, EC_JWK_PUBLIC, EC_PUBLIC, EC384_JWK_PUBLIC, NODE_ES256, NODE_ES384 } from "../keys";
export default async (req: any, ctx: any) => {
  const priv = await importJWK(EC_JWK_PRIVATE, "ES256");
  const token = await new SignJWT({ role: "admin" }).setProtectedHeader({ alg: "ES256" }).setSubject("u1").sign(priv);
  const pub = await importJWK(EC_JWK_PUBLIC, "ES256");
  let wrongKey = "";
  try { await jwtVerify(NODE_ES384, pub); wrongKey = "verified"; } catch (e: any) { wrongKey = e.name + ": " + e.message; }
  let exported = "";
  try { exported = JSON.stringify(await exportJWK(pub)); } catch (e: any) { exported = e.name; }
  return ctx.json({
    sub: (await jwtVerify(token, pub)).payload.sub,
    viaSpki: (await jwtVerify(token, await importSPKI(EC_PUBLIC, "ES256"))).payload.sub,
    fromNode: (await jwtVerify(NODE_ES256, pub)).payload.sub,
    es384: (await jwtVerify(NODE_ES384, await importJWK(EC384_JWK_PUBLIC, "ES384"))).payload.sub,
    signatureLength: token.split(".")[2].length,
    wrongKey, exported,
  });
};
