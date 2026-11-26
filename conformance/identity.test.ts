// Anonymous identity: the signed sp_uid cookie, /__me, /__me/kv, and ctx.user.
import { test, expect, beforeAll, afterAll, describe } from "bun:test";
import { randomUUID } from "node:crypto";
import {
  startServer,
  derivedAuthSecret,
  signUid,
  CookieJar,
  type TestServer,
  type CreatedSite,
} from "./harness.ts";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const MAX_AGE = 400 * 24 * 60 * 60;

let srv: TestServer;
let a: CreatedSite;
let b: CreatedSite;
let secret: string;

beforeAll(async () => {
  srv = await startServer();
  a = await srv.createSite("id-a");
  b = await srv.createSite("id-b");
  secret = derivedAuthSecret(srv.token);
  await srv.upload(a.name, a.deployKey, "public/p.txt", "p");
  await srv.upload(b.name, b.deployKey, "public/p.txt", "p");
});
afterAll(() => srv?.stop());

/** Parse `<name>=<value>; attrs...` from a response's Set-Cookie list
 * (`sp_uid`, or `__Host-sp_uid` over https). */
function spUid(
  r: Response,
  name = "sp_uid",
): { value: string; uuid: string; sig: string; attrs: string } | null {
  const c = r.headers.getSetCookie().find((x) => x.startsWith(`${name}=`));
  if (!c) return null;
  const semi = c.indexOf(";");
  const value = c.slice(name.length + 1, semi);
  const dot = value.lastIndexOf(".");
  return { value, uuid: value.slice(0, dot), sig: value.slice(dot + 1), attrs: c.slice(semi) };
}

describe("sp_uid cookie", () => {
  test("is minted on first contact with exact attributes", async () => {
    const r = await srv.fetch(a.name, "/p.txt");
    const setCookies = r.headers.getSetCookie();
    expect(setCookies.length).toBe(1);
    const c = spUid(r)!;
    expect(c.uuid).toMatch(UUID);
    expect(c.sig).toMatch(/^[A-Za-z0-9_-]{43}$/); // base64url SHA-256, unpadded
    expect(c.attrs).toBe(`; HttpOnly; SameSite=Lax; Path=/; Max-Age=${MAX_AGE}`);
  });

  test("is __Host-sp_uid and Secure when the request came over https (x-forwarded-proto)", async () => {
    const https = { headers: { "x-forwarded-proto": "https" } };
    const r = await srv.fetch(a.name, "/p.txt", https);
    expect(spUid(r)).toBeNull();
    const c = spUid(r, "__Host-sp_uid")!;
    expect(c.attrs).toBe(`; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=${MAX_AGE}`);
    const first = await srv.fetch(a.name, "/p.txt", { headers: { "x-forwarded-proto": "https, http" } });
    expect(spUid(first, "__Host-sp_uid")!.attrs).toContain("; Secure;");
    const plain = await srv.fetch(a.name, "/p.txt", { headers: { "x-forwarded-proto": "http" } });
    expect(spUid(plain)!.attrs).not.toContain("Secure");

    // Over https the plain-named cookie (which another site could have set
    // for the whole base domain) is not read; the __Host- one is.
    const uuid = crypto.randomUUID();
    const planted = await srv.fetch(a.name, "/__me", {
      headers: { ...https.headers, cookie: `sp_uid=${signUid(secret, a.name, uuid)}` },
    });
    expect(((await planted.json()) as { id: string }).id).not.toBe(uuid);
    const kept = await srv.fetch(a.name, "/__me", {
      headers: { ...https.headers, cookie: `__Host-sp_uid=${signUid(secret, a.name, uuid)}` },
    });
    expect(kept.headers.getSetCookie()).toEqual([]);
    expect(((await kept.json()) as { id: string }).id).toBe(uuid);
  });

  test("sent more than once (one planted by another site), neither copy is trusted", async () => {
    const [victim, attacker] = [crypto.randomUUID(), crypto.randomUUID()];
    const cookie = `sp_uid=${signUid(secret, a.name, attacker)}; sp_uid=${signUid(secret, a.name, victim)}`;
    const r = await srv.fetch(a.name, "/__me", { headers: { cookie } });
    const { id } = (await r.json()) as { id: string };
    expect([victim, attacker]).not.toContain(id);
    expect(spUid(r)!.uuid).toBe(id);
  });

  test("signature is base64url HMAC-SHA256(hex sha256('sp-identity:' + admin token), 'site:uuid')", async () => {
    const c = spUid(await srv.fetch(a.name, "/p.txt"))!;
    expect(c.value).toBe(signUid(secret, a.name, c.uuid));
  });

  test("a cookie we sign ourselves is accepted (no Set-Cookie, same id)", async () => {
    const uuid = randomUUID();
    const cookie = `sp_uid=${signUid(secret, a.name, uuid)}`;
    const r = await srv.fetch(a.name, "/__me", { headers: { cookie } });
    expect(r.headers.getSetCookie()).toEqual([]);
    expect(await r.json()).toEqual({ id: uuid });
  });

  test("any string id is accepted when correctly signed", async () => {
    // The server only checks the signature; the id need not be a UUID.
    const cookie = `sp_uid=${signUid(secret, a.name, "not-a-uuid")}`;
    expect(await (await srv.fetch(a.name, "/__me", { headers: { cookie } })).json()).toEqual({ id: "not-a-uuid" });
  });

  test("is stable across requests and routes once stored", async () => {
    const jar = new CookieJar();
    const first = await srv.fetch(a.name, "/p.txt", { jar });
    const id = spUid(first)!.uuid;
    for (const path of ["/p.txt", "/__me", "/__kv", "/__inject.js", "/nope", "/__fn/nope"]) {
      const r = await srv.fetch(a.name, path, { jar });
      expect(r.headers.getSetCookie()).toEqual([]);
    }
    expect(await (await srv.fetch(a.name, "/__me", { jar })).json()).toEqual({ id });
  });

  test("is found among other cookies", async () => {
    const uuid = randomUUID();
    const cookie = `a=1; sp_uid=${signUid(secret, a.name, uuid)} ; b=2`;
    const r = await srv.fetch(a.name, "/__me", { headers: { cookie } });
    expect(r.headers.getSetCookie()).toEqual([]);
    expect(await r.json()).toEqual({ id: uuid });
  });

  test("a tampered cookie is replaced with a fresh id", async () => {
    const uuid = randomUUID();
    const good = signUid(secret, a.name, uuid);
    for (const bad of [
      good.slice(0, -1) + (good.endsWith("A") ? "B" : "A"), // signature changed
      `${randomUUID()}.${good.split(".")[1]}`, // id changed
      uuid, // no signature
      `.${good.split(".")[1]}`, // no id
      "", // empty
      `${good}.extra`,
    ]) {
      const r = await srv.fetch(a.name, "/__me", { headers: { cookie: `sp_uid=${bad}` } });
      const minted = spUid(r);
      expect(minted).not.toBeNull();
      expect(minted!.uuid).not.toBe(uuid);
      expect(await r.json()).toEqual({ id: minted!.uuid });
    }
  });

  test("a cookie signed for site A is rejected on site B", async () => {
    const jar = new CookieJar();
    await srv.fetch(a.name, "/p.txt", { jar });
    const idA = spUid(await srv.fetch(a.name, "/p.txt"))!; // unrelated; ensure minting works
    expect(idA.uuid).toMatch(UUID);
    const r = await srv.fetch(b.name, "/__me", { headers: { cookie: jar.header() } });
    const minted = spUid(r)!;
    expect(minted).not.toBeNull();
    expect(minted.uuid).not.toBe(jar.get("sp_uid")!.split(".")[0]);
    expect(minted.value).toBe(signUid(secret, b.name, minted.uuid));
  });

  test("which responses carry a Set-Cookie for a new visitor", async () => {
    const has = async (site: string | null, path: string, init?: RequestInit) =>
      (await srv.fetch(site, path, init)).headers.getSetCookie().length > 0;
    expect(await has(a.name, "/p.txt")).toBe(true);
    expect(await has(a.name, "/missing")).toBe(true);
    expect(await has(a.name, "/__kv")).toBe(true);
    expect(await has(a.name, "/__kv/k", { method: "PUT", body: "1" })).toBe(true);
    expect(await has(a.name, "/__me")).toBe(true);
    expect(await has(a.name, "/__fn/missing")).toBe(true);
    expect(await has(a.name, "/__inject.js")).toBe(true);
    expect(await has(a.name, "/up")).toBe(false);
    expect(await has(a.name, "/__events")).toBe(false); // the non-upgrade 426
    expect(await has(null, "/")).toBe(false);
    expect(await has(null, "/api/nope")).toBe(false);
    expect(await has(null, "/internal/allow_domain?domain=localhost")).toBe(false);
  });
});

describe("SINGLEPAGE_AUTH_SECRET", () => {
  let s2: TestServer;
  beforeAll(async () => {
    s2 = await startServer({ env: { SINGLEPAGE_AUTH_SECRET: "explicit-identity-secret" } });
  });
  afterAll(() => s2?.stop());

  test("is used verbatim as the HMAC key when set", async () => {
    const site = await s2.createSite("secret-site");
    const c = spUid(await s2.fetch(site.name, "/"))!;
    expect(c.value).toBe(signUid("explicit-identity-secret", site.name, c.uuid));
    expect(c.value).not.toBe(signUid(derivedAuthSecret(s2.token), site.name, c.uuid));
    const uuid = randomUUID();
    const r = await s2.fetch(site.name, "/__me", {
      headers: { cookie: `sp_uid=${signUid("explicit-identity-secret", site.name, uuid)}` },
    });
    expect(await r.json()).toEqual({ id: uuid });
  });
});

describe("/__me", () => {
  test("GET returns { id }; trailing slash too", async () => {
    const jar = new CookieJar();
    const r = await srv.fetch(a.name, "/__me", { jar });
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("application/json");
    const { id } = await r.json();
    expect(id).toBe(spUid(r)!.uuid); // the id in the body matches the minted cookie
    expect(await (await srv.fetch(a.name, "/__me/", { jar })).json()).toEqual({ id });
  });

  test("non-GET is 405; unknown subpaths are 404 Not found", async () => {
    for (const method of ["POST", "PUT", "DELETE"]) {
      const r = await srv.fetch(a.name, "/__me", { method, body: method === "DELETE" ? undefined : "x" });
      expect(r.status).toBe(405);
      expect(await r.json()).toEqual({ error: "method not allowed" });
    }
    const r = await srv.fetch(a.name, "/__me/other");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
    expect(r.headers.get("content-type")).toBe("application/json");
  });
});

describe("/__me/kv", () => {
  test("CRUD scoped to the caller", async () => {
    const alice = new CookieJar();
    const bob = new CookieJar();
    await srv.fetch(a.name, "/__me", { jar: alice });
    await srv.fetch(a.name, "/__me", { jar: bob });
    const me = (jar: CookieJar, path: string, init: RequestInit = {}) => srv.fetch(a.name, `/__me/kv${path}`, { ...init, jar });

    expect(await (await me(alice, "")).json()).toEqual([]);
    const p = await me(alice, "/cart", { method: "PUT", body: '["apple"]' });
    expect(p.status).toBe(200);
    expect(await p.json()).toEqual({ ok: true });
    await me(alice, "/b%2Fc", { method: "PUT", body: "1" });

    const g = await me(alice, "/cart");
    expect(g.status).toBe(200);
    expect(g.headers.get("content-type")).toBe("application/json");
    expect(await g.text()).toBe('["apple"]');
    expect(await (await me(alice, "")).json()).toEqual(["b/c", "cart"]);
    expect(await (await me(alice, "/")).json()).toEqual(["b/c", "cart"]);

    // Bob sees none of it.
    expect(await (await me(bob, "")).json()).toEqual([]);
    const miss = await me(bob, "/cart");
    expect(miss.status).toBe(404);
    expect(await miss.text()).toBe("null");

    // Raw /__kv never exposes or lists user:* keys.
    const aliceId = alice.get("sp_uid")!.split(".")[0];
    expect((await srv.fetch(a.name, `/__kv/${encodeURIComponent(`user:${aliceId}:cart`)}`)).status).toBe(404);
    expect(await (await srv.fetch(a.name, "/__kv")).json()).not.toContain(`user:${aliceId}:cart`);

    const d = await me(alice, "/cart", { method: "DELETE" });
    expect(await d.json()).toEqual({ ok: true });
    expect((await me(alice, "/cart")).status).toBe(404);
  });

  test("method errors and the value cap", async () => {
    const jar = new CookieJar();
    for (const method of ["PUT", "POST", "DELETE"]) {
      const r = await srv.fetch(a.name, "/__me/kv", { method, jar, body: method === "DELETE" ? undefined : "1" });
      expect(r.status).toBe(405);
      expect(await r.json()).toEqual({ error: "method not allowed" });
    }
    expect((await srv.fetch(a.name, "/__me/kv/k", { method: "POST", jar, body: "1" })).status).toBe(405);
    const big = await srv.fetch(a.name, "/__me/kv/big", { method: "PUT", jar, body: "a".repeat(256 * 1024 + 1) });
    expect(big.status).toBe(413);
    expect(await big.json()).toEqual({ error: "value too large" });
    // ...and nothing was stored.
    expect((await srv.fetch(a.name, "/__me/kv/big", { jar })).status).toBe(404);
  });

  test("malformed percent-encoding in the key is 400, as for /__kv", async () => {
    const r = await srv.raw(a.name, "GET", "/__me/kv/%E0%A4%A");
    expect(r.status).toBe(400);
    expect(r.text).toBe('{"error":"malformed key encoding"}');
  });

  test("unknown sites: 404 unknown site, with no cookie", async () => {
    for (const path of ["/__me", "/__me/kv", "/__me/kv/k"]) {
      const r = await srv.fetch("id-nosuch", path, { method: path === "/__me/kv/k" ? "PUT" : "GET", body: path === "/__me/kv/k" ? "1" : undefined });
      expect(r.status).toBe(404);
      expect(await r.json()).toEqual({ error: "unknown site" });
      expect(spUid(r)).toBeNull();
    }
  });

  test("/__me/kvx is not the kv route", async () => {
    const r = await srv.fetch(a.name, "/__me/kvx");
    expect(r.status).toBe(404);
    expect(await r.json()).toEqual({ error: "not found" });
  });

  test("a visitor without a cookie writes under the freshly minted id", async () => {
    const r = await srv.fetch(a.name, "/__me/kv/k", { method: "PUT", body: '"v"' });
    const minted = spUid(r)!;
    const cookie = `sp_uid=${minted.value}`;
    expect(await (await srv.fetch(a.name, "/__me/kv/k", { headers: { cookie } })).text()).toBe('"v"');
  });
});

describe("ctx.user in server functions", () => {
  beforeAll(async () => {
    await srv.upload(
      a.name,
      a.deployKey,
      "server/whoami.js",
      `export default (req, ctx) => {
        if (req.query.set) ctx.user.kv.set(req.query.set, { v: req.query.v });
        if (req.query.del) ctx.user.kv.remove(req.query.del);
        return { id: ctx.user && ctx.user.id, keys: ctx.user.kv.keys(), got: ctx.user.kv.get(req.query.get || "none") };
      };`,
    );
  });

  test("ctx.user.id is the cookie's id", async () => {
    const uuid = randomUUID();
    const cookie = `sp_uid=${signUid(secret, a.name, uuid)}`;
    const r = await srv.fn(a.name, "/whoami", { headers: { cookie } });
    expect(await r.json()).toEqual({ id: uuid, keys: [], got: null });
  });

  test("without a cookie the minted id is used and returned in Set-Cookie", async () => {
    const r = await srv.fn(a.name, "/whoami");
    const minted = spUid(r)!;
    expect((await r.json()).id).toBe(minted.uuid);
  });

  test("ctx.user.kv is the same store as /__me/kv (private, namespaced)", async () => {
    const jar = new CookieJar();
    await srv.fn(a.name, "/whoami?set=pref&v=dark", { jar });
    expect(await (await srv.fetch(a.name, "/__me/kv/pref", { jar })).json()).toEqual({ v: "dark" });
    await srv.fetch(a.name, "/__me/kv/fromclient", { method: "PUT", body: "7", jar });
    const r = await (await srv.fn(a.name, "/whoami?get=fromclient", { jar })).json();
    expect(r.keys).toEqual(["fromclient", "pref"]);
    expect(r.got).toBe(7);
    await srv.fn(a.name, "/whoami?del=pref", { jar });
    expect((await srv.fetch(a.name, "/__me/kv/pref", { jar })).status).toBe(404);
  });

  test("ctx.user is reset per call on a pooled context", async () => {
    const u1 = randomUUID();
    const u2 = randomUUID();
    const c = (u: string) => ({ headers: { cookie: `sp_uid=${signUid(secret, a.name, u)}` } });
    expect((await (await srv.fn(a.name, "/whoami?set=k&v=1", c(u1))).json()).id).toBe(u1);
    const second = await (await srv.fn(a.name, "/whoami", c(u2))).json();
    expect(second).toEqual({ id: u2, keys: [], got: null });
  });
});
