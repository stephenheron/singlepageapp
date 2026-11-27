// The WebAssembly namespace (the WebAssembly JavaScript Interface), on the
// host's wasmi interpreter. Compiled from wasm.lazy.js the first time site
// code touches `WebAssembly`, so contexts that never do don't pay for it.
// The host calls it uses are internal: captured here and deleted from the
// global object before site code runs (src/engine/quickjs/wasm.rs has the
// list).
import WASM_SOURCE from "./wasm.lazy.js"; // as text (see regen.rs)
import { defineGlobal } from "./webidl.js";

const g = globalThis;
// Captured before site code can replace them.
const host = { intrinsics: { WeakRef } };
for (const name of Object.getOwnPropertyNames(g)) {
  if (!name.startsWith("__host_wasm_")) continue;
  host[name.slice("__host_wasm_".length)] = g[name];
  delete g[name];
}

const indirectEval = eval;
let api;
const load = () => (api ??= indirectEval(WASM_SOURCE)(host));

// An accessor until first read; reading or assigning it makes it a plain global.
Object.defineProperty(g, "WebAssembly", {
  get() {
    const value = load();
    defineGlobal("WebAssembly", value);
    return value;
  },
  set(value) {
    defineGlobal("WebAssembly", value);
  },
  configurable: true,
  enumerable: false,
});
