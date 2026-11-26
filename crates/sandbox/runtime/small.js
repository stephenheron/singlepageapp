// structuredClone, atob/btoa and queueMicrotask.
// atob/btoa are native (__host_atob / __host_btoa): the `base-64` package's
// string-building loops are slow in QuickJS. They accept what the HTML
// standard's forgiving-base64 decode accepts and throw its
// InvalidCharacterError DOMException otherwise.
import CLONE_SOURCE from "./structured-clone.lazy.js"; // as text (see regen.rs)
import { needArgs } from "./webidl.js";

const g = globalThis;
const nativeAtob = g.__host_atob;
const nativeBtoa = g.__host_btoa;
// Internal to the runtime: site code never sees them.
delete g.__host_atob;
delete g.__host_btoa;

const invalid = (message) => new DOMException(message, "InvalidCharacterError");

const btoa = (input) => {
  const out = nativeBtoa(String(input));
  if (out === null) throw invalid("The string to be encoded contains characters outside of the Latin1 range.");
  return out;
};
const atob = (input) => {
  const out = nativeAtob(String(input));
  if (out === null) throw invalid("Invalid character: the string to be decoded is not correctly encoded.");
  return out;
};

// structuredClone is compiled on first use (structured-clone.lazy.js).
const indirectEval = eval;
let clone;
function structuredClone(value, options = undefined) {
  needArgs(arguments.length, 1, "structuredClone");
  if (options !== undefined && options !== null && typeof options !== "object") throw new TypeError("structuredClone: options must be an object");
  const transfer = options && options.transfer !== undefined ? [...options.transfer] : [];
  return (clone ??= indirectEval(CLONE_SOURCE)())(value, transfer);
}

if (typeof g.structuredClone === "undefined") g.structuredClone = structuredClone;
if (typeof g.btoa === "undefined") g.btoa = btoa;
if (typeof g.atob === "undefined") g.atob = atob;
// The whole of the `queue-microtask` package, minus the dependency.
if (typeof g.queueMicrotask === "undefined") g.queueMicrotask = (fn) => void Promise.resolve().then(fn);
