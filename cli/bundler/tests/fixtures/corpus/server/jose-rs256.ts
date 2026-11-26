// jose RS256 over crypto.subtle (RSASSA-PKCS1-v1_5): PKCS#8, SPKI, X.509 and a
// JWKS, and a token signed by Node.
import { SignJWT, jwtVerify, importPKCS8, importSPKI, importX509, createLocalJWKSet } from "jose";
import { RSA_PRIVATE, RSA_PUBLIC, RSA_CERT, RSA_JWK_PUBLIC, NODE_RS256 } from "../keys";
export default async (req: any, ctx: any) => {
  const priv = await importPKCS8(RSA_PRIVATE, "RS256");
  const token = await new SignJWT({ role: "admin" }).setProtectedHeader({ alg: "RS256", kid: "k1" }).setSubject("u1").sign(priv);
  const { payload } = await jwtVerify(token, await importSPKI(RSA_PUBLIC, "RS256"));
  const jwks = createLocalJWKSet({ keys: [{ ...RSA_JWK_PUBLIC, kid: "k1", alg: "RS256", use: "sig" }] });
  let tampered = "";
  try { await jwtVerify(token.slice(0, -6) + "AAAAAA", jwks); tampered = "verified"; } catch (e: any) { tampered = e.code; }
  return ctx.json({
    token, sub: payload.sub,
    viaJwks: (await jwtVerify(token, jwks)).payload.sub,
    fromNode: (await jwtVerify(NODE_RS256, await importX509(RSA_CERT, "RS256"))).payload.sub,
    tampered,
  });
};
