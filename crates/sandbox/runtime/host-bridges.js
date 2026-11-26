// The parts of the runtime that need the host for more than data: QuickJS has no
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
//   __host_key_import(format, data, curve?) -> { type, kty, der, spki, ... }
//   __host_sign(scheme, hash, pkcs8, data, encoding) -> Uint8Array
//   __host_verify(scheme, hash, spki, sig, data, encoding) -> boolean
//
// Hashing goes to the host too. Pure-JS hash libraries work in QuickJS but are
// ~250x slower than native (sha256 of 1 MB: ~500 ms vs 2 ms; pbkdf2 at 100k
// iterations: ~10 s), which is impractical for real workloads.

import SUBTLE_SOURCE from "./subtle.lazy.js"; // as text (see regen.rs)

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
// getRandomValues and randomUUID are small and here; crypto.subtle and
// CryptoKey (subtle.lazy.js) are compiled on first use.

const indirectEval = eval;
let webCrypto;
const loadWebCrypto = () => webCrypto || (webCrypto = indirectEval(SUBTLE_SOURCE)());

// An accessor until first read; assigning it replaces it, as for a plain global.
Object.defineProperty(g, "CryptoKey", {
  get: () => loadWebCrypto().CryptoKey,
  set(value) {
    Object.defineProperty(g, "CryptoKey", { value, writable: true, configurable: true, enumerable: false });
  },
  configurable: true,
  enumerable: false,
});

define("crypto", {
  get subtle() {
    return loadWebCrypto().subtle;
  },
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
