// node:crypto for server code, over the sandbox's host crypto (the
// __host_* functions in docs/host-calls.md; bytes are Uint8Arrays both ways).
import { Buffer } from "buffer";

const HASHES = { sha1: "SHA-1", "sha-1": "SHA-1", sha256: "SHA-256", "sha-256": "SHA-256", sha384: "SHA-384", "sha-384": "SHA-384", sha512: "SHA-512", "sha-512": "SHA-512" };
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
const asBuffer = (u8) => Buffer.from(u8.buffer, u8.byteOffset, u8.byteLength);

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
    const data = Buffer.concat(this._chunks);
    const out = asBuffer(this._key ? __host_hmac(this._hash, this._key, data) : __host_digest(this._hash, data));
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

// Fills `view` from the host, at most 65536 bytes per call.
const fillRandom = (view) => {
  for (let at = 0; at < view.length; at += 65536) view.set(__host_random(Math.min(view.length - at, 65536)), at);
};
const checkSize = (n, name) => {
  if (!Number.isSafeInteger(n) || n < 0) throw new RangeError("node:crypto: " + name + " must be a non-negative integer");
};
export function randomBytes(size, callback) {
  checkSize(size, "size");
  const out = Buffer.alloc(size);
  fillRandom(out);
  if (callback) {
    queueMicrotask(() => callback(null, out));
    return;
  }
  return out;
}
export const randomFillSync = (buf, offset = 0, size) => {
  const all = buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  checkSize(offset, "offset");
  const n = size === undefined ? all.length - offset : size;
  checkSize(n, "size");
  if (offset + n > all.length) throw new RangeError("node:crypto: offset + size is out of range");
  fillRandom(all.subarray(offset, offset + n));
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
