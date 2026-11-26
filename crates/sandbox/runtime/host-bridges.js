// src/sandbox-runtime/host-bridges.js with a native base64 crossing (bundled in place of
// every `./host-bridges.js` import; see tools/build-runtime.ts). It runs the
// shared module unchanged and replaces only the base64 crossing it exports to
// fetch.js: the shared helpers build a binary string a byte at a time, which
// costs seconds for a 5 MB body in QuickJS, while the engine's native
// Uint8Array base64 methods take milliseconds. The base64 is the same
// (standard alphabet, padded), so the __host_* JSON shapes are unchanged.
import "../../../src/sandbox-runtime/host-bridges.js";

export const bytesToB64 = (bytes) => bytes.toBase64();
export const b64ToBytes = (b64) => Uint8Array.fromBase64(b64);
