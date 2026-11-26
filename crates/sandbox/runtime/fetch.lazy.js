// Headers, Request, Response and fetch (the Fetch Standard), for server code:
// no CORS, no forbidden header names (a server sets Set-Cookie), and bodies
// are whole byte arrays rather than streams (`body` is null).
//
// Not bundled as code: the runtime build imports `*.lazy.js` files as text,
// and fetch.js compiles this one the first time site code touches fetch,
// Headers, Request or Response. It is one expression, a function of the
// runtime internals it needs, returning the classes, fetch and the driver's
// helpers.
((runtime) => {
"use strict";

const { AbortController, AbortSignal, addStep, FormData, idlClass, needArgs, str, usv } = runtime;

const isObject = (v) => v !== null && (typeof v === "object" || typeof v === "function");

// --- Headers ---------------------------------------------------------------------

const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
const HTTP_WS = /^[\t\n\r ]+|[\t\n\r ]+$/g;

// WebIDL ByteString, then the Fetch Standard's header name and value checks.
function headerName(name) {
  const n = str(name);
  if (!TOKEN.test(n)) throw new TypeError(`Invalid header name: "${n}"`);
  return n.toLowerCase();
}
function headerValue(value) {
  const v = str(value).replace(HTTP_WS, "");
  // eslint-disable-next-line no-control-regex
  if (/[\0\r\n]|[^\u0000-ÿ]/.test(v)) throw new TypeError(`Invalid header value: "${v}"`);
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

// "extract a body": { body: { text?, bytes? }, type } from a BodyInit. `text`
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

// Both classes keep their body in their internal record: `body` (null or
// { text?, bytes? }) and `used`. Consuming a body hands its bytes over; a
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
      if (parsed === null) throw new TypeError(`Request: invalid URL "${usv(input)}"`);
      if (parsed.username || parsed.password) throw new TypeError("Request: the URL can't include credentials");
      url = parsed.href;
    }
    let method = from ? from.method : "GET";
    if (init.method !== undefined) {
      method = str(init.method);
      if (!TOKEN.test(method)) throw new TypeError(`Request: invalid method "${method}"`);
      const upper = method.toUpperCase();
      if (FORBIDDEN_METHODS.includes(upper)) throw new TypeError(`Request: method ${upper} is forbidden`);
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
        if (!allowed.includes(v)) throw new TypeError(`Request: ${key} must be one of ${allowed.map((a) => `"${a}"`).join(", ")}`);
        r[key] = v;
      }
    }
    // A Request used as init: in a browser its `body` is a stream the new
    // request takes over. Here `body` reads as null (no streams), so its
    // record's body is taken directly.
    const initFrom = requestRecord(init) ?? null;
    const hasInitBody = initFrom ? initFrom.body !== null : init.body !== undefined && init.body !== null;
    const inputBody = from ? from.body : null;
    if ((hasInitBody || inputBody !== null) && (method === "GET" || method === "HEAD")) {
      throw new TypeError(`Request: a ${method} request can't have a body`);
    }
    if (initFrom && hasInitBody) {
      r.body = takeBody(initFrom);
    } else if (hasInitBody) {
      const { body, type } = extractBody(init.body);
      r.body = body;
      if (type && !r.headers.has("content-type")) r.headers.append("content-type", type);
    } else if (inputBody !== null) {
      // Last, so a constructor that throws leaves the input usable.
      r.body = takeBody(from);
    }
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
const REASON_PHRASE = /^[\t\x20-\x7e\x80-\xff]*$/;

function responseInit(init) {
  if (init !== undefined && init !== null && !isObject(init)) throw new TypeError("Response: init must be an object");
  init = init ?? {};
  const status = init.status === undefined ? 200 : Number(init.status);
  if (!Number.isInteger(status) || status < 200 || status > 599) throw new RangeError(`Response: status must be an integer from 200 to 599, not ${init.status}`);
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
      if (NULL_BODY_STATUSES.includes(r.status)) throw new TypeError(`Response: a ${r.status} response can't have a body`);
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
    if (parsed === null) throw new TypeError(`Response.redirect: invalid URL "${usv(url)}"`);
    const s = Number(status);
    if (!REDIRECT_STATUSES.includes(s)) throw new RangeError(`Response.redirect: ${status} is not a redirect status`);
    const headers = immutableHeaders([["location", parsed.href]]);
    return new Response(INTERNAL, { type: "default", url: "", redirected: false, status: s, statusText: "", headers, body: null, used: false });
  }

  static json(data, init = undefined) {
    needArgs(arguments.length, 1, "Response.json");
    const text = JSON.stringify(data);
    if (text === undefined) throw new TypeError("Response.json: the data can't be serialised as JSON");
    const r = responseInit(init);
    if (NULL_BODY_STATUSES.includes(r.status)) throw new TypeError(`Response.json: a ${r.status} response can't have a body`);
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

// A data: URL, answered here without the host (the Fetch standard's "data:
// URL processor"). `url` is already serialised by the URL parser, so it is
// ASCII. The MIME type is used as written once trimmed; one that isn't
// type/subtype becomes text/plain;charset=US-ASCII.
const ASCII_WS = /^[\t\n\f\r ]+|[\t\n\f\r ]+$/g;
const BASE64_SUFFIX = /;\x20*base64$/i;
const MIME = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+\/[!#$%&'*+.^_`|~0-9A-Za-z-]+[\t\n\r ]*(;.*)?$/s;

function percentDecode(s) {
  const out = new Uint8Array(s.length);
  let n = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c === 0x25 && /^[0-9A-Fa-f]{2}$/.test(s.slice(i + 1, i + 3))) {
      out[n++] = parseInt(s.slice(i + 1, i + 3), 16);
      i += 2;
    } else {
      out[n++] = c;
    }
  }
  return out.subarray(0, n);
}

// The Infra standard's forgiving-base64 decode; null on failure.
function forgivingBase64(s) {
  s = s.replace(/[\t\n\f\r ]/g, "");
  if (s.length % 4 === 0) s = s.replace(/={1,2}$/, "");
  if (s.length % 4 === 1 || !/^[A-Za-z0-9+/]*$/.test(s)) return null;
  return Uint8Array.fromBase64(s, { lastChunkHandling: "loose" });
}

function dataResponse(url) {
  const hash = url.indexOf("#");
  const input = url.slice("data:".length, hash === -1 ? undefined : hash);
  const comma = input.indexOf(",");
  if (comma === -1) throw new TypeError("fetch failed: invalid data: URL (no comma)");
  let mime = input.slice(0, comma).replace(ASCII_WS, "");
  let bytes = percentDecode(input.slice(comma + 1));
  if (BASE64_SUFFIX.test(mime)) {
    let latin1 = "";
    for (let i = 0; i < bytes.length; i += 8192) latin1 += String.fromCharCode(...bytes.subarray(i, i + 8192));
    bytes = forgivingBase64(latin1);
    if (bytes === null) throw new TypeError("fetch failed: invalid base64 in data: URL");
    mime = mime.replace(BASE64_SUFFIX, "");
  }
  if (mime.startsWith(";")) mime = `text/plain${mime}`;
  if (!MIME.test(mime)) mime = "text/plain;charset=US-ASCII";
  return new Response(INTERNAL, {
    type: "basic",
    url,
    redirected: false,
    status: 200,
    statusText: "OK",
    headers: immutableHeaders([["content-type", mime]]),
    body: { bytes },
    used: false,
  });
}

async function fetch(input, init = undefined) {
  const req = new Request(input, init);
  const r = requestRecord(req);
  const signal = r.signalSource;
  if (signal && signal.aborted) throw signal.reason;
  const body = takeBody(r);
  if (r.url.startsWith("data:")) return dataResponse(r.url);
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
        reject(new TypeError(`fetch failed: ${e.message}`));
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
