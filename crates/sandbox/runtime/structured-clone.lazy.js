// structuredClone (the HTML Standard's StructuredSerialize and
// StructuredDeserialize in one pass, within one realm).
//
// Not bundled as code: the runtime build imports `*.lazy.js` files as text,
// and small.js compiles this one the first time site code calls
// structuredClone. It is one expression, a function returning
// clone(value, transfer); it uses only globals.
(() => {
"use strict";

const fail = (what) => {
  throw new DOMException(`${what} could not be cloned`, "DataCloneError");
};

const ERROR_NAMES = ["Error", "EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError"];

// Built-ins and runtime classes that hold state structuredClone can't copy.
const UNCLONEABLE = [
  "Promise", "WeakMap", "WeakSet", "WeakRef", "FinalizationRegistry", "SharedArrayBuffer",
  "URL", "URLSearchParams", "Headers", "Request", "Response", "FormData", "EventTarget", "Event",
  "AbortController", "TextEncoder", "TextDecoder", "CryptoKey",
];

const copyBuffer = (buf) => {
  if (buf.detached) fail("A detached ArrayBuffer");
  const out = buf.resizable ? new ArrayBuffer(buf.byteLength, { maxByteLength: buf.maxByteLength }) : new ArrayBuffer(buf.byteLength);
  new Uint8Array(out).set(new Uint8Array(buf));
  return out;
};

const ownEnumerableKeys = (o) => Object.keys(o);
// %TypedArray%.prototype[@@toStringTag]: a typed array's [[TypedArrayName]].
const typedArrayName = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Int8Array.prototype), Symbol.toStringTag).get;

function clone(value, memory) {
  if (typeof value === "symbol") fail("A Symbol");
  if (typeof value === "function") fail(`The function ${value.name || "(anonymous)"}`);
  if (value === null || typeof value !== "object") return value;
  if (memory.has(value)) return memory.get(value);

  let out;
  const deep = []; // [source, target] pairs whose own properties are copied
  if (value instanceof Boolean) out = Object(Boolean.prototype.valueOf.call(value));
  else if (value instanceof Number) out = Object(Number.prototype.valueOf.call(value));
  else if (value instanceof BigInt) out = Object(BigInt.prototype.valueOf.call(value));
  else if (value instanceof String) out = Object(String.prototype.valueOf.call(value));
  else if (value instanceof Date) out = new Date(Date.prototype.getTime.call(value));
  else if (value instanceof RegExp) out = new RegExp(value.source, value.flags);
  else if (value instanceof ArrayBuffer) out = copyBuffer(value);
  else if (ArrayBuffer.isView(value)) {
    const buffer = clone(value.buffer, memory);
    // A subclass (such as Buffer) is cloned as the typed array it extends.
    const C = value instanceof DataView ? DataView : globalThis[typedArrayName.call(value)];
    const length = value instanceof DataView ? value.byteLength : value.length;
    out = new C(buffer, value.byteOffset, length);
  } else if (value instanceof DOMException) {
    out = new DOMException(value.message, value.name);
  } else if (value instanceof Error) {
    const name = ERROR_NAMES.includes(value.name) ? value.name : "Error";
    out = new globalThis[name]();
    const message = Object.getOwnPropertyDescriptor(value, "message");
    if (message && "value" in message) {
      Object.defineProperty(out, "message", { value: String(message.value), writable: true, configurable: true });
    }
    if (typeof value.stack === "string") Object.defineProperty(out, "stack", { value: value.stack, writable: true, configurable: true });
  } else if (value instanceof Map) {
    out = new Map();
    memory.set(value, out);
    for (const [k, v] of Map.prototype.entries.call(value)) out.set(clone(k, memory), clone(v, memory));
    return out;
  } else if (value instanceof Set) {
    out = new Set();
    memory.set(value, out);
    for (const v of Set.prototype.values.call(value)) out.add(clone(v, memory));
    return out;
  } else if (Array.isArray(value)) {
    out = new Array(value.length);
    deep.push(value, out);
  } else {
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) {
      for (const name of UNCLONEABLE) {
        // A global still waiting to be compiled (an accessor) has no instances yet.
        const d = Object.getOwnPropertyDescriptor(globalThis, name);
        const C = d && d.value;
        if (typeof C === "function" && value instanceof C) fail(`A ${name}`);
      }
    }
    out = {};
    deep.push(value, out);
  }
  memory.set(value, out);
  if (deep.length) {
    for (const key of ownEnumerableKeys(value)) out[key] = clone(value[key], memory);
  }
  // An error's own `cause` is cloned too (after `memory` holds the error, so
  // an error that is its own cause works).
  if (value instanceof Error && !(value instanceof DOMException) && Object.hasOwn(value, "cause")) {
    Object.defineProperty(out, "cause", { value: clone(value.cause, memory), writable: true, configurable: true });
  }
  return out;
}

return (value, transfer) => {
  const memory = new Map();
  const buffers = [];
  for (const t of transfer) {
    if (!(t instanceof ArrayBuffer)) fail("Only ArrayBuffers can be transferred; this value");
    if (buffers.includes(t)) fail("An ArrayBuffer listed twice in transfer");
    memory.set(t, copyBuffer(t));
    buffers.push(t);
  }
  const out = clone(value, memory);
  // Transferred buffers are detached only once the clone has succeeded.
  for (const b of buffers) b.transfer();
  return out;
};
})
