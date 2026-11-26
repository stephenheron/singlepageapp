// structuredClone (@ungap/structured-clone), atob/btoa and queueMicrotask.
// atob/btoa are native (__host_atob / __host_btoa): the `base-64` package's
// string-building loops are slow in QuickJS. Behaviour is that package's: the
// same accepted input and the same InvalidCharacterError (an Error-derived
// function object).
import structuredClone from "@ungap/structured-clone";

const g = globalThis;
const nativeAtob = g.__host_atob;
const nativeBtoa = g.__host_btoa;
// Internal to the runtime: site code never sees them.
delete g.__host_atob;
delete g.__host_btoa;

const InvalidCharacterError = function (message) {
  this.message = message;
};
InvalidCharacterError.prototype = new Error();
InvalidCharacterError.prototype.name = "InvalidCharacterError";

const btoa = (input) => {
  const out = nativeBtoa(String(input));
  if (out === null) throw new InvalidCharacterError("The string to be encoded contains characters outside of the Latin1 range.");
  return out;
};
const atob = (input) => {
  const out = nativeAtob(String(input));
  if (out === null) throw new InvalidCharacterError("Invalid character: the string to be decoded is not correctly encoded.");
  return out;
};

if (typeof g.structuredClone === "undefined") g.structuredClone = (value) => structuredClone(value);
if (typeof g.btoa === "undefined") g.btoa = btoa;
if (typeof g.atob === "undefined") g.atob = atob;
// The whole of the `queue-microtask` package, minus the dependency.
if (typeof g.queueMicrotask === "undefined") g.queueMicrotask = (fn) => void Promise.resolve().then(fn);
