// crypto.subtle and CryptoKey: digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA
// (P-256, P-384), enough for JWTs (HS*, RS*, ES256, ES384) and webhook
// signatures. Other algorithms reject clearly.
//
// Not bundled as code: the runtime build imports `*.lazy.js` files as text,
// and host-bridges.js compiles this one the first time site code touches
// crypto.subtle or CryptoKey, so contexts that never do (most) don't pay for
// compiling it. It is one expression, a function returning
// { subtle, CryptoKey }; it uses only globals.
(() => {
"use strict";

const toBytes = (data) => {
  if (data instanceof ArrayBuffer || data instanceof SharedArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new TypeError("data must be an ArrayBuffer or a typed array");
};
const toArrayBuffer = (bytes) => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);

// Canonical names, looked up case-insensitively as Web Crypto does.
const NAMES = Object.fromEntries(
  ["SHA-1", "SHA-256", "SHA-384", "SHA-512", "HMAC", "RSASSA-PKCS1-v1_5", "ECDSA"].map((n) => [n.toUpperCase(), n]),
);
const HASHES = ["SHA-1", "SHA-256", "SHA-384", "SHA-512"];
const rawName = (alg) => String(typeof alg === "object" && alg ? alg.name : alg);
const algName = (alg) => NAMES[rawName(alg).toUpperCase()] || rawName(alg);
const hashName = (alg) => {
  const name = algName(alg);
  if (!HASHES.includes(name)) throw new DOMException(`Unsupported hash algorithm: ${name}`, "NotSupportedError");
  return name;
};
// JOSE "alg" values a JWK may carry, per algorithm.
const JWK_ALGS = {
  HMAC: { HS1: "SHA-1", HS256: "SHA-256", HS384: "SHA-384", HS512: "SHA-512" },
  "RSASSA-PKCS1-v1_5": { RS1: "SHA-1", RS256: "SHA-256", RS384: "SHA-384", RS512: "SHA-512" },
};
const CURVES = ["P-256", "P-384"];
const b64url = (bytes) => bytes.toBase64({ alphabet: "base64url", omitPadding: true });

const KEY = Symbol("key material");
class CryptoKey {
  constructor(type, algorithm, extractable, usages, material) {
    this.type = type;
    this.algorithm = algorithm;
    this.extractable = extractable;
    this.usages = usages;
    // { raw } for a secret key, { der, spki } (PKCS#8 / SPKI) for the others.
    Object.defineProperty(this, KEY, { value: material });
  }
}
Object.defineProperty(CryptoKey.prototype, Symbol.toStringTag, { value: "CryptoKey", configurable: true });

const notSupported = (what) =>
  Promise.reject(
    new DOMException(`crypto.subtle.${what} isn't supported in server code (digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA only)`, "NotSupportedError"),
  );
// Host errors (bad key material, a failed signature) as DOMExceptions.
const hostCall = (name, f) => {
  try {
    return f();
  } catch (e) {
    throw e instanceof DOMException ? e : new DOMException(e.message, name);
  }
};
const checkUsages = (usages, allowed) => {
  const list = [...usages];
  for (const u of list) if (!allowed.includes(u)) throw new DOMException(`Invalid key usage: ${u}`, "SyntaxError");
  return list;
};
const keyFor = (key, name, usage) => {
  if (!(key instanceof CryptoKey)) throw new DOMException("The key is not a CryptoKey", "InvalidAccessError");
  if (key.algorithm.name !== name) throw new DOMException(`The key is for ${key.algorithm.name}, not ${name}`, "InvalidAccessError");
  if (!key.usages.includes(usage)) throw new DOMException(`The key does not allow ${usage}`, "InvalidAccessError");
  return key;
};

function importHmac(format, keyData, algorithm, extractable, usages) {
  const hash = hashName(algorithm.hash);
  let raw;
  if (format === "raw") raw = new Uint8Array(toBytes(keyData));
  else if (format === "jwk") {
    if (!keyData || keyData.kty !== "oct" || typeof keyData.k !== "string") throw new DOMException("expected an oct JWK", "DataError");
    if (keyData.alg !== undefined && JWK_ALGS.HMAC[keyData.alg] !== hash) throw new DOMException(`JWK alg ${keyData.alg} doesn't match ${hash}`, "DataError");
    raw = hostCall("DataError", () => Uint8Array.fromBase64(keyData.k, { alphabet: "base64url" }));
  } else return notSupported(`importKey(${format}, HMAC)`);
  const length = algorithm.length === undefined ? raw.length * 8 : algorithm.length;
  if (length !== raw.length * 8) throw new DOMException("HMAC length doesn't match the key", "DataError");
  return new CryptoKey("secret", { name: "HMAC", hash: { name: hash }, length }, !!extractable, checkUsages(usages, ["sign", "verify"]), { raw });
}

function importAsymmetric(format, keyData, algorithm, extractable, usages) {
  const name = algName(algorithm);
  const ec = name === "ECDSA";
  let hash;
  let curve;
  let data;
  if (ec) {
    curve = algorithm.namedCurve;
    if (!CURVES.includes(curve)) throw new DOMException(`Unsupported namedCurve: ${curve} (P-256 or P-384)`, "NotSupportedError");
  } else hash = hashName(algorithm.hash);
  if (format === "spki" || format === "pkcs8" || (format === "raw" && ec)) data = toBytes(keyData);
  else if (format === "jwk") {
    if (!keyData || typeof keyData !== "object") throw new DOMException("expected a JWK", "DataError");
    if (keyData.kty !== (ec ? "EC" : "RSA")) throw new DOMException(`expected a ${ec ? "EC" : "RSA"} JWK`, "DataError");
    if (!ec && keyData.alg !== undefined && JWK_ALGS[name][keyData.alg] !== hash) {
      throw new DOMException(`JWK alg ${keyData.alg} doesn't match ${hash}`, "DataError");
    }
    data = new TextEncoder().encode(JSON.stringify(keyData));
  } else return notSupported(`importKey(${format}, ${name})`);
  const info = hostCall("DataError", () => __host_key_import(format, data, curve));
  if ((format === "spki" || format === "raw") && info.type !== "public") throw new DOMException("expected a public key", "DataError");
  if (format === "pkcs8" && info.type !== "private") throw new DOMException("expected a private key", "DataError");
  if (info.kty !== (ec ? "EC" : "RSA")) throw new DOMException(`expected ${ec ? "an EC" : "an RSA"} key`, "DataError");
  const alg = ec
    ? { name, namedCurve: info.namedCurve }
    : { name, hash: { name: hash }, modulusLength: info.modulusLength, publicExponent: info.publicExponent };
  const allowed = info.type === "private" ? ["sign"] : ["verify"];
  return new CryptoKey(info.type, alg, !!extractable, checkUsages(usages, allowed), { der: info.der, spki: info.spki });
}

const pkcs1 = (key) => key.algorithm.name === "RSASSA-PKCS1-v1_5";
const sigHash = (alg, key) => (pkcs1(key) ? key.algorithm.hash.name : hashName(alg.hash));

const subtle = {
  async digest(alg, data) {
    return toArrayBuffer(__host_digest(hashName(alg), toBytes(data)));
  },
  async importKey(format, keyData, algorithm, extractable, usages) {
    const name = algName(algorithm);
    if (name === "HMAC") return importHmac(format, keyData, algorithm, extractable, usages);
    if (name === "RSASSA-PKCS1-v1_5" || name === "ECDSA") return importAsymmetric(format, keyData, algorithm, extractable, usages);
    return notSupported(`importKey(${format}, ${name})`);
  },
  async exportKey(format, key) {
    if (!(key instanceof CryptoKey)) throw new TypeError("exportKey needs a CryptoKey");
    if (!key.extractable) throw new DOMException("key is not extractable", "InvalidAccessError");
    const m = key[KEY];
    if (key.type === "secret") {
      if (format === "raw") return toArrayBuffer(m.raw);
      if (format === "jwk") {
        const alg = Object.keys(JWK_ALGS.HMAC).find((a) => JWK_ALGS.HMAC[a] === key.algorithm.hash.name);
        return { kty: "oct", k: b64url(m.raw), alg, ext: true, key_ops: [...key.usages] };
      }
    } else if ((format === "spki" && key.type === "public") || (format === "pkcs8" && key.type === "private")) {
      return toArrayBuffer(m.der);
    }
    return notSupported(`exportKey(${format}) of a ${key.type} ${key.algorithm.name} key`);
  },
  async generateKey(algorithm, extractable, usages) {
    if (algName(algorithm) !== "HMAC") return notSupported(`generateKey(${algName(algorithm)})`);
    const hash = hashName(algorithm.hash);
    const bits = algorithm.length === undefined ? (hash === "SHA-384" || hash === "SHA-512" ? 1024 : 512) : algorithm.length;
    if (!Number.isInteger(bits) || bits <= 0 || bits % 8 || bits > 65536 * 8) throw new DOMException("invalid HMAC key length", "OperationError");
    const raw = __host_random(bits / 8);
    return new CryptoKey("secret", { name: "HMAC", hash: { name: hash }, length: bits }, !!extractable, checkUsages(usages, ["sign", "verify"]), { raw });
  },
  async sign(alg, key, data) {
    const name = algName(alg);
    if (name === "HMAC") return toArrayBuffer(__host_hmac(keyFor(key, name, "sign").algorithm.hash.name, key[KEY].raw, toBytes(data)));
    if (name !== "RSASSA-PKCS1-v1_5" && name !== "ECDSA") return notSupported(`sign(${name})`);
    keyFor(key, name, "sign");
    return toArrayBuffer(hostCall("OperationError", () => __host_sign(name, sigHash(alg, key), key[KEY].der, toBytes(data), "ieee-p1363")));
  },
  async verify(alg, key, signature, data) {
    const name = algName(alg);
    if (name === "HMAC") {
      return __host_hmac_verify(keyFor(key, name, "verify").algorithm.hash.name, key[KEY].raw, toBytes(data), toBytes(signature));
    }
    if (name !== "RSASSA-PKCS1-v1_5" && name !== "ECDSA") return notSupported(`verify(${name})`);
    keyFor(key, name, "verify");
    return hostCall("OperationError", () => __host_verify(name, sigHash(alg, key), key[KEY].spki, toBytes(signature), toBytes(data), "ieee-p1363"));
  },
  encrypt: () => notSupported("encrypt"),
  decrypt: () => notSupported("decrypt"),
  deriveKey: () => notSupported("deriveKey"),
  deriveBits: () => notSupported("deriveBits"),
  wrapKey: () => notSupported("wrapKey"),
  unwrapKey: () => notSupported("unwrapKey"),
};

return { subtle, CryptoKey };
})
