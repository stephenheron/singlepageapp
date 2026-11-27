// The WebAssembly JavaScript Interface: Module, Instance, Memory, Table,
// Global, the three error classes, validate, compile, instantiate and the two
// streaming functions, over the host's wasmi interpreter
// (src/engine/quickjs/wasm.rs over src/wasm/).
//
// Not bundled as code: the runtime build imports `*.lazy.js` files as text,
// and wasm.js compiles this one the first time site code touches
// `WebAssembly`. It is one expression, a function of the host calls,
// returning the namespace.
//
// What lives where. The host keeps the wasm objects; this file keeps the JS
// side of them and converts values (ToWebAssemblyValue and ToJSValue can run
// JS, so they happen here, and the host checks the raw values again). Every
// instance belongs to a group, one host store: the group of the memories,
// tables and globals it imports, else a new one. A group lives as long as
// this file's Group object, whose token owns the host store.
//
// A call into wasm returns either the results or, when wasm calls an
// imported JS function, that function's arguments with the suspended call:
// invoke() runs the function and resumes the call with its results, or drops
// it and rethrows if the function threw. So JS -> wasm -> JS -> wasm nests,
// and an exception thrown by an import leaves the wasm call unchanged.
//
// Raw values: one-letter type codes, `i` i32 and `f` f32 and `d` f64
// (numbers), `I` i64 (BigInt), `r` funcref (null or a host function handle),
// `e` externref (null or the group's number for the value).
((host) => {
"use strict";

const { WeakRef } = host.intrinsics;
const isObject = (v) => v !== null && (typeof v === "object" || typeof v === "function");

// --- errors ----------------------------------------------------------------------

class CompileError extends Error {}
class LinkError extends Error {}
class RuntimeError extends Error {}
for (const [C, name] of [[CompileError, "CompileError"], [LinkError, "LinkError"], [RuntimeError, "RuntimeError"]]) {
  Object.defineProperty(C.prototype, "name", { value: name, writable: true, configurable: true });
  Object.defineProperty(C, "name", { value: name, configurable: true });
}
host.init(CompileError, LinkError, RuntimeError);

// --- conversions -----------------------------------------------------------------

function bytesOf(source, what) {
  if (source instanceof ArrayBuffer || source instanceof SharedArrayBuffer) return new Uint8Array(source);
  if (ArrayBuffer.isView(source)) return new Uint8Array(source.buffer, source.byteOffset, source.byteLength);
  throw new TypeError(`${what}: the argument must be an ArrayBuffer or a typed array`);
}

// WebIDL [EnforceRange] unsigned long.
function u32(v, what) {
  const n = Number(v);
  if (!Number.isFinite(n)) throw new TypeError(`${what} must be a finite number`);
  const t = Math.trunc(n);
  if (t < 0 || t > 0xffffffff) throw new TypeError(`${what} is out of range`);
  return t;
}

const VALUE_TYPES = { i32: "i", i64: "I", f32: "f", f64: "d", anyfunc: "r", funcref: "r", externref: "e" };
const ELEMENT_TYPES = { anyfunc: "r", funcref: "r", externref: "e" };

// Exported wasm functions: function -> [group, handle].
const wasmFunctions = new WeakMap();
// Memories, tables and globals: object -> { kind, group, handle, ... }.
const objects = new WeakMap();
// Modules: module -> { id, token, imports, exports }.
const modules = new WeakMap();
const INTERNAL = Symbol("internal");

function toBigInt64(v) {
  if (typeof v === "number") throw new TypeError("Cannot convert a Number to a BigInt (i64 values are BigInts)");
  return BigInt.asIntN(64, BigInt(v));
}

// ToWebAssemblyValue: a JS value to a raw value of type `t` in group `gr`.
function toWasm(t, v, gr) {
  switch (t) {
    case "i":
      return v | 0;
    case "I":
      return toBigInt64(v);
    case "f":
    case "d":
      return +v;
    case "r": {
      if (v === null) return null;
      const w = wasmFunctions.get(v);
      if (w === undefined) throw new TypeError("WebAssembly: a funcref must be null or an exported WebAssembly function");
      return w[0] === gr ? w[1] : gr.adopt(v, w);
    }
    case "e":
      return v === null ? null : gr.extern(v);
    default:
      throw new TypeError("WebAssembly: v128 values can't be passed from JavaScript");
  }
}

// ToJSValue.
function fromWasm(t, raw, gr) {
  if (t === "r") return raw === null ? null : gr.func(raw);
  if (t === "e") return raw === null ? null : gr.externs[raw];
  return raw;
}

function toResults(types, v, gr) {
  if (types.length === 0) return [];
  if (types.length === 1) return [toWasm(types[0], v, gr)];
  if (!isObject(v)) throw new TypeError("WebAssembly: a function with several results must return an iterable");
  const list = [...v];
  if (list.length !== types.length) throw new TypeError(`WebAssembly: expected ${types.length} results, got ${list.length}`);
  return list.map((x, i) => toWasm(types[i], x, gr));
}

function fromResults(types, raw, gr) {
  if (types.length === 0) return undefined;
  if (types.length === 1) return fromWasm(types[0], raw[0], gr);
  return raw.map((x, i) => fromWasm(types[i], x, gr));
}

// The default value of a type (DefaultValue).
const defaultFor = (t, gr) => (t === "I" ? 0n : t === "r" ? null : t === "e" ? gr.extern(undefined) : 0);

// --- groups ----------------------------------------------------------------------

class Group {
  constructor() {
    const [id, token] = host.group();
    this.id = id;
    this.token = token; // owns the host store
    this.used = false; // an instance lives here
    this.funcs = new Map(); // handle -> exported function
    this.imports = new Map(); // handle -> { fn, params, results } of an imported JS function
    this.objects = new Map(); // "m1", "t2", "g3" -> Memory, Table, Global
    this.externs = [];
    this.externIndex = new Map();
    this.adopted = new Map(); // function of another group -> handle here
  }

  extern(v) {
    let i = this.externIndex.get(v);
    if (i === undefined) {
      i = this.externs.length;
      this.externs.push(v);
      this.externIndex.set(v, i);
    }
    return i;
  }

  func(handle, params, results) {
    const imported = this.imports.get(handle);
    if (imported !== undefined && imported.adopted) return imported.fn;
    let f = this.funcs.get(handle);
    if (f !== undefined) return f;
    if (params === undefined) [params, results] = host.func_type(this.id, handle);
    const gr = this;
    // An imported JS function, exported (or read from a table), is a new
    // Exported Function, not the JS function itself; calling it converts the
    // arguments and the result as a call from wasm would.
    f = imported !== undefined
      ? (...args) => {
          const raw = [...params].map((t, i) => fromWasm(t, toWasm(t, args[i], gr), gr));
          return fromResults(results, toResults(results, imported.fn(...raw), gr), gr);
        }
      : (...args) => invoke(gr, handle, params, results, args);
    Object.defineProperty(f, "length", { value: params.length });
    Object.defineProperty(f, "name", { value: String(handle) });
    wasmFunctions.set(f, [gr, handle]);
    this.funcs.set(handle, f);
    return f;
  }

  // A function of another group as a function of this one (each group is a
  // separate store): a host function that calls it through JS. Emscripten's
  // addFunction does this, putting a function of a small helper module into
  // the main module's table.
  adopt(fn, [other, handle]) {
    let h = this.adopted.get(fn);
    if (h === undefined) {
      const [params, results] = host.func_type(other.id, handle);
      h = host.host_func(this.id, params, results);
      this.imports.set(h, { fn, params, results, adopted: true });
      this.adopted.set(fn, h);
    }
    return h;
  }

  object(C, key, ...info) {
    let o = this.objects.get(key);
    if (o === undefined) {
      o = new C(INTERNAL, this, ...info);
      this.objects.set(key, o);
    }
    return o;
  }
}

// Memories, tables and globals made in JS go in one group until an instance
// joins it (so a module importing several of them can link to all), then in
// a new one (so the old one can be freed with what uses it).
let spare = null;
function standaloneGroup() {
  let gr = spare && spare.deref();
  if (gr === undefined || gr === null || gr.used) {
    gr = new Group();
    spare = new WeakRef(gr);
  }
  return gr;
}

function invoke(gr, handle, params, results, args) {
  const raw = [];
  for (let i = 0; i < params.length; i++) raw.push(toWasm(params[i], args[i], gr));
  let r = host.call(gr.id, handle, raw);
  while (r.length === 3) {
    const [call, fh, rawArgs] = r;
    let out;
    try {
      const imp = gr.imports.get(fh);
      const jsArgs = [];
      for (let i = 0; i < rawArgs.length; i++) jsArgs.push(fromWasm(imp.params[i], rawArgs[i], gr));
      const fn = imp.fn;
      out = toResults(imp.results, fn(...jsArgs), gr);
    } catch (e) {
      host.abort(call);
      throw e;
    }
    r = host.resume(call, out);
  }
  return fromResults(results, r[0], gr);
}

function own(o, kind, what) {
  const info = objects.get(o);
  if (info === undefined || info.kind !== kind) throw new TypeError(`${what}: not a WebAssembly.${kind[0].toUpperCase()}${kind.slice(1)}`);
  return info;
}

function needNew(target, name) {
  if (target === undefined) throw new TypeError(`WebAssembly.${name} must be called with new`);
}

// --- Module, Instance ------------------------------------------------------------

class Module {
  constructor(bytes) {
    needNew(new.target, "Module");
    const [id, token, imports, exports] = host.compile(bytesOf(bytes, "WebAssembly.Module"));
    modules.set(this, { id, token, imports, exports });
  }

  static imports(module) {
    return moduleOf(module, "WebAssembly.Module.imports").imports.map(([m, name, kind]) => ({ module: m, name, kind }));
  }

  static exports(module) {
    return moduleOf(module, "WebAssembly.Module.exports").exports.map(([name, kind]) => ({ name, kind }));
  }

  static customSections(module, sectionName) {
    const m = moduleOf(module, "WebAssembly.Module.customSections");
    if (arguments.length < 2) throw new TypeError("WebAssembly.Module.customSections: a section name is required");
    return host.custom_sections(m.id, String(sectionName)).map((b) => b.buffer);
  }
}

function moduleOf(module, what) {
  const m = modules.get(module);
  if (m === undefined) throw new TypeError(`${what}: the argument must be a WebAssembly.Module`);
  return m;
}

function instantiate(m, importObject) {
  if (importObject !== undefined && !isObject(importObject)) throw new TypeError("WebAssembly.Instance: the imports must be an object");
  if (m.imports.length > 0 && importObject === undefined) throw new TypeError("WebAssembly.Instance: this module needs imports");
  const values = [];
  let gr = null;
  for (const [mod, name, kind] of m.imports) {
    const ns = importObject[mod];
    if (!isObject(ns)) throw new TypeError(`WebAssembly.Instance: import module "${mod}" must be an object`);
    const v = ns[name];
    values.push(v);
    const o = kind !== "function" && objects.get(v);
    if (o) {
      if (gr !== null && o.group !== gr) {
        throw new LinkError("WebAssembly.Instance: the memories, tables and globals it imports must come from one store (create them before instantiating anything that uses one of them)");
      }
      gr = o.group;
    }
  }
  gr ??= new Group();
  gr.used = true;
  const resolved = [];
  const hostFns = [];
  m.imports.forEach(([mod, name, kind], i) => {
    const v = values[i];
    const what = `WebAssembly.Instance: import "${mod}"."${name}"`;
    if (kind === "function") {
      if (typeof v !== "function") throw new LinkError(`${what} must be a function`);
      const w = wasmFunctions.get(v);
      if (w !== undefined && w[0] === gr) resolved.push([1, w[1]]);
      else {
        resolved.push([0, 0]);
        hostFns.push(v);
      }
    } else if (kind === "memory" || kind === "table") {
      const o = objects.get(v);
      if (o === undefined || o.kind !== kind) throw new LinkError(`${what} must be a WebAssembly.${kind === "memory" ? "Memory" : "Table"}`);
      resolved.push([kind === "memory" ? 2 : 3, o.handle]);
    } else if (kind === "global") {
      const o = objects.get(v);
      if (o !== undefined && o.kind === "global") resolved.push([4, o.handle]);
      else if (typeof v === "number" || typeof v === "bigint") resolved.push([5, v]);
      else throw new LinkError(`${what} must be a number, a BigInt or a WebAssembly.Global`);
    } else {
      throw new LinkError(`${what}: ${kind} imports are not supported`);
    }
  });
  const [hosts, exports, start] = host.instantiate(gr.id, m.id, resolved);
  hosts.forEach(([h, params, results], i) => gr.imports.set(h, { fn: hostFns[i], params, results }));
  const out = Object.create(null);
  for (const [name, kind, h, a, b] of exports) {
    if (kind === "function") out[name] = gr.func(h, a, b);
    else if (kind === "memory") out[name] = gr.object(Memory, `m${h}`, h);
    else if (kind === "table") out[name] = gr.object(Table, `t${h}`, h, a);
    else out[name] = gr.object(Global, `g${h}`, h, a, b);
  }
  Object.freeze(out);
  if (start !== null) invoke(gr, start, "", "", []);
  return out;
}

class Instance {
  #exports;
  constructor(module, importObject) {
    needNew(new.target, "Instance");
    this.#exports = instantiate(moduleOf(module, "WebAssembly.Instance"), importObject);
  }

  get exports() {
    if (!(#exports in this)) throw new TypeError("WebAssembly.Instance.exports: not a WebAssembly.Instance");
    return this.#exports;
  }
}

// --- Memory, Table, Global -------------------------------------------------------

class Memory {
  constructor(descriptor, gr, handle) {
    needNew(new.target, "Memory");
    if (descriptor === INTERNAL) {
      objects.set(this, { kind: "memory", group: gr, handle });
      return;
    }
    if (!isObject(descriptor)) throw new TypeError("WebAssembly.Memory: the descriptor must be an object");
    if (descriptor.initial === undefined) throw new TypeError("WebAssembly.Memory: initial is required");
    const min = u32(descriptor.initial, "WebAssembly.Memory: initial");
    const max = descriptor.maximum === undefined ? null : u32(descriptor.maximum, "WebAssembly.Memory: maximum");
    if (descriptor.shared) throw new TypeError("WebAssembly.Memory: shared memories are not supported");
    if (min > 65536 || (max !== null && (max > 65536 || max < min))) throw new RangeError("WebAssembly.Memory: invalid initial or maximum size");
    const g = standaloneGroup();
    const h = host.memory_new(g.id, min, max);
    objects.set(this, { kind: "memory", group: g, handle: h });
    g.objects.set(`m${h}`, this);
  }

  get buffer() {
    const o = own(this, "memory", "WebAssembly.Memory.buffer");
    return host.memory_buffer(o.group.id, o.handle);
  }

  grow(delta) {
    const o = own(this, "memory", "WebAssembly.Memory.grow");
    return host.memory_grow(o.group.id, o.handle, u32(delta, "WebAssembly.Memory.grow(): delta"));
  }
}

class Table {
  constructor(descriptor, value, ...info) {
    needNew(new.target, "Table");
    if (descriptor === INTERNAL) {
      const [handle, element] = info;
      objects.set(this, { kind: "table", group: value, handle, element });
      return;
    }
    if (!isObject(descriptor)) throw new TypeError("WebAssembly.Table: the descriptor must be an object");
    const element = ELEMENT_TYPES[String(descriptor.element)];
    if (element === undefined) throw new TypeError("WebAssembly.Table: element must be \"anyfunc\", \"funcref\" or \"externref\"");
    if (descriptor.initial === undefined) throw new TypeError("WebAssembly.Table: initial is required");
    const min = u32(descriptor.initial, "WebAssembly.Table: initial");
    const max = descriptor.maximum === undefined ? null : u32(descriptor.maximum, "WebAssembly.Table: maximum");
    if (max !== null && max < min) throw new RangeError("WebAssembly.Table: maximum is below initial");
    const g = standaloneGroup();
    const init = arguments.length < 2 ? defaultFor(element, g) : toWasm(element, value, g);
    const h = host.table_new(g.id, element, min, max, init);
    objects.set(this, { kind: "table", group: g, handle: h, element });
    g.objects.set(`t${h}`, this);
  }

  get length() {
    const o = own(this, "table", "WebAssembly.Table.length");
    return host.table_size(o.group.id, o.handle);
  }

  get(index) {
    const o = own(this, "table", "WebAssembly.Table.get");
    return fromWasm(o.element, host.table_get(o.group.id, o.handle, u32(index, "WebAssembly.Table.get(): index")), o.group);
  }

  set(index, value) {
    const o = own(this, "table", "WebAssembly.Table.set");
    const i = u32(index, "WebAssembly.Table.set(): index");
    const v = arguments.length < 2 ? defaultFor(o.element, o.group) : toWasm(o.element, value, o.group);
    host.table_set(o.group.id, o.handle, i, v);
  }

  grow(delta, value) {
    const o = own(this, "table", "WebAssembly.Table.grow");
    const d = u32(delta, "WebAssembly.Table.grow(): delta");
    const v = arguments.length < 2 ? defaultFor(o.element, o.group) : toWasm(o.element, value, o.group);
    return host.table_grow(o.group.id, o.handle, d, v);
  }
}

class Global {
  constructor(descriptor, v, ...info) {
    needNew(new.target, "Global");
    if (descriptor === INTERNAL) {
      const [handle, type, mutable] = info;
      objects.set(this, { kind: "global", group: v, handle, type, mutable });
      return;
    }
    if (!isObject(descriptor)) throw new TypeError("WebAssembly.Global: the descriptor must be an object");
    const mutable = Boolean(descriptor.mutable);
    const type = VALUE_TYPES[String(descriptor.value)];
    if (type === undefined) throw new TypeError("WebAssembly.Global: value must be a WebAssembly value type");
    const g = standaloneGroup();
    const raw = arguments.length < 2 ? defaultFor(type, g) : toWasm(type, v, g);
    const h = host.global_new(g.id, type, mutable, raw);
    objects.set(this, { kind: "global", group: g, handle: h, type, mutable });
    g.objects.set(`g${h}`, this);
  }

  get value() {
    const o = own(this, "global", "WebAssembly.Global.value");
    return fromWasm(o.type, host.global_get(o.group.id, o.handle), o.group);
  }

  set value(v) {
    const o = own(this, "global", "WebAssembly.Global.value");
    if (!o.mutable) throw new TypeError("WebAssembly.Global: can't set an immutable global");
    host.global_set(o.group.id, o.handle, toWasm(o.type, v, o.group));
  }

  valueOf() {
    return this.value;
  }
}

// --- the namespace ---------------------------------------------------------------

function settle(f) {
  try {
    return Promise.resolve(f());
  } catch (e) {
    return Promise.reject(e);
  }
}

// A Response's bytes, for the streaming functions (which compile fetch).
function responseBytes(source) {
  return Promise.resolve(source).then((r) => {
    if (!(r instanceof globalThis.Response)) throw new TypeError("WebAssembly: the argument must be a Response or a promise of one");
    const type = r.headers.get("content-type");
    if (type === null || type.split(";")[0].trim().toLowerCase() !== "application/wasm") {
      throw new TypeError("WebAssembly: the response's Content-Type must be application/wasm");
    }
    if (!r.ok) throw new TypeError(`WebAssembly: the response's status is ${r.status}`);
    return r.arrayBuffer();
  });
}

const WebAssembly = {
  validate(bytes) {
    return host.validate(bytesOf(bytes, "WebAssembly.validate"));
  },
  compile(bytes) {
    return settle(() => new Module(bytes));
  },
  instantiate(source, importObject) {
    return settle(() => {
      if (modules.has(source)) return new Instance(source, importObject);
      const module = new Module(source);
      return { module, instance: new Instance(module, importObject) };
    });
  },
  compileStreaming(source) {
    return responseBytes(source).then((bytes) => new Module(bytes));
  },
  instantiateStreaming(source, importObject) {
    return responseBytes(source).then((bytes) => {
      const module = new Module(bytes);
      return { module, instance: new Instance(module, importObject) };
    });
  },
};

const classes = { Module, Instance, Memory, Table, Global, CompileError, LinkError, RuntimeError };
for (const [name, C] of Object.entries(classes)) {
  Object.defineProperty(WebAssembly, name, { value: C, writable: true, configurable: true, enumerable: false });
  if (C.prototype instanceof Error) continue;
  Object.defineProperty(C.prototype, Symbol.toStringTag, { value: `WebAssembly.${name}`, configurable: true });
}
Object.defineProperty(WebAssembly, Symbol.toStringTag, { value: "WebAssembly", configurable: true });
return WebAssembly;
})
