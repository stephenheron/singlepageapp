// Small WebIDL conventions shared by the runtime's classes.

// IDL attributes and operations are enumerable, and instances report their
// interface name to Object.prototype.toString. (Also restores the class name,
// which the bundler may rename.)
export function idlClass(C, name) {
  const proto = C.prototype;
  for (const key of Object.getOwnPropertyNames(proto)) {
    if (key === "constructor") continue;
    const d = Object.getOwnPropertyDescriptor(proto, key);
    d.enumerable = true;
    Object.defineProperty(proto, key, d);
  }
  Object.defineProperty(proto, Symbol.toStringTag, { value: name, configurable: true });
  Object.defineProperty(C, "name", { value: name, configurable: true });
}

// A global as the web defines it: writable, configurable, not enumerable.
export function defineGlobal(name, value) {
  Object.defineProperty(globalThis, name, { value, writable: true, configurable: true, enumerable: false });
}

// WebIDL USVString conversion: ToString (a TypeError for a Symbol), then lone
// surrogates replaced with U+FFFD.
export function usv(v) {
  const s = `${v}`;
  return s.isWellFormed() ? s : s.toWellFormed();
}

// WebIDL DOMString conversion.
export function str(v) {
  return `${v}`;
}

export function needArgs(given, n, what) {
  if (given < n) throw new TypeError(`${what}: ${n} argument${n === 1 ? "" : "s"} required, but only ${given} present`);
}
