// @generated from crates/sandbox/runtime (inputs sha256:e464001c7a5978c7907a88d46d2470be1c61db1aeadc85acf8195a7c8b91054c) by
// `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate`. Do not edit.
(function(){var e=Object.defineProperty,__name=(t,n)=>e(t,`name`,{value:n,configurable:!0}),t=`// crypto.subtle and CryptoKey: digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA
// (P-256, P-384), enough for JWTs (HS*, RS*, ES256, ES384) and webhook
// signatures. Other algorithms reject clearly.
//
// Not bundled as code: the runtime build imports \`*.lazy.js\` files as text,
// and host-bridges.js compiles this one the first time site code touches
// crypto.subtle or CryptoKey, so contexts that never do (most) don't pay for
// compiling it. It is one expression, a function returning
// { subtle, CryptoKey }; it uses only globals.
(() => {
"use strict";

const toBytes = (data) => {
  if (data instanceof ArrayBuffer || data instanceof SharedArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new TypeError("data must be an ArrayBuffer or a typed array");
};
const toArrayBuffer = (bytes) => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);

// Canonical names, looked up case-insensitively as Web Crypto does.
const NAMES = Object.fromEntries(
  ["SHA-1", "SHA-256", "SHA-384", "SHA-512", "HMAC", "RSASSA-PKCS1-v1_5", "ECDSA"].map((n) => [n.toUpperCase(), n]),
);
const HASHES = ["SHA-1", "SHA-256", "SHA-384", "SHA-512"];
const rawName = (alg) => String(typeof alg === "object" && alg ? alg.name : alg);
const algName = (alg) => NAMES[rawName(alg).toUpperCase()] || rawName(alg);
const hashName = (alg) => {
  const name = algName(alg);
  if (!HASHES.includes(name)) throw new DOMException(\`Unsupported hash algorithm: \${name}\`, "NotSupportedError");
  return name;
};
// JOSE "alg" values a JWK may carry, per algorithm.
const JWK_ALGS = {
  HMAC: { HS1: "SHA-1", HS256: "SHA-256", HS384: "SHA-384", HS512: "SHA-512" },
  "RSASSA-PKCS1-v1_5": { RS1: "SHA-1", RS256: "SHA-256", RS384: "SHA-384", RS512: "SHA-512" },
};
const CURVES = ["P-256", "P-384"];
const b64url = (bytes) => bytes.toBase64({ alphabet: "base64url", omitPadding: true });

const KEY = Symbol("key material");
class CryptoKey {
  constructor(type, algorithm, extractable, usages, material) {
    this.type = type;
    this.algorithm = algorithm;
    this.extractable = extractable;
    this.usages = usages;
    // { raw } for a secret key, { der, spki } (PKCS#8 / SPKI) for the others.
    Object.defineProperty(this, KEY, { value: material });
  }
}
Object.defineProperty(CryptoKey.prototype, Symbol.toStringTag, { value: "CryptoKey", configurable: true });

const notSupported = (what) =>
  Promise.reject(
    new DOMException(\`crypto.subtle.\${what} isn't supported in server code (digest, HMAC, RSASSA-PKCS1-v1_5 and ECDSA only)\`, "NotSupportedError"),
  );
// Host errors (bad key material, a failed signature) as DOMExceptions.
const hostCall = (name, f) => {
  try {
    return f();
  } catch (e) {
    throw e instanceof DOMException ? e : new DOMException(e.message, name);
  }
};
const checkUsages = (usages, allowed) => {
  const list = [...usages];
  for (const u of list) if (!allowed.includes(u)) throw new DOMException(\`Invalid key usage: \${u}\`, "SyntaxError");
  return list;
};
const keyFor = (key, name, usage) => {
  if (!(key instanceof CryptoKey)) throw new DOMException("The key is not a CryptoKey", "InvalidAccessError");
  if (key.algorithm.name !== name) throw new DOMException(\`The key is for \${key.algorithm.name}, not \${name}\`, "InvalidAccessError");
  if (!key.usages.includes(usage)) throw new DOMException(\`The key does not allow \${usage}\`, "InvalidAccessError");
  return key;
};

function importHmac(format, keyData, algorithm, extractable, usages) {
  const hash = hashName(algorithm.hash);
  let raw;
  if (format === "raw") raw = new Uint8Array(toBytes(keyData));
  else if (format === "jwk") {
    if (!keyData || keyData.kty !== "oct" || typeof keyData.k !== "string") throw new DOMException("expected an oct JWK", "DataError");
    if (keyData.alg !== undefined && JWK_ALGS.HMAC[keyData.alg] !== hash) throw new DOMException(\`JWK alg \${keyData.alg} doesn't match \${hash}\`, "DataError");
    raw = hostCall("DataError", () => Uint8Array.fromBase64(keyData.k, { alphabet: "base64url" }));
  } else return notSupported(\`importKey(\${format}, HMAC)\`);
  const length = algorithm.length === undefined ? raw.length * 8 : algorithm.length;
  if (length !== raw.length * 8) throw new DOMException("HMAC length doesn't match the key", "DataError");
  return new CryptoKey("secret", { name: "HMAC", hash: { name: hash }, length }, !!extractable, checkUsages(usages, ["sign", "verify"]), { raw });
}

function importAsymmetric(format, keyData, algorithm, extractable, usages) {
  const name = algName(algorithm);
  const ec = name === "ECDSA";
  let hash;
  let curve;
  let data;
  if (ec) {
    curve = algorithm.namedCurve;
    if (!CURVES.includes(curve)) throw new DOMException(\`Unsupported namedCurve: \${curve} (P-256 or P-384)\`, "NotSupportedError");
  } else hash = hashName(algorithm.hash);
  if (format === "spki" || format === "pkcs8" || (format === "raw" && ec)) data = toBytes(keyData);
  else if (format === "jwk") {
    if (!keyData || typeof keyData !== "object") throw new DOMException("expected a JWK", "DataError");
    if (keyData.kty !== (ec ? "EC" : "RSA")) throw new DOMException(\`expected a \${ec ? "EC" : "RSA"} JWK\`, "DataError");
    if (!ec && keyData.alg !== undefined && JWK_ALGS[name][keyData.alg] !== hash) {
      throw new DOMException(\`JWK alg \${keyData.alg} doesn't match \${hash}\`, "DataError");
    }
    data = new TextEncoder().encode(JSON.stringify(keyData));
  } else return notSupported(\`importKey(\${format}, \${name})\`);
  const info = hostCall("DataError", () => __host_key_import(format, data, curve));
  if ((format === "spki" || format === "raw") && info.type !== "public") throw new DOMException("expected a public key", "DataError");
  if (format === "pkcs8" && info.type !== "private") throw new DOMException("expected a private key", "DataError");
  if (info.kty !== (ec ? "EC" : "RSA")) throw new DOMException(\`expected \${ec ? "an EC" : "an RSA"} key\`, "DataError");
  const alg = ec
    ? { name, namedCurve: info.namedCurve }
    : { name, hash: { name: hash }, modulusLength: info.modulusLength, publicExponent: info.publicExponent };
  const allowed = info.type === "private" ? ["sign"] : ["verify"];
  return new CryptoKey(info.type, alg, !!extractable, checkUsages(usages, allowed), { der: info.der, spki: info.spki });
}

const pkcs1 = (key) => key.algorithm.name === "RSASSA-PKCS1-v1_5";
const sigHash = (alg, key) => (pkcs1(key) ? key.algorithm.hash.name : hashName(alg.hash));

const subtle = {
  async digest(alg, data) {
    return toArrayBuffer(__host_digest(hashName(alg), toBytes(data)));
  },
  async importKey(format, keyData, algorithm, extractable, usages) {
    const name = algName(algorithm);
    if (name === "HMAC") return importHmac(format, keyData, algorithm, extractable, usages);
    if (name === "RSASSA-PKCS1-v1_5" || name === "ECDSA") return importAsymmetric(format, keyData, algorithm, extractable, usages);
    return notSupported(\`importKey(\${format}, \${name})\`);
  },
  async exportKey(format, key) {
    if (!(key instanceof CryptoKey)) throw new TypeError("exportKey needs a CryptoKey");
    if (!key.extractable) throw new DOMException("key is not extractable", "InvalidAccessError");
    const m = key[KEY];
    if (key.type === "secret") {
      if (format === "raw") return toArrayBuffer(m.raw);
      if (format === "jwk") {
        const alg = Object.keys(JWK_ALGS.HMAC).find((a) => JWK_ALGS.HMAC[a] === key.algorithm.hash.name);
        return { kty: "oct", k: b64url(m.raw), alg, ext: true, key_ops: [...key.usages] };
      }
    } else if ((format === "spki" && key.type === "public") || (format === "pkcs8" && key.type === "private")) {
      return toArrayBuffer(m.der);
    }
    return notSupported(\`exportKey(\${format}) of a \${key.type} \${key.algorithm.name} key\`);
  },
  async generateKey(algorithm, extractable, usages) {
    if (algName(algorithm) !== "HMAC") return notSupported(\`generateKey(\${algName(algorithm)})\`);
    const hash = hashName(algorithm.hash);
    const bits = algorithm.length === undefined ? (hash === "SHA-384" || hash === "SHA-512" ? 1024 : 512) : algorithm.length;
    if (!Number.isInteger(bits) || bits <= 0 || bits % 8 || bits > 65536 * 8) throw new DOMException("invalid HMAC key length", "OperationError");
    const raw = __host_random(bits / 8);
    return new CryptoKey("secret", { name: "HMAC", hash: { name: hash }, length: bits }, !!extractable, checkUsages(usages, ["sign", "verify"]), { raw });
  },
  async sign(alg, key, data) {
    const name = algName(alg);
    if (name === "HMAC") return toArrayBuffer(__host_hmac(keyFor(key, name, "sign").algorithm.hash.name, key[KEY].raw, toBytes(data)));
    if (name !== "RSASSA-PKCS1-v1_5" && name !== "ECDSA") return notSupported(\`sign(\${name})\`);
    keyFor(key, name, "sign");
    return toArrayBuffer(hostCall("OperationError", () => __host_sign(name, sigHash(alg, key), key[KEY].der, toBytes(data), "ieee-p1363")));
  },
  async verify(alg, key, signature, data) {
    const name = algName(alg);
    if (name === "HMAC") {
      return __host_hmac_verify(keyFor(key, name, "verify").algorithm.hash.name, key[KEY].raw, toBytes(data), toBytes(signature));
    }
    if (name !== "RSASSA-PKCS1-v1_5" && name !== "ECDSA") return notSupported(\`verify(\${name})\`);
    keyFor(key, name, "verify");
    return hostCall("OperationError", () => __host_verify(name, sigHash(alg, key), key[KEY].spki, toBytes(signature), toBytes(data), "ieee-p1363"));
  },
  encrypt: () => notSupported("encrypt"),
  decrypt: () => notSupported("decrypt"),
  deriveKey: () => notSupported("deriveKey"),
  deriveBits: () => notSupported("deriveBits"),
  wrapKey: () => notSupported("wrapKey"),
  unwrapKey: () => notSupported("unwrapKey"),
};

return { subtle, CryptoKey };
})
`;let n=globalThis,define=(e,t)=>Object.defineProperty(n,e,{value:t,writable:!0,configurable:!0,enumerable:!1});define(`self`,n),define(`global`,n),define(`process`,{env:{},browser:!0,version:``,versions:{},platform:`browser`,argv:[],cwd:()=>`/`,nextTick:(e,...t)=>queueMicrotask(()=>e(...t))});let r=Date.now();define(`performance`,{timeOrigin:r,now:()=>Date.now()-r});let i=1,a=/* @__PURE__ */ new Map;function sleepThen(e,t,n){let r=i++;a.set(e,r),__host_sleep(r,Math.max(0,Number(t)||0)).then(t=>{if(a.get(e)===r){if(t!==`fired`)return void a.delete(e);n()}})}function runTimer(e,t){try{typeof e==`function`&&e(...t)}catch(e){console.error(`Uncaught error in timer:`,e&&e.stack?e.stack:String(e))}}define(`setTimeout`,(e,t,...n)=>{let r=i++;return sleepThen(r,t,()=>{a.delete(r),runTimer(e,n)}),r}),define(`setInterval`,(e,t,...n)=>{let r=i++,tick=()=>sleepThen(r,t,()=>{runTimer(e,n),a.has(r)&&tick()});return tick(),r});function clearTimer(e){let t=a.get(e);t!==void 0&&(a.delete(e),__host_clear_sleep(t))}define(`clearTimeout`,clearTimer),define(`clearInterval`,clearTimer);let o=eval,s,loadWebCrypto=()=>s||=o(t)();Object.defineProperty(n,"CryptoKey",{get:()=>loadWebCrypto().CryptoKey,set(e){Object.defineProperty(n,"CryptoKey",{value:e,writable:!0,configurable:!0,enumerable:!1})},configurable:!0,enumerable:!1}),define(`crypto`,{get subtle(){return loadWebCrypto().subtle},randomUUID:()=>__host_uuid(),getRandomValues(e){if(!ArrayBuffer.isView(e)||e instanceof Float32Array||e instanceof Float64Array||e instanceof DataView)throw new DOMException(`getRandomValues needs an integer typed array`,`TypeMismatchError`);if(e.byteLength>65536)throw new DOMException(`getRandomValues: at most 65536 bytes`,`QuotaExceededError`);return new Uint8Array(e.buffer,e.byteOffset,e.byteLength).set(__host_random(e.byteLength)),e}});function idlClass(e,t){let n=e.prototype;for(let e of Object.getOwnPropertyNames(n)){if(e===`constructor`)continue;let t=Object.getOwnPropertyDescriptor(n,e);t.enumerable=!0,Object.defineProperty(n,e,t)}Object.defineProperty(n,Symbol.toStringTag,{value:t,configurable:!0}),Object.defineProperty(e,"name",{value:t,configurable:!0})}function defineGlobal(e,t){Object.defineProperty(globalThis,e,{value:t,writable:!0,configurable:!0,enumerable:!1})}function usv$1(e){let t=`${e}`;return t.isWellFormed()?t:t.toWellFormed()}__name(usv$1,`usv`);function str(e){return`${e}`}function needArgs(e,t,n){if(e<t)throw TypeError(`${n}: ${t} argument${t===1?``:`s`} required, but only ${e} present`)}let c=globalThis,l=c.__host_url_parse,u=c.__host_url_set,d=c.__host_form_parse;delete c.__host_url_parse,delete c.__host_url_set,delete c.__host_form_parse;let formEncode=e=>encodeURIComponent(e).replace(/[!'()~]|%20/g,e=>e===`%20`?`+`:`%`+e.charCodeAt(0).toString(16).toUpperCase()),serialize=e=>e.map(([e,t])=>formEncode(e)+`=`+formEncode(t)).join(`&`),setParamsList,attachParams;var URLSearchParams=class{#e=[];#t=null;static{setParamsList=(e,t)=>{e.#e=t},attachParams=(e,t)=>{e.#t=t}}constructor(e=``){if(e!==null&&(typeof e==`object`||typeof e==`function`)){let t=e[Symbol.iterator];if(t!=null){if(typeof t!=`function`)throw TypeError(`URLSearchParams: init is not iterable`);for(let t of e){if(t===null||typeof t!=`object`&&typeof t!=`function`)throw TypeError(`URLSearchParams: each pair must be a sequence`);let e=[...t];if(e.length!==2)throw TypeError(`URLSearchParams: each pair must have exactly two items`);this.#e.push([usv$1(e[0]),usv$1(e[1])])}}else for(let t of Reflect.ownKeys(e)){let n=Reflect.getOwnPropertyDescriptor(e,t);n&&n.enumerable&&this.#e.push([usv$1(t),usv$1(e[t])])}}else{let t=usv$1(e);t.startsWith(`?`)&&(t=t.slice(1)),this.#e=d(t)}}#n(){this.#t&&this.#t(serialize(this.#e))}get size(){return this.#e.length}append(e,t){needArgs(arguments.length,2,`URLSearchParams.append`),this.#e.push([usv$1(e),usv$1(t)]),this.#n()}delete(e,t=void 0){needArgs(arguments.length,1,`URLSearchParams.delete`);let n=usv$1(e),r=t===void 0?void 0:usv$1(t);this.#e=this.#e.filter(([e,t])=>e!==n||r!==void 0&&t!==r),this.#n()}get(e){needArgs(arguments.length,1,`URLSearchParams.get`);let t=usv$1(e),n=this.#e.find(([e])=>e===t);return n?n[1]:null}getAll(e){needArgs(arguments.length,1,`URLSearchParams.getAll`);let t=usv$1(e);return this.#e.filter(([e])=>e===t).map(([,e])=>e)}has(e,t=void 0){needArgs(arguments.length,1,`URLSearchParams.has`);let n=usv$1(e),r=t===void 0?void 0:usv$1(t);return this.#e.some(([e,t])=>e===n&&(r===void 0||t===r))}set(e,t){needArgs(arguments.length,2,`URLSearchParams.set`);let n=usv$1(e),r=usv$1(t),i=this.#e.findIndex(([e])=>e===n);i===-1?this.#e.push([n,r]):(this.#e[i]=[n,r],this.#e=this.#e.filter(([e],t)=>t<=i||e!==n)),this.#n()}sort(){this.#e=this.#e.toSorted(([e],[t])=>e<t?-1:+(e>t)),this.#n()}forEach(e,t=void 0){if(typeof e!=`function`)throw TypeError(`URLSearchParams.forEach: callback is not a function`);for(let n=0;n<this.#e.length;n++){let[r,i]=this.#e[n];e.call(t,i,r,this)}}*entries(){for(let e=0;e<this.#e.length;e++)yield[this.#e[e][0],this.#e[e][1]]}*keys(){for(let e=0;e<this.#e.length;e++)yield this.#e[e][0]}*values(){for(let e=0;e<this.#e.length;e++)yield this.#e[e][1]}toString(){return serialize(this.#e)}};idlClass(URLSearchParams,`URLSearchParams`),Object.defineProperty(URLSearchParams.prototype,Symbol.iterator,{value:URLSearchParams.prototype.entries,writable:!0,configurable:!0});var f=class URL{#e;#t=null;constructor(e,t=void 0){needArgs(arguments.length,1,`URL`);let n=l(usv$1(e),t===void 0?void 0:usv$1(t));if(n===null)throw TypeError(`Invalid URL: ${usv$1(e)}`);this.#e=n}static canParse(e,t=void 0){return needArgs(arguments.length,1,`URL.canParse`),l(usv$1(e),t===void 0?void 0:usv$1(t))!==null}static parse(e,t=void 0){needArgs(arguments.length,1,`URL.parse`);let n=usv$1(e),r=t===void 0?void 0:usv$1(t);try{return new URL(n,r)}catch{return null}}#n(e,t){let n=u(this.#e[0],e,usv$1(t));if(n===null){if(e===`href`)throw TypeError(`Invalid URL: ${usv$1(t)}`);return}let r=n[9]!==this.#e[9];this.#e=n,r&&this.#t&&setParamsList(this.#t,d(n[9].slice(1)))}get href(){return this.#e[0]}set href(e){this.#n(`href`,e)}get origin(){return this.#e[1]}get protocol(){return this.#e[2]}set protocol(e){this.#n(`protocol`,e)}get username(){return this.#e[3]}set username(e){this.#n(`username`,e)}get password(){return this.#e[4]}set password(e){this.#n(`password`,e)}get host(){return this.#e[5]}set host(e){this.#n(`host`,e)}get hostname(){return this.#e[6]}set hostname(e){this.#n(`hostname`,e)}get port(){return this.#e[7]}set port(e){this.#n(`port`,e)}get pathname(){return this.#e[8]}set pathname(e){this.#n(`pathname`,e)}get search(){return this.#e[9]}set search(e){this.#n(`search`,e)}get searchParams(){if(!this.#t){let e=new URLSearchParams(this.#e[9]);attachParams(e,e=>{this.#e=u(this.#e[0],`search`,e)??this.#e}),this.#t=e}return this.#t}get hash(){return this.#e[10]}set hash(e){this.#n(`hash`,e)}toString(){return this.#e[0]}toJSON(){return this.#e[0]}};idlClass(f,`URL`),defineGlobal(`URL`,f),defineGlobal(`URLSearchParams`,URLSearchParams);var p=`// structuredClone (the HTML Standard's StructuredSerialize and
// StructuredDeserialize in one pass, within one realm).
//
// Not bundled as code: the runtime build imports \`*.lazy.js\` files as text,
// and small.js compiles this one the first time site code calls
// structuredClone. It is one expression, a function returning
// clone(value, transfer); it uses only globals.
(() => {
"use strict";

const fail = (what) => {
  throw new DOMException(\`\${what} could not be cloned\`, "DataCloneError");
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
  if (typeof value === "function") fail(\`The function \${value.name || "(anonymous)"}\`);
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
        if (typeof C === "function" && value instanceof C) fail(\`A \${name}\`);
      }
    }
    out = {};
    deep.push(value, out);
  }
  memory.set(value, out);
  if (deep.length) {
    for (const key of ownEnumerableKeys(value)) out[key] = clone(value[key], memory);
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
`;let m=globalThis,h=m.__host_atob,g=m.__host_btoa;delete m.__host_atob,delete m.__host_btoa;let invalid=e=>new DOMException(e,`InvalidCharacterError`),btoa=e=>{let t=g(String(e));if(t===null)throw invalid(`The string to be encoded contains characters outside of the Latin1 range.`);return t},atob=e=>{let t=h(String(e));if(t===null)throw invalid(`Invalid character: the string to be decoded is not correctly encoded.`);return t},_=eval,v;function structuredClone(e,t=void 0){if(needArgs(arguments.length,1,`structuredClone`),t!=null&&typeof t!=`object`)throw TypeError(`structuredClone: options must be an object`);let n=t&&t.transfer!==void 0?[...t.transfer]:[];return(v??=_(p)())(e,n)}m.structuredClone===void 0&&(m.structuredClone=structuredClone),m.btoa===void 0&&(m.btoa=btoa),m.atob===void 0&&(m.atob=atob),m.queueMicrotask===void 0&&(m.queueMicrotask=e=>void Promise.resolve().then(e));let y=globalThis,b=y.__host_utf8_encode,x=y.__host_utf8_encode_into,S=y.__host_utf8_decode;delete y.__host_utf8_encode,delete y.__host_utf8_encode_into,delete y.__host_utf8_decode;let C=/* @__PURE__ */ new Uint8Array,w=[`unicode-1-1-utf-8`,`unicode11utf8`,`unicode20utf8`,`utf-8`,`utf8`,`x-unicode20utf8`],usv=e=>e.isWellFormed()?e:e.toWellFormed();function dictionary(e){if(e==null)return{};if(typeof e==`object`||typeof e==`function`)return e;throw TypeError(`Could not convert argument to dictionary`)}function bytesOf(e){if(e===void 0)return C;if(e instanceof ArrayBuffer||e instanceof SharedArrayBuffer)return new Uint8Array(e);if(ArrayBuffer.isView(e))return new Uint8Array(e.buffer,e.byteOffset,e.byteLength);throw TypeError(`TextDecoder.decode expects an ArrayBuffer or an ArrayBuffer view`)}function incompleteTail(e){let t=e.length;for(let n=1;n<=3&&n<=t;n++){let r=e[t-n];if(r<128)return 0;if(!(r<192)){if(r<194||r>244||n>=(r>=240?4:r>=224?3:2))return 0;for(let i=1;i<n;i++){let a=e[t-n+i],o=128,s=191;if(i===1&&(r===224?o=160:r===237?s=159:r===240?o=144:r===244&&(s=143)),a<o||a>s)return 0}return n}}return 0}var TextEncoder=class{get encoding(){return`utf-8`}encode(e=``){return b(usv(String(e)))}encodeInto(e,t){if(!(t instanceof Uint8Array))throw TypeError(`TextEncoder.encodeInto: destination must be a Uint8Array`);let[n,r]=x(usv(String(e)),t.length);return t.set(n),{read:r,written:n.length}}},TextDecoder=class{#e;#t;#n=C;#r=!1;#i=!1;constructor(e=`utf-8`,t=void 0){let n=String(e).replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g,``).toLowerCase();if(!w.includes(n))throw RangeError(`Encoding not supported. Only utf-8 is supported`);let r=dictionary(t);this.#e=!!r.fatal,this.#t=!!r.ignoreBOM}get encoding(){return`utf-8`}get fatal(){return this.#e}get ignoreBOM(){return this.#t}decode(e=void 0,t=void 0){let n=bytesOf(e),r=!!dictionary(t).stream;if(this.#i||(this.#n=C,this.#r=!1),this.#i=r,this.#n.length){let e=new Uint8Array(this.#n.length+n.length);e.set(this.#n),e.set(n,this.#n.length),n=e}let i=r?incompleteTail(n):0;this.#n=i?n.slice(n.length-i):C;let a=i?n.subarray(0,n.length-i):n;if(!a.length)return``;let o=S(a,this.#e,!this.#t&&!this.#r);if(this.#r=!0,o===null)throw this.#n=C,this.#i=!1,TypeError(`Decoder error`);return o}};for(let[e,t]of[[TextEncoder,`TextEncoder`],[TextDecoder,`TextDecoder`]])Object.defineProperty(e,"name",{value:t,configurable:!0}),Object.defineProperty(e.prototype,Symbol.toStringTag,{value:t,configurable:!0});y.TextEncoder===void 0&&(y.TextEncoder=TextEncoder),y.TextDecoder===void 0&&(y.TextDecoder=TextDecoder);let T;var Event=class{#e;#t;#n;#r;#i=performance.now();#a=null;#o=null;#s=0;#c=!1;#l=!1;#u=!1;#d=!1;#f=!1;static{T={begin(e,t){e.#f=!0,e.#a=t,e.#o=t,e.#s=2},end(e){return e.#f=!1,e.#o=null,e.#s=0,e.#c=!1,e.#l=!1,!e.#u},dispatching:e=>e.#f,stoppedImmediately:e=>e.#l,setPassive(e,t){e.#d=t}}}constructor(e,t=void 0){needArgs(arguments.length,1,`Event`),this.#e=str(e);let n=t??{};if(typeof n!=`object`&&typeof n!=`function`)throw TypeError(`Event: eventInitDict must be an object`);this.#t=!!n.bubbles,this.#n=!!n.cancelable,this.#r=!!n.composed,Object.defineProperty(this,"isTrusted",{get:E,enumerable:!0})}get type(){return this.#e}get target(){return this.#a}get srcElement(){return this.#a}get currentTarget(){return this.#o}composedPath(){return this.#o===null?[]:[this.#o]}get eventPhase(){return this.#s}stopPropagation(){this.#c=!0}get cancelBubble(){return this.#c}set cancelBubble(e){e&&(this.#c=!0)}stopImmediatePropagation(){this.#c=!0,this.#l=!0}get bubbles(){return this.#t}get cancelable(){return this.#n}get returnValue(){return!this.#u}set returnValue(e){e||this.#p()}preventDefault(){this.#p()}#p(){this.#n&&!this.#d&&(this.#u=!0)}get defaultPrevented(){return this.#u}get composed(){return this.#r}get timeStamp(){return this.#i}initEvent(e,t=!1,n=!1){needArgs(arguments.length,1,`Event.initEvent`),this.#f||(this.#e=str(e),this.#t=!!t,this.#n=!!n,this.#c=!1,this.#l=!1,this.#u=!1,this.#a=null)}};let E=Object.getOwnPropertyDescriptor({get isTrusted(){return!1}},`isTrusted`).get;idlClass(Event,`Event`);for(let[e,t]of Object.entries({NONE:0,CAPTURING_PHASE:1,AT_TARGET:2,BUBBLING_PHASE:3})){let n={value:t,enumerable:!0};Object.defineProperty(Event,e,n),Object.defineProperty(Event.prototype,e,n)}let D={is:()=>!1,onAbort:()=>{}};function useAbortSignals(e){D=e}let flatten=e=>!!(typeof e==`object`&&e?e.capture:e);var EventTarget=class{#e=/* @__PURE__ */ new Map;addEventListener(e,t,n=void 0){if(needArgs(arguments.length,2,`EventTarget.addEventListener`),e=str(e),t==null)return;if(typeof t!=`function`&&typeof t!=`object`)throw TypeError(`EventTarget.addEventListener: the listener must be a function or an object`);let r=!1,i=!1,a=!1,o;if(typeof n==`object`&&n){if(r=!!n.capture,i=!!n.once,a=!!n.passive,o=n.signal,o!==void 0&&!D.is(o))throw TypeError(`EventTarget.addEventListener: signal must be an AbortSignal`)}else r=!!n;if(o&&o.aborted)return;let s=this.#e.get(e);if(s||this.#e.set(e,s=[]),s.some(e=>e.callback===t&&e.capture===r))return;let c={callback:t,capture:r,once:i,passive:a,removed:!1};s.push(c),o&&D.onAbort(o,()=>this.#t(e,c))}removeEventListener(e,t,n=void 0){needArgs(arguments.length,2,`EventTarget.removeEventListener`),e=str(e);let r=flatten(n),i=this.#e.get(e),a=i&&i.find(e=>e.callback===t&&e.capture===r);a&&this.#t(e,a)}#t(e,t){t.removed=!0;let n=this.#e.get(e);if(!n)return;let r=n.indexOf(t);r!==-1&&n.splice(r,1),n.length||this.#e.delete(e)}dispatchEvent(e){if(needArgs(arguments.length,1,`EventTarget.dispatchEvent`),!(e instanceof Event))throw TypeError(`EventTarget.dispatchEvent: the argument must be an Event`);if(T.dispatching(e))throw new DOMException(`The event is already being dispatched`,`InvalidStateError`);T.begin(e,this);let t;try{let t=this.#e.get(e.type);if(t){let n=[...t];for(let t of[!0,!1]){for(let r of n)if(!(r.removed||r.capture!==t)&&(r.once&&this.#t(e.type,r),T.setPassive(e,r.passive),invoke(r.callback,this,e),T.setPassive(e,!1),T.stoppedImmediately(e)))break;if(T.stoppedImmediately(e))break}}}finally{t=T.end(e)}return t}};idlClass(EventTarget,`EventTarget`);function invoke(e,t,n){try{if(typeof e==`function`)e.call(t,n);else{let t=e.handleEvent;if(typeof t!=`function`)throw TypeError(`the listener has no handleEvent method`);t.call(e,n)}}catch(e){console.error(`Uncaught error in event listener:`,e instanceof Error&&e.stack?`${e}\n${e.stack}`:e)}}defineGlobal(`Event`,Event),defineGlobal(`EventTarget`,EventTarget);let O=Symbol(`AbortSignal`),signalAbort,addStep;var k=class AbortSignal extends EventTarget{#e=!1;#t=void 0;#n=[];#r=[];#i=null;#a=null;#o=!1;static{signalAbort=(e,t)=>e.#s(t),addStep=(e,t)=>e.#e?()=>{}:(e.#n.push(t),()=>{let n=e.#n.indexOf(t);n!==-1&&e.#n.splice(n,1)}),useAbortSignals({is:e=>typeof e==`object`&&!!e&&#e in e,onAbort:(e,t)=>addStep(e,t)})}constructor(e=void 0){if(e!==O)throw TypeError(`Illegal constructor`);super()}static abort(e=void 0){let t=new AbortSignal(O);return t.#e=!0,t.#t=e===void 0?new DOMException(`This operation was aborted`,`AbortError`):e,t}static timeout(e){needArgs(arguments.length,1,`AbortSignal.timeout`);let t=Math.trunc(Number(e));if(!Number.isFinite(Number(e))||t<0||t>2**53-1)throw TypeError(`AbortSignal.timeout: milliseconds must be a non-negative integer`);let n=new AbortSignal(O);return setTimeout(()=>n.#s(new DOMException(`The operation timed out`,`TimeoutError`)),t),n}static any(e){needArgs(arguments.length,1,`AbortSignal.any`);let t=[...e];for(let e of t)if(!(typeof e==`object`&&e&&#e in e))throw TypeError(`AbortSignal.any: every item must be an AbortSignal`);let n=new AbortSignal(O),r=t.find(e=>e.#e);if(r)return n.#e=!0,n.#t=r.#t,n;n.#i=[...new Set(t.flatMap(e=>e.#i??[e]))];for(let e of n.#i)e.#r.push(n);return n}get aborted(){return this.#e}get reason(){return this.#t}throwIfAborted(){if(this.#e)throw this.#t}get onabort(){return this.#a}set onabort(e){this.#a=typeof e==`function`||typeof e==`object`&&e?e:null,this.#o||(this.#o=!0,this.addEventListener(`abort`,e=>{let t=this.#a;typeof t==`function`&&t.call(this,e)}))}#s(e){if(this.#e)return;this.#e=!0,this.#t=e===void 0?new DOMException(`This operation was aborted`,`AbortError`):e;let t=this.#r.filter(e=>!e.#e);this.#r=[];for(let e of t)e.#e=!0,e.#t=this.#t;this.#c();for(let e of t)e.#c()}#c(){let e=this.#n;this.#n=[];for(let t of e)t();this.dispatchEvent(new Event(`abort`))}};idlClass(k,`AbortSignal`);var AbortController=class{#e=new k(O);get signal(){return this.#e}abort(e=void 0){signalAbort(this.#e,e)}};idlClass(AbortController,`AbortController`),defineGlobal(`AbortSignal`,k),defineGlobal(`AbortController`,AbortController);var FormData=class{constructor(){this._list=[]}append(e,t){this._list.push([String(e),String(t)])}set(e,t){this.delete(e),this.append(e,t)}get(e){let t=this._list.find(([t])=>t===String(e));return t?t[1]:null}getAll(e){return this._list.filter(([t])=>t===String(e)).map(([,e])=>e)}has(e){return this._list.some(([t])=>t===String(e))}delete(e){this._list=this._list.filter(([t])=>t!==String(e))}forEach(e,t){for(let[n,r]of this._list)e.call(t,r,n,this)}*entries(){for(let[e,t]of this._list)yield[e,t]}*keys(){for(let[e]of this._list)yield e}*values(){for(let[,e]of this._list)yield e}[Symbol.iterator](){return this.entries()}};defineGlobal(`FormData`,FormData);var A=`// Headers, Request, Response and fetch (the Fetch Standard), for server code:
// no CORS, no forbidden header names (a server sets Set-Cookie), and bodies
// are whole byte arrays rather than streams (\`body\` is null).
//
// Not bundled as code: the runtime build imports \`*.lazy.js\` files as text,
// and fetch.js compiles this one the first time site code touches fetch,
// Headers, Request or Response. It is one expression, a function of the
// runtime internals it needs, returning the classes, fetch and the driver's
// helpers.
((runtime) => {
"use strict";

const { AbortController, AbortSignal, addStep, FormData, idlClass, needArgs, str, usv } = runtime;

const isObject = (v) => v !== null && (typeof v === "object" || typeof v === "function");

// --- Headers ---------------------------------------------------------------------

const TOKEN = /^[!#$%&'*+\\-.^_\`|~0-9A-Za-z]+$/;
const HTTP_WS = /^[\\t\\n\\r ]+|[\\t\\n\\r ]+$/g;

// WebIDL ByteString, then the Fetch Standard's header name and value checks.
function headerName(name) {
  const n = str(name);
  if (!TOKEN.test(n)) throw new TypeError(\`Invalid header name: "\${n}"\`);
  return n.toLowerCase();
}
function headerValue(value) {
  const v = str(value).replace(HTTP_WS, "");
  // eslint-disable-next-line no-control-regex
  if (/[\\0\\r\\n]|[^\\u0000-ÿ]/.test(v)) throw new TypeError(\`Invalid header value: "\${v}"\`);
  return v;
}

let setGuard; // (headers, "none" | "immutable")
let headersGuard; // (headers) -> its guard
let headersFrom; // ([[name, value]], guard) -> Headers, unchecked: for lists the host built

class Headers {
  #map = new Map(); // lowercase name -> its values, in the order they were added
  #guard = "none";
  #version = 0; // bumped on every change, for live iterators

  static {
    setGuard = (h, guard) => {
      h.#guard = guard;
    };
    headersGuard = (h) => h.#guard;
    headersFrom = (list, guard) => {
      const h = new Headers();
      for (const [k, v] of list) {
        const n = k.toLowerCase();
        const values = h.#map.get(n);
        if (values) values.push(v);
        else h.#map.set(n, [v]);
      }
      h.#guard = guard;
      return h;
    };
  }

  constructor(init = undefined) {
    if (init === undefined) return;
    if (!isObject(init)) throw new TypeError("Headers: init must be an object or a sequence of pairs");
    if (#map in init) {
      for (const [k, values] of init.#map) this.#map.set(k, [...values]);
      return;
    }
    const iter = init[Symbol.iterator];
    if (iter !== undefined && iter !== null) {
      if (typeof iter !== "function") throw new TypeError("Headers: init is not iterable");
      for (const pair of init) {
        if (!isObject(pair)) throw new TypeError("Headers: each header must be a [name, value] pair");
        const items = [...pair];
        if (items.length !== 2) throw new TypeError("Headers: each header must be a [name, value] pair");
        this.append(items[0], items[1]);
      }
    } else {
      for (const key of Reflect.ownKeys(init)) {
        const d = Reflect.getOwnPropertyDescriptor(init, key);
        if (d && d.enumerable) this.append(key, init[key]);
      }
    }
  }

  #mutable() {
    if (this.#guard === "immutable") throw new TypeError("Headers are immutable");
    this.#version++;
  }

  append(name, value) {
    needArgs(arguments.length, 2, "Headers.append");
    const n = headerName(name);
    const v = headerValue(value);
    this.#mutable();
    const values = this.#map.get(n);
    if (values) values.push(v);
    else this.#map.set(n, [v]);
  }

  delete(name) {
    needArgs(arguments.length, 1, "Headers.delete");
    const n = headerName(name);
    this.#mutable();
    this.#map.delete(n);
  }

  get(name) {
    needArgs(arguments.length, 1, "Headers.get");
    const values = this.#map.get(headerName(name));
    return values ? values.join(", ") : null;
  }

  getSetCookie() {
    const values = this.#map.get("set-cookie");
    return values ? [...values] : [];
  }

  has(name) {
    needArgs(arguments.length, 1, "Headers.has");
    return this.#map.has(headerName(name));
  }

  set(name, value) {
    needArgs(arguments.length, 2, "Headers.set");
    const n = headerName(name);
    const v = headerValue(value);
    this.#mutable();
    this.#map.set(n, [v]);
  }

  // "sort and combine": by name, values of one name joined with ", ", except
  // Set-Cookie, whose values stay separate.
  #sorted() {
    const out = [];
    for (const n of [...this.#map.keys()].sort()) {
      const values = this.#map.get(n);
      if (n === "set-cookie") for (const v of values) out.push([n, v]);
      else out.push([n, values.join(", ")]);
    }
    return out;
  }

  forEach(callback, thisArg = undefined) {
    if (typeof callback !== "function") throw new TypeError("Headers.forEach: callback is not a function");
    for (const [k, v] of this.entries()) callback.call(thisArg, v, k, this);
  }

  // Live, like the standard's iterators: a change made while iterating is seen.
  *entries() {
    let version = this.#version;
    let pairs = this.#sorted();
    for (let i = 0; i < pairs.length; i++) {
      yield pairs[i];
      if (version !== this.#version) {
        version = this.#version;
        pairs = this.#sorted();
      }
    }
  }

  *keys() {
    for (const [k] of this.entries()) yield k;
  }

  *values() {
    for (const [, v] of this.entries()) yield v;
  }
}
idlClass(Headers, "Headers");
Object.defineProperty(Headers.prototype, Symbol.iterator, { value: Headers.prototype.entries, writable: true, configurable: true });

const immutableHeaders = (list = []) => headersFrom(list, "immutable");

// --- Bodies --------------------------------------------------------------------

const encoder = new TextEncoder();
const decoder = new TextDecoder();

// "extract a body": { body: { text?, bytes? }, type } from a BodyInit. \`text\`
// is kept for string bodies so text() needn't encode and decode them.
function extractBody(init) {
  if (init instanceof FormData) {
    throw new TypeError("FormData bodies aren't supported in server code; send a string, URLSearchParams or bytes");
  }
  if (init instanceof URLSearchParams) {
    return { body: { text: init.toString() }, type: "application/x-www-form-urlencoded;charset=UTF-8" };
  }
  if (init instanceof ArrayBuffer || init instanceof SharedArrayBuffer) return { body: { bytes: new Uint8Array(init.slice(0)) }, type: null };
  if (ArrayBuffer.isView(init)) {
    return { body: { bytes: new Uint8Array(init.buffer.slice(init.byteOffset, init.byteOffset + init.byteLength)) }, type: null };
  }
  return { body: { text: usv(init) }, type: "text/plain;charset=UTF-8" };
}

const bodyBytes = (b) => b.bytes ?? (b.bytes = encoder.encode(b.text));

// Both classes keep their body in their internal record: \`body\` (null or
// { text?, bytes? }) and \`used\`. Consuming a body hands its bytes over; a
// clone copies them first.
let recordOf; // (Request | Response) -> its record, or a TypeError

function takeBody(r) {
  if (r.used) throw new TypeError("Body has already been consumed");
  const b = r.body;
  if (b !== null) r.used = true;
  return b;
}

function copyBody(r) {
  if (r.used) throw new TypeError("Can't clone a body that has already been consumed");
  const b = r.body;
  return b === null ? null : { text: b.text, bytes: b.bytes && new Uint8Array(b.bytes) };
}

// The Body mixin's members, installed on both prototypes.
const BodyMixin = {
  get body() {
    recordOf(this);
    return null;
  },
  get bodyUsed() {
    return recordOf(this).used;
  },
  async arrayBuffer() {
    const b = takeBody(recordOf(this));
    if (b === null) return new ArrayBuffer(0);
    const bytes = bodyBytes(b);
    return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength ? bytes.buffer : bytes.slice().buffer;
  },
  async bytes() {
    return new Uint8Array(await BodyMixin.arrayBuffer.call(this));
  },
  async text() {
    const b = takeBody(recordOf(this));
    if (b === null) return "";
    if (b.text !== undefined) return b.text.charCodeAt(0) === 0xfeff ? b.text.slice(1) : b.text;
    return decoder.decode(b.bytes);
  },
  async json() {
    return JSON.parse(await BodyMixin.text.call(this));
  },
  async blob() {
    recordOf(this);
    throw new TypeError("Blob isn't supported in server code; use arrayBuffer() or text()");
  },
  async formData() {
    recordOf(this);
    throw new TypeError("FormData bodies aren't supported in server code; use text() and URLSearchParams");
  },
};
const mixInBody = (C) => Object.defineProperties(C.prototype, Object.getOwnPropertyDescriptors(BodyMixin));

// Builds a Request or Response from a record, past the constructor's checks.
const INTERNAL = Symbol("internal");

// --- Request -------------------------------------------------------------------

const METHODS = ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"];
const FORBIDDEN_METHODS = ["CONNECT", "TRACE", "TRACK"];
const ENUMS = {
  redirect: ["follow", "error", "manual"],
  mode: ["same-origin", "no-cors", "cors", "navigate"],
  credentials: ["omit", "same-origin", "include"],
  cache: ["default", "no-store", "reload", "no-cache", "force-cache", "only-if-cached"],
  referrerPolicy: ["", "no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin", "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url"],
};

let requestRecord;
let responseRecord;
recordOf = (o) => {
  const r = requestRecord(o) ?? responseRecord(o);
  if (!r) throw new TypeError("Illegal invocation");
  return r;
};

class Request {
  #r;

  static {
    requestRecord = (o) => (isObject(o) && #r in o ? o.#r : undefined);
  }

  constructor(input, init = undefined) {
    if (input === INTERNAL) {
      this.#r = init;
      return;
    }
    needArgs(arguments.length, 1, "Request");
    if (init !== undefined && init !== null && !isObject(init)) throw new TypeError("Request: init must be an object");
    init = init ?? {};
    const from = requestRecord(input) ?? null;
    let url;
    if (from) {
      url = from.url;
    } else {
      const parsed = URL.parse(usv(input));
      if (parsed === null) throw new TypeError(\`Request: invalid URL "\${usv(input)}"\`);
      if (parsed.username || parsed.password) throw new TypeError("Request: the URL can't include credentials");
      url = parsed.href;
    }
    let method = from ? from.method : "GET";
    if (init.method !== undefined) {
      method = str(init.method);
      if (!TOKEN.test(method)) throw new TypeError(\`Request: invalid method "\${method}"\`);
      const upper = method.toUpperCase();
      if (FORBIDDEN_METHODS.includes(upper)) throw new TypeError(\`Request: method \${upper} is forbidden\`);
      if (METHODS.includes(upper)) method = upper;
    }
    let signalSource = from ? from.signalSource : null;
    if (init.signal !== undefined) {
      if (init.signal !== null && !(init.signal instanceof AbortSignal)) throw new TypeError("Request: signal must be an AbortSignal");
      signalSource = init.signal;
    }
    const r = {
      url,
      method,
      headers: new Headers(init.headers !== undefined ? init.headers : from ? from.headers : undefined),
      // The request's own signal, made when first read; it follows signalSource.
      signalSource,
      signal: null,
      referrer: init.referrer !== undefined ? usv(init.referrer) : from ? from.referrer : "about:client",
      integrity: init.integrity !== undefined ? str(init.integrity) : from ? from.integrity : "",
      keepalive: init.keepalive !== undefined ? Boolean(init.keepalive) : from ? from.keepalive : false,
      body: null,
      used: false,
    };
    for (const [key, allowed] of Object.entries(ENUMS)) {
      const fallback = key === "redirect" ? "follow" : key === "mode" ? "cors" : key === "credentials" ? "same-origin" : key === "cache" ? "default" : "";
      if (init[key] === undefined) {
        r[key] = from ? from[key] : fallback;
      } else {
        const v = str(init[key]);
        if (!allowed.includes(v)) throw new TypeError(\`Request: \${key} must be one of \${allowed.map((a) => \`"\${a}"\`).join(", ")}\`);
        r[key] = v;
      }
    }
    if (init.body !== undefined && init.body !== null) {
      const { body, type } = extractBody(init.body);
      r.body = body;
      if (type && !r.headers.has("content-type")) r.headers.append("content-type", type);
    } else if (from && init.body === undefined && from.body !== null) {
      r.body = takeBody(from);
    }
    if (r.body !== null && (method === "GET" || method === "HEAD")) throw new TypeError(\`Request: a \${method} request can't have a body\`);
    this.#r = r;
  }

  get method() {
    return this.#r.method;
  }
  get url() {
    return this.#r.url;
  }
  get headers() {
    return this.#r.headers;
  }
  get destination() {
    return "";
  }
  get referrer() {
    return this.#r.referrer;
  }
  get referrerPolicy() {
    return this.#r.referrerPolicy;
  }
  get mode() {
    return this.#r.mode;
  }
  get credentials() {
    return this.#r.credentials;
  }
  get cache() {
    return this.#r.cache;
  }
  get redirect() {
    return this.#r.redirect;
  }
  get integrity() {
    return this.#r.integrity;
  }
  get keepalive() {
    return this.#r.keepalive;
  }
  get isReloadNavigation() {
    return false;
  }
  get isHistoryNavigation() {
    return false;
  }
  get signal() {
    const r = this.#r;
    return (r.signal ??= r.signalSource === null ? new AbortController().signal : AbortSignal.any([r.signalSource]));
  }
  get duplex() {
    return "half";
  }

  clone() {
    const r = this.#r;
    const body = copyBody(r);
    return new Request(INTERNAL, { ...r, headers: new Headers(r.headers), signal: null, body, used: false });
  }
}
mixInBody(Request);
idlClass(Request, "Request");

// --- Response ------------------------------------------------------------------

const NULL_BODY_STATUSES = [101, 103, 204, 205, 304];
const REDIRECT_STATUSES = [301, 302, 303, 307, 308];
const REASON_PHRASE = /^[\\t\\x20-\\x7e\\x80-\\xff]*$/;

function responseInit(init) {
  if (init !== undefined && init !== null && !isObject(init)) throw new TypeError("Response: init must be an object");
  init = init ?? {};
  const status = init.status === undefined ? 200 : Number(init.status);
  if (!Number.isInteger(status) || status < 200 || status > 599) throw new RangeError(\`Response: status must be an integer from 200 to 599, not \${init.status}\`);
  const statusText = init.statusText === undefined ? "" : str(init.statusText);
  if (!REASON_PHRASE.test(statusText)) throw new TypeError("Response: invalid statusText");
  return { type: "default", url: "", redirected: false, status, statusText, headers: new Headers(init.headers), body: null, used: false };
}

class Response {
  #r;

  static {
    responseRecord = (o) => (isObject(o) && #r in o ? o.#r : undefined);
  }

  constructor(body = null, init = undefined) {
    if (body === INTERNAL) {
      this.#r = init;
      return;
    }
    const r = responseInit(init);
    if (body !== null && body !== undefined) {
      if (NULL_BODY_STATUSES.includes(r.status)) throw new TypeError(\`Response: a \${r.status} response can't have a body\`);
      const extracted = extractBody(body);
      r.body = extracted.body;
      if (extracted.type && !r.headers.has("content-type")) r.headers.append("content-type", extracted.type);
    }
    this.#r = r;
  }

  static error() {
    return new Response(INTERNAL, { type: "error", url: "", redirected: false, status: 0, statusText: "", headers: immutableHeaders(), body: null, used: false });
  }

  static redirect(url, status = 302) {
    needArgs(arguments.length, 1, "Response.redirect");
    const parsed = URL.parse(usv(url));
    if (parsed === null) throw new TypeError(\`Response.redirect: invalid URL "\${usv(url)}"\`);
    const s = Number(status);
    if (!REDIRECT_STATUSES.includes(s)) throw new RangeError(\`Response.redirect: \${status} is not a redirect status\`);
    const headers = immutableHeaders([["location", parsed.href]]);
    return new Response(INTERNAL, { type: "default", url: "", redirected: false, status: s, statusText: "", headers, body: null, used: false });
  }

  static json(data, init = undefined) {
    needArgs(arguments.length, 1, "Response.json");
    const text = JSON.stringify(data);
    if (text === undefined) throw new TypeError("Response.json: the data can't be serialised as JSON");
    const r = responseInit(init);
    if (NULL_BODY_STATUSES.includes(r.status)) throw new TypeError(\`Response.json: a \${r.status} response can't have a body\`);
    r.body = { text };
    if (!r.headers.has("content-type")) r.headers.append("content-type", "application/json");
    return new Response(INTERNAL, r);
  }

  get type() {
    return this.#r.type;
  }
  get url() {
    return this.#r.url;
  }
  get redirected() {
    return this.#r.redirected;
  }
  get status() {
    return this.#r.status;
  }
  get ok() {
    return this.#r.status >= 200 && this.#r.status <= 299;
  }
  get statusText() {
    return this.#r.statusText;
  }
  get headers() {
    return this.#r.headers;
  }

  clone() {
    const r = this.#r;
    const body = copyBody(r);
    const headers = new Headers(r.headers);
    setGuard(headers, headersGuard(r.headers));
    return new Response(INTERNAL, { ...r, headers, body, used: false });
  }
}
mixInBody(Response);
idlClass(Response, "Response");

// --- fetch ---------------------------------------------------------------------

async function fetch(input, init = undefined) {
  const req = new Request(input, init);
  const r = requestRecord(req);
  const signal = r.signalSource;
  if (signal && signal.aborted) throw signal.reason;
  const body = takeBody(r);
  const request = {
    url: r.url,
    method: r.method,
    headers: [...r.headers],
    body: body === null ? null : bodyBytes(body),
    redirect: r.redirect,
  };

  // An abort settles the caller's promise now; the host request still runs to
  // completion in the background and its result is dropped.
  const raw = await new Promise((resolve, reject) => {
    const stop = signal ? addStep(signal, () => reject(signal.reason)) : () => {};
    __host_fetch(request).then(
      (v) => {
        stop();
        resolve(v);
      },
      (e) => {
        stop();
        reject(new TypeError(\`fetch failed: \${e.message}\`));
      },
    );
  });

  return new Response(INTERNAL, {
    type: "basic",
    url: raw.url,
    redirected: Boolean(raw.redirected),
    status: raw.status,
    statusText: raw.statusText,
    headers: immutableHeaders(raw.headers),
    body: raw.body === null || NULL_BODY_STATUSES.includes(raw.status) ? null : { bytes: raw.body },
    used: false,
  });
}

// For the per-call driver: what a returned Response or Headers becomes.
const reply = {
  // A Response's status, header pairs and exact body bytes (undefined for
  // no body); undefined for anything else.
  response: (value) => {
    const r = responseRecord(value);
    if (!r) return undefined;
    return (async () => ({ status: r.status, headers: [...r.headers], bytes: r.body === null ? undefined : new Uint8Array(await value.arrayBuffer()) }))();
  },
  // A Headers' pairs (so every Set-Cookie survives); anything else as it is.
  headers: (value) => (value instanceof Headers ? [...value] : value),
};

return { fetch, Headers, Request, Response, reply };
})
`;let j=eval,M,load=()=>M??=j(A)({AbortController,AbortSignal:k,addStep,FormData,idlClass,needArgs,str,usv:usv$1});for(let e of[`fetch`,`Headers`,`Request`,`Response`])Object.defineProperty(globalThis,e,{get(){let t=load()[e];return defineGlobal(e,t),t},set(t){defineGlobal(e,t)},configurable:!0,enumerable:!1});defineGlobal(`__reply`,Object.freeze({response:e=>M?M.reply.response(e):void 0,headers:e=>M?M.reply.headers(e):e}))})();