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
export const createHmac = (algorithm, key) => {
  if (key instanceof KeyObject) {
    if (key.type !== "secret") throw new TypeError("node:crypto: createHmac needs a secret key");
    return new Hash(algorithm, key[MATERIAL].raw);
  }
  return new Hash(algorithm, toBuffer(key));
};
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

// --- Keys and signatures ------------------------------------------------------
// KeyObject and createSecretKey / createPublicKey / createPrivateKey, and
// RSA (PKCS#1 v1.5) and ECDSA (P-256, P-384) signatures through
// createSign / createVerify / sign / verify: what jsonwebtoken (and jws/jwa)
// need for HS*, RS*, ES256 and ES384. The host parses key material
// (__host_key_import) and returns canonical DER, which the KeyObject keeps.

const MATERIAL = Symbol("key material");
const CONSTRUCT = Symbol("construct");
// OpenSSL's curve names, as Node reports them.
const NODE_CURVES = { "P-256": "prime256v1", "P-384": "secp384r1" };

export class KeyObject {
  constructor(token, type, material) {
    if (token !== CONSTRUCT) throw new TypeError("node:crypto: use createSecretKey, createPublicKey or createPrivateKey");
    this._type = type;
    Object.defineProperty(this, MATERIAL, { value: material });
  }
  get type() {
    return this._type;
  }
  get symmetricKeySize() {
    return this._type === "secret" ? this[MATERIAL].raw.length : undefined;
  }
  get asymmetricKeyType() {
    if (this._type === "secret") return undefined;
    return this[MATERIAL].kty === "RSA" ? "rsa" : "ec";
  }
  get asymmetricKeyDetails() {
    const m = this[MATERIAL];
    if (this._type === "secret") return undefined;
    if (m.kty === "EC") return { namedCurve: NODE_CURVES[m.namedCurve] };
    let e = 0n;
    for (const b of m.publicExponent) e = (e << 8n) | BigInt(b);
    return { modulusLength: m.modulusLength, publicExponent: e };
  }
  export(options = {}) {
    const m = this[MATERIAL];
    if (this._type === "secret") {
      if (options.format === "jwk") return { kty: "oct", k: Buffer.from(m.raw).toString("base64url") };
      return Buffer.from(m.raw);
    }
    const want = this._type === "public" ? "spki" : "pkcs8";
    if (options.type !== want || (options.format !== "pem" && options.format !== "der")) {
      throw new Error("node:crypto: KeyObject.export supports { type: '" + want + "', format: 'pem' | 'der' } for this key");
    }
    if (options.cipher || options.passphrase) throw new Error("node:crypto: encrypted key export isn't supported in server code");
    const der = Buffer.from(m.der);
    if (options.format === "der") return der;
    const label = this._type === "public" ? "PUBLIC KEY" : "PRIVATE KEY";
    const lines = der.toString("base64").match(/.{1,64}/g) || [];
    return "-----BEGIN " + label + "-----\n" + lines.join("\n") + "\n-----END " + label + "-----\n";
  }
  equals(other) {
    if (!(other instanceof KeyObject) || other._type !== this._type) return false;
    const a = this[MATERIAL].raw || this[MATERIAL].der;
    const b = other[MATERIAL].raw || other[MATERIAL].der;
    return a.length === b.length && timingSafeEqual(a, b);
  }
}
Object.defineProperty(KeyObject.prototype, Symbol.toStringTag, { value: "KeyObject", configurable: true });

export function createSecretKey(key, encoding) {
  const raw = Buffer.from(toBuffer(key, encoding));
  return new KeyObject(CONSTRUCT, "secret", { raw });
}

// The host's import of `key` (a PEM string or Buffer, or { key, format, type }).
function importKey(key) {
  let data = key;
  let format = "pem";
  let type;
  if (key !== null && typeof key === "object" && !ArrayBuffer.isView(key) && !(key instanceof ArrayBuffer)) {
    if (key.passphrase !== undefined) throw new Error("node:crypto: encrypted keys aren't supported in server code");
    data = key.key;
    format = key.format || "pem";
    type = key.type;
  }
  let hostFormat;
  if (format === "pem") hostFormat = "pem";
  else if (format === "jwk") {
    hostFormat = "jwk";
    data = JSON.stringify(data);
  } else if (format === "der") {
    if (!["spki", "pkcs8", "pkcs1", "sec1"].includes(type)) throw new TypeError("node:crypto: a DER key needs type spki, pkcs8, pkcs1 or sec1");
    hostFormat = type;
  } else throw new TypeError("node:crypto: unsupported key format " + format);
  if (typeof data !== "string" && !ArrayBuffer.isView(data) && !(data instanceof ArrayBuffer)) {
    throw new TypeError("node:crypto: the key must be a string, Buffer or KeyObject");
  }
  return __host_key_import(hostFormat, toBuffer(data), undefined);
}

export function createPublicKey(key) {
  if (key instanceof KeyObject) {
    if (key.type === "secret") throw new TypeError("node:crypto: a secret key has no public key");
    const m = key[MATERIAL];
    return key.type === "public" ? key : new KeyObject(CONSTRUCT, "public", { ...m, der: m.spki });
  }
  const info = importKey(key);
  return new KeyObject(CONSTRUCT, "public", { ...info, der: info.spki });
}

export function createPrivateKey(key) {
  if (key instanceof KeyObject) {
    if (key.type !== "private") throw new TypeError("node:crypto: not a private key");
    return key;
  }
  const info = importKey(key);
  if (info.type !== "private") throw new TypeError("node:crypto: not a private key");
  return new KeyObject(CONSTRUCT, "private", info);
}

export const constants = { RSA_PKCS1_PADDING: 1, RSA_NO_PADDING: 3, RSA_PKCS1_OAEP_PADDING: 4, RSA_PKCS1_PSS_PADDING: 6, RSA_PSS_SALTLEN_DIGEST: -1 };

// "RSA-SHA256", "sha256", "SHA256", "ecdsa-with-SHA256" -> "SHA-256".
const signHash = (algorithm) => {
  const name = String(algorithm).toLowerCase().replace(/^(rsa-|ecdsa-with-)/, "").replace(/^sha(\d)/, "sha-$1");
  return hashName(name);
};

// The key and options of a sign/verify call: a KeyObject, a PEM string or
// Buffer, or { key, dsaEncoding, padding }.
function signingKey(key, wantPrivate) {
  let options = {};
  if (key !== null && typeof key === "object" && !(key instanceof KeyObject) && !ArrayBuffer.isView(key) && key.key !== undefined) {
    options = key;
    if (key.key instanceof KeyObject) key = key.key;
  }
  if (options.padding !== undefined && options.padding !== constants.RSA_PKCS1_PADDING) {
    throw new Error("node:crypto: only PKCS#1 v1.5 padding is supported in server code (no RSA-PSS)");
  }
  const k = wantPrivate ? createPrivateKey(key) : key instanceof KeyObject && key.type === "private" ? key : createPublicKey(key);
  const m = k[MATERIAL];
  const dsaEncoding = options.dsaEncoding || "der";
  if (dsaEncoding !== "der" && dsaEncoding !== "ieee-p1363") throw new TypeError("node:crypto: dsaEncoding must be der or ieee-p1363");
  return { scheme: m.kty === "RSA" ? "RSASSA-PKCS1-v1_5" : "ECDSA", m, dsaEncoding };
}

function signBytes(hash, data, key) {
  const { scheme, m, dsaEncoding } = signingKey(key, true);
  return asBuffer(__host_sign(scheme, hash, m.der, data, dsaEncoding));
}

function verifyBytes(hash, data, key, signature) {
  const { scheme, m, dsaEncoding } = signingKey(key, false);
  return __host_verify(scheme, hash, m.spki, toBuffer(signature), data, dsaEncoding);
}

class Sign {
  constructor(algorithm) {
    this._hash = signHash(algorithm);
    this._chunks = [];
  }
  update(data, encoding) {
    this._chunks.push(toBuffer(data, encoding));
    return this;
  }
  sign(key, outputEncoding) {
    const out = signBytes(this._hash, Buffer.concat(this._chunks), key);
    return outputEncoding ? out.toString(outputEncoding) : out;
  }
}

class Verify {
  constructor(algorithm) {
    this._hash = signHash(algorithm);
    this._chunks = [];
  }
  update(data, encoding) {
    this._chunks.push(toBuffer(data, encoding));
    return this;
  }
  verify(key, signature, signatureEncoding) {
    const sig = typeof signature === "string" ? Buffer.from(signature, signatureEncoding || "utf8") : signature;
    return verifyBytes(this._hash, Buffer.concat(this._chunks), key, sig);
  }
}

export const createSign = (algorithm) => new Sign(algorithm);
export const createVerify = (algorithm) => new Verify(algorithm);

const settle = (callback, f) => {
  if (!callback) return f();
  let out;
  try {
    out = f();
  } catch (e) {
    queueMicrotask(() => callback(e));
    return;
  }
  queueMicrotask(() => callback(null, out));
};
export const sign = (algorithm, data, key, callback) =>
  settle(callback, () => {
    if (algorithm == null) throw new Error("node:crypto.sign needs a hash algorithm (Ed25519 isn't supported in server code)");
    return signBytes(signHash(algorithm), toBuffer(data), key);
  });
export const verify = (algorithm, data, key, signature, callback) =>
  settle(callback, () => {
    if (algorithm == null) throw new Error("node:crypto.verify needs a hash algorithm (Ed25519 isn't supported in server code)");
    return verifyBytes(signHash(algorithm), toBuffer(data), key, toBuffer(signature));
  });

export const webcrypto = globalThis.crypto;
export const subtle = globalThis.crypto.subtle;

const unsupported = (name) =>
  function () {
    throw new Error(
      "node:crypto." + name + " isn't supported in server code (hashes, HMAC, random, KeyObject, RSA and ECDSA signatures, and crypto.subtle are)",
    );
  };
export const createCipheriv = unsupported("createCipheriv");
export const createDecipheriv = unsupported("createDecipheriv");
export const createECDH = unsupported("createECDH");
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

export default {
  createHash, createHmac, hash, getHashes, randomBytes, randomFillSync, randomUUID, randomInt,
  getRandomValues, timingSafeEqual, webcrypto, subtle, KeyObject, createSecretKey, createPublicKey,
  createPrivateKey, constants, createSign, createVerify, sign, verify, createCipheriv,
  createDecipheriv, createECDH, generateKeyPair, generateKeyPairSync, publicEncrypt, privateDecrypt,
  pbkdf2, pbkdf2Sync, scrypt, scryptSync, hkdf, hkdfSync,
};
