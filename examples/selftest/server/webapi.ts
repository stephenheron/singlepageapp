// The sandbox's web and node APIs, checked against known values. Written in
// TypeScript and importing shared code and an npm package, so it also checks
// that `singlepage watch` bundles all three.
import { createHash, createHmac, randomBytes } from "node:crypto";
import ms from "ms";
import { FOX, HMAC_KEY_FOX, SHA256_ABC, sum } from "../shared/vectors.js";

type Check = () => boolean | Promise<boolean>;

const hex = (buf: ArrayBuffer): string =>
  [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
const utf8 = (s: string) => new TextEncoder().encode(s);

const checks: Record<string, Check> = {
  "crypto.randomUUID": () =>
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()),
  "crypto.getRandomValues": () => crypto.getRandomValues(new Uint8Array(32)).some((b) => b !== 0),
  "crypto.subtle.digest SHA-256": async () =>
    hex(await crypto.subtle.digest("SHA-256", utf8("abc"))) === SHA256_ABC,
  "crypto.subtle HMAC sign + verify": async () => {
    const key = await crypto.subtle.importKey("raw", utf8("key"), { name: "HMAC", hash: "SHA-256" }, false, [
      "sign",
      "verify",
    ]);
    const sig = await crypto.subtle.sign("HMAC", key, utf8(FOX));
    return hex(sig) === HMAC_KEY_FOX && (await crypto.subtle.verify("HMAC", key, sig, utf8(FOX)));
  },
  "node:crypto createHash": () => createHash("sha256").update("abc").digest("hex") === SHA256_ABC,
  "node:crypto createHmac": () => createHmac("sha256", "key").update(FOX).digest("hex") === HMAC_KEY_FOX,
  "node:crypto randomBytes": () => randomBytes(16).length === 16,
  "TextEncoder / TextDecoder": () => new TextDecoder().decode(utf8("héllo ✓")) === "héllo ✓",
  "atob / btoa": () => btoa("hi") === "aGk=" && atob("aGk=") === "hi",
  Buffer: () => Buffer.from("hi").toString("base64") === "aGk=" && Buffer.from("aGk=", "base64").toString() === "hi",
  "URL / URLSearchParams": () => {
    const u = new URL("https://a.example/p?x=1&y=two%20words#h");
    return u.hostname === "a.example" && u.searchParams.get("y") === "two words" && new URLSearchParams({ a: "1 2" }).toString() === "a=1+2";
  },
  structuredClone: () => {
    const o = { a: [1, { b: 2 }], d: new Date(0) };
    const c = structuredClone(o);
    return c !== o && (c.a[1] as { b: number }).b === 2 && c.d instanceof Date;
  },
  "Headers / Request / Response": async () => {
    const h = new Headers({ "X-A": "1" });
    const r = new Response(JSON.stringify({ x: 1 }), { status: 201, headers: h });
    return h.get("x-a") === "1" && r.status === 201 && (await r.json()).x === 1 && new Request("https://a.example/", { method: "POST" }).method === "POST";
  },
  setTimeout: () =>
    new Promise((resolve) => {
      const t0 = Date.now();
      setTimeout(() => resolve(Date.now() - t0 >= 45), 50);
    }),
  "setInterval / clearInterval": () =>
    new Promise((resolve) => {
      let n = 0;
      const id = setInterval(() => {
        if (++n === 3) {
          clearInterval(id);
          resolve(true);
        }
      }, 10);
    }),
  AbortController: () => {
    const c = new AbortController();
    c.abort();
    return c.signal.aborted;
  },
  "TypeScript + shared module": () => sum(2, 3) === 5,
  "npm package (ms)": () => ms("2h") === 7_200_000,
};

export default async (req: unknown, ctx: { json: (d: unknown) => unknown }) => {
  const results: Record<string, { ok: boolean; got?: string }> = {};
  for (const [name, check] of Object.entries(checks)) {
    try {
      const v = await check();
      results[name] = v === true ? { ok: true } : { ok: false, got: String(v) };
    } catch (e) {
      results[name] = { ok: false, got: String(e) };
    }
  }
  return ctx.json(results);
};
