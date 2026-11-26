// The parts of the runtime that can't come from a library: QuickJS has no
// clock-driven event loop and no secure randomness, so these call host
// functions installed by the host (src/engine/quickjs.rs; the full list is in
// docs/host-calls.md). Bytes are Uint8Arrays both ways.
//
//   __host_sleep(id, ms) -> Promise            timers; settles "fired" or "cancelled"
//   __host_clear_sleep(id)                     cancel a pending sleep early
//   __host_random(n) -> Uint8Array             n (<= 65536) random bytes
//   __host_uuid() -> string                    crypto.randomUUID()
//   __host_digest(hash, data) -> Uint8Array    SHA-1/256/384/512
//   __host_hmac(hash, key, data) -> Uint8Array
//   __host_hmac_verify(hash, key, data, sig) -> boolean (constant time)
//
// Hashing goes to the host too. Pure-JS hash libraries work in QuickJS but are
// ~250x slower than native (sha256 of 1 MB: ~500 ms vs 2 ms; pbkdf2 at 100k
// iterations: ~10 s), which is impractical for real workloads.

const g = globalThis;
const define = (name, value) =>
  Object.defineProperty(g, name, { value, writable: true, configurable: true, enumerable: false });

// Browser-style aliases some polyfills and packages look for.
define("self", g);
define("global", g);
// Packages read process.env.NODE_ENV / process.nextTick. versions.node stays
// unset so nothing mistakes the sandbox for Node.
define("process", {
  env: {},
  browser: true,
  version: "",
  versions: {},
  platform: "browser",
  argv: [],
  cwd: () => "/",
  nextTick: (fn, ...args) => queueMicrotask(() => fn(...args)),
});

const timeOrigin = Date.now();
define("performance", { timeOrigin, now: () => Date.now() - timeOrigin });

// --- Timers ------------------------------------------------------------------
// Each timer is a host sleep. The host caps every sleep at the current call's
// deadline and reports "cancelled" then, so a forgotten setInterval can't keep
// a pooled context busy forever.

let nextTimerId = 1;
const timers = new Map(); // public id -> current host sleep id

function sleepThen(publicId, ms, onFire) {
  const sleepId = nextTimerId++;
  timers.set(publicId, sleepId);
  __host_sleep(sleepId, Math.max(0, Number(ms) || 0)).then((outcome) => {
    if (timers.get(publicId) !== sleepId) return; // cleared or rescheduled
    if (outcome !== "fired") return void timers.delete(publicId);
    onFire();
  });
}

function runTimer(fn, args) {
  try {
    if (typeof fn === "function") fn(...args);
  } catch (e) {
    console.error("Uncaught error in timer:", e && e.stack ? e.stack : String(e));
  }
}

define("setTimeout", (fn, ms, ...args) => {
  const id = nextTimerId++;
  sleepThen(id, ms, () => {
    timers.delete(id);
    runTimer(fn, args);
  });
  return id;
});
define("setInterval", (fn, ms, ...args) => {
  const id = nextTimerId++;
  const tick = () =>
    sleepThen(id, ms, () => {
      runTimer(fn, args);
      if (timers.has(id)) tick();
    });
  tick();
  return id;
});
function clearTimer(id) {
  const sleepId = timers.get(id);
  if (sleepId === undefined) return;
  timers.delete(id);
  __host_clear_sleep(sleepId);
}
define("clearTimeout", clearTimer);
define("clearInterval", clearTimer);

// --- crypto --------------------------------------------------------------------
// getRandomValues + randomUUID, and crypto.subtle's digest and HMAC (enough for
// JWTs and webhook signatures). Other subtle algorithms reject clearly.

const toBytes = (data) => {
  if (data instanceof ArrayBuffer || data instanceof SharedArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new TypeError("data must be an ArrayBuffer or a typed array");
};
const toArrayBuffer = (bytes) => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);

const HASHES = ["SHA-1", "SHA-256", "SHA-384", "SHA-512"];
const algName = (alg) => String(typeof alg === "object" && alg ? alg.name : alg).toUpperCase();
const hashName = (alg) => {
  const name = algName(alg);
  if (!HASHES.includes(name)) throw new DOMException(`Unsupported hash algorithm: ${name}`, "NotSupportedError");
  return name;
};

class CryptoKey {
  constructor(algorithm, extractable, usages, raw) {
    this.type = "secret";
    this.algorithm = algorithm;
    this.extractable = extractable;
    this.usages = usages;
    Object.defineProperty(this, "_raw", { value: raw });
  }
}
Object.defineProperty(CryptoKey.prototype, Symbol.toStringTag, { value: "CryptoKey", configurable: true });
define("CryptoKey", CryptoKey);

const notSupported = (what) =>
  Promise.reject(new DOMException(`crypto.subtle.${what} isn't supported in server code (digest and HMAC only)`, "NotSupportedError"));
const isHmacKey = (key) => key instanceof CryptoKey && key.algorithm.name === "HMAC";

const subtle = {
  async digest(alg, data) {
    return toArrayBuffer(__host_digest(hashName(alg), toBytes(data)));
  },
  async importKey(format, keyData, algorithm, extractable, usages) {
    if (format !== "raw" || algName(algorithm) !== "HMAC") return notSupported(`importKey(${format}, ${algName(algorithm)})`);
    const raw = new Uint8Array(toBytes(keyData));
    return new CryptoKey({ name: "HMAC", hash: { name: hashName(algorithm.hash) }, length: raw.length * 8 }, !!extractable, [...usages], raw);
  },
  async exportKey(format, key) {
    if (format !== "raw" || !(key instanceof CryptoKey)) return notSupported(`exportKey(${format})`);
    if (!key.extractable) throw new DOMException("key is not extractable", "InvalidAccessError");
    return toArrayBuffer(key._raw);
  },
  async sign(alg, key, data) {
    if (algName(alg) !== "HMAC" || !isHmacKey(key)) return notSupported(`sign(${algName(alg)})`);
    return toArrayBuffer(__host_hmac(key.algorithm.hash.name, key._raw, toBytes(data)));
  },
  async verify(alg, key, signature, data) {
    if (algName(alg) !== "HMAC" || !isHmacKey(key)) return notSupported(`verify(${algName(alg)})`);
    return __host_hmac_verify(key.algorithm.hash.name, key._raw, toBytes(data), toBytes(signature));
  },
  encrypt: () => notSupported("encrypt"),
  decrypt: () => notSupported("decrypt"),
  generateKey: () => notSupported("generateKey"),
  deriveKey: () => notSupported("deriveKey"),
  deriveBits: () => notSupported("deriveBits"),
  wrapKey: () => notSupported("wrapKey"),
  unwrapKey: () => notSupported("unwrapKey"),
};

define("crypto", {
  subtle,
  randomUUID: () => __host_uuid(),
  getRandomValues(array) {
    if (!ArrayBuffer.isView(array) || array instanceof Float32Array || array instanceof Float64Array || array instanceof DataView) {
      throw new DOMException("getRandomValues needs an integer typed array", "TypeMismatchError");
    }
    if (array.byteLength > 65536) throw new DOMException("getRandomValues: at most 65536 bytes", "QuotaExceededError");
    new Uint8Array(array.buffer, array.byteOffset, array.byteLength).set(__host_random(array.byteLength));
    return array;
  },
});
