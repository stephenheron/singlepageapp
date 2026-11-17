/**
 * Replacement modules the bundler (bundle.ts) substitutes for Node built-ins,
 * kept as source strings so they're embedded in the compiled CLI binary.
 *
 * node:crypto — the obvious library, crypto-browserify, isn't practical here:
 * Bun's built-in copy of it is broken (as of Bun 1.4 its CommonJS interop
 * leaves `createHash` & co. undefined), and a working build is ~1.4 MB that
 * takes 55-100 ms to load in each new QuickJS context and hashes ~250x slower
 * than native (pbkdf2 at 100k iterations: ~10 s). So this thin shim maps the
 * commonly used, synchronous API onto the sandbox's host crypto
 * (__host_crypto / __host_random, installed by sandbox.ts) and fails loudly
 * for the rest instead of half-working.
 */
export const NODE_CRYPTO_SHIM = String.raw`
import { Buffer } from "buffer";

const HASHES = { sha1: "sha1", "sha-1": "sha1", sha256: "sha256", "sha-256": "sha256", sha384: "sha384", "sha-384": "sha384", sha512: "sha512", "sha-512": "sha512" };
const hashName = (alg) => {
  const h = HASHES[String(alg).toLowerCase()];
  if (!h) throw new Error('node:crypto: hash "' + alg + '" isn\'t supported in server code (sha1, sha256, sha384, sha512)');
  return h;
};
const toBuffer = (data, encoding) => {
  if (typeof data === "string") return Buffer.from(data, encoding || "utf8");
  if (ArrayBuffer.isView(data)) return Buffer.from(data.buffer, data.byteOffset, data.byteLength);
  if (data instanceof ArrayBuffer) return Buffer.from(data);
  throw new TypeError("node:crypto: data must be a string, Buffer, TypedArray or ArrayBuffer");
};
const host = (req) => {
  const res = JSON.parse(__host_crypto(JSON.stringify(req)));
  if (res.error) throw new Error("node:crypto: " + res.error);
  return Buffer.from(res.b64, "base64");
};

class Hash {
  constructor(algorithm, key) {
    this._hash = hashName(algorithm);
    this._key = key;
    this._chunks = [];
    this._done = false;
  }
  update(data, encoding) {
    if (this._done) throw new Error("Digest already called");
    this._chunks.push(toBuffer(data, encoding));
    return this;
  }
  digest(encoding) {
    if (this._done) throw new Error("Digest already called");
    this._done = true;
    const data = Buffer.concat(this._chunks).toString("base64");
    const out = this._key
      ? host({ op: "hmac", hash: this._hash, keyB64: this._key.toString("base64"), dataB64: data })
      : host({ op: "digest", hash: this._hash, dataB64: data });
    return encoding ? out.toString(encoding) : out;
  }
  copy() {
    const h = new Hash(this._hash, this._key);
    h._chunks = this._chunks.slice();
    return h;
  }
}

export const createHash = (algorithm) => new Hash(algorithm);
export const createHmac = (algorithm, key) => new Hash(algorithm, toBuffer(key));
export const hash = (algorithm, data, encoding = "hex") => createHash(algorithm).update(data).digest(encoding);
export const getHashes = () => ["sha1", "sha256", "sha384", "sha512"];

export function randomBytes(size, callback) {
  const parts = [];
  for (let left = size; left > 0; left -= 65536) parts.push(Buffer.from(__host_random(Math.min(left, 65536)), "base64"));
  const out = Buffer.concat(parts, size);
  if (callback) {
    queueMicrotask(() => callback(null, out));
    return;
  }
  return out;
}
export const randomFillSync = (buf, offset = 0, size) => {
  const view = new Uint8Array(buf.buffer || buf, buf.byteOffset || 0, buf.byteLength);
  const n = size === undefined ? view.length - offset : size;
  view.set(randomBytes(n), offset);
  return buf;
};
export const randomUUID = () => crypto.randomUUID();
export function randomInt(min, max) {
  if (max === undefined) {
    max = min;
    min = 0;
  }
  const range = max - min;
  if (!(range > 0)) throw new RangeError("randomInt: max must be greater than min");
  const limit = Math.floor(0x100000000 / range) * range; // reject to avoid modulo bias
  for (;;) {
    const n = randomBytes(4).readUInt32BE(0);
    if (n < limit) return min + (n % range);
  }
}
export const getRandomValues = (array) => crypto.getRandomValues(array);

export function timingSafeEqual(a, b) {
  const x = toBuffer(a), y = toBuffer(b);
  if (x.length !== y.length) throw new RangeError("Input buffers must have the same byte length");
  let diff = 0;
  for (let i = 0; i < x.length; i++) diff |= x[i] ^ y[i];
  return diff === 0;
}

export const webcrypto = globalThis.crypto;
export const subtle = globalThis.crypto.subtle;

const unsupported = (name) =>
  function () {
    throw new Error("node:crypto." + name + " isn't supported in server code (hashes, HMAC, random and crypto.subtle digest/HMAC are)");
  };
export const createCipheriv = unsupported("createCipheriv");
export const createDecipheriv = unsupported("createDecipheriv");
export const createSign = unsupported("createSign");
export const createVerify = unsupported("createVerify");
export const createECDH = unsupported("createECDH");
export const createPublicKey = unsupported("createPublicKey");
export const createPrivateKey = unsupported("createPrivateKey");
export const createSecretKey = unsupported("createSecretKey");
export const generateKeyPair = unsupported("generateKeyPair");
export const generateKeyPairSync = unsupported("generateKeyPairSync");
export const publicEncrypt = unsupported("publicEncrypt");
export const privateDecrypt = unsupported("privateDecrypt");
export const pbkdf2 = unsupported("pbkdf2");
export const pbkdf2Sync = unsupported("pbkdf2Sync");
export const scrypt = unsupported("scrypt");
export const scryptSync = unsupported("scryptSync");
export const hkdf = unsupported("hkdf");
export const hkdfSync = unsupported("hkdfSync");
export const sign = unsupported("sign");
export const verify = unsupported("verify");

export default {
  createHash, createHmac, hash, getHashes, randomBytes, randomFillSync, randomUUID, randomInt,
  getRandomValues, timingSafeEqual, webcrypto, subtle, createCipheriv, createDecipheriv, createSign,
  createVerify, createECDH, createPublicKey, createPrivateKey, createSecretKey, generateKeyPair,
  generateKeyPairSync, publicEncrypt, privateDecrypt, pbkdf2, pbkdf2Sync, scrypt, scryptSync, hkdf,
  hkdfSync, sign, verify,
};
`;

/**
 * Node globals that code commonly uses without importing. Prepended (as an
 * import) to every entry, so it evaluates before any of the entry's modules.
 * `buffer` is Bun's browser polyfill.
 */
export const NODE_GLOBALS_SHIM = `
import { Buffer } from "buffer";
if (typeof globalThis.Buffer === "undefined") globalThis.Buffer = Buffer;
`;
