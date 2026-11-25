// Web Crypto (crypto.subtle HMAC) via jose's exports map.
import { SignJWT, jwtVerify, base64url } from "jose";
export default async (req: any, ctx: any) => {
  const key = new TextEncoder().encode("s3cret-s3cret-s3cret-s3cret-0000");
  const token = await new SignJWT({ role: "admin" }).setProtectedHeader({ alg: "HS256" }).setSubject("u1").sign(key);
  const { payload } = await jwtVerify(token, key);
  return ctx.json({ token, sub: payload.sub, b64: base64url.encode("hi?") });
};
