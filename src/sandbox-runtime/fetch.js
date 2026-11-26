// Headers / Request / Response from whatwg-fetch, plus a `fetch` that sends the
// request to the host (sandbox.ts's hostFetch, which applies the SSRF guard)
// instead of whatwg-fetch's XMLHttpRequest one.
import { Headers, Request, Response } from "whatwg-fetch";
import { bytesToB64, b64ToBytes } from "./host-bridges.js";

// --- Small fixes on top of whatwg-fetch -----------------------------------------
// It targets browsers with Blob/FileReader, which the sandbox doesn't have.

for (const proto of [Request.prototype, Response.prototype]) {
  const { text, arrayBuffer } = proto;
  // Byte bodies: decode as UTF-8 (upstream reads them as Latin-1).
  proto.text = function () {
    if (this._bodyArrayBuffer) return arrayBuffer.call(this).then((buf) => new TextDecoder().decode(buf));
    return text.call(this);
  };
  // String bodies: encode as UTF-8 (upstream needs Blob support for this).
  proto.arrayBuffer = function () {
    if (this._bodyArrayBuffer || this._bodyFormData) return arrayBuffer.call(this);
    return text.call(this).then((s) => {
      const bytes = new TextEncoder().encode(s);
      return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    });
  };
  proto.bytes = function () {
    return this.arrayBuffer().then((buf) => new Uint8Array(buf));
  };
  proto.blob = () => Promise.reject(new TypeError("Blob isn't supported in server code; use arrayBuffer() or text()"));
}

// Set-Cookie can't be comma-joined: keep each value, as the Fetch standard
// does. `get` still returns the joined text; `getSetCookie` and iteration
// (forEach, entries, spreading, copying into another Headers) give each value
// separately.
{
  const proto = Headers.prototype;
  const { append, set } = proto;
  const del = proto.delete;
  const isSetCookie = (name) => String(name).toLowerCase() === "set-cookie";
  proto.append = function (name, value) {
    append.call(this, name, value);
    if (isSetCookie(name)) (this._setCookie || (this._setCookie = [])).push(String(value));
  };
  proto.set = function (name, value) {
    set.call(this, name, value);
    if (isSetCookie(name)) this._setCookie = [String(value)];
  };
  proto.delete = function (name) {
    del.call(this, name);
    if (isSetCookie(name)) this._setCookie = [];
  };
  proto.getSetCookie = function () {
    return this._setCookie ? [...this._setCookie] : [];
  };
  proto.forEach = function (callback, thisArg) {
    for (const name of Object.keys(this.map)) {
      if (name === "set-cookie" && this._setCookie) {
        for (const v of this._setCookie) callback.call(thisArg, v, name, this);
      } else {
        callback.call(thisArg, this.map[name], name, this);
      }
    }
  };
}

Object.defineProperty(Response.prototype, "body", { get: () => null, configurable: true }); // no streams here

// --- fetch -----------------------------------------------------------------------

async function fetch(input, init = {}) {
  const req = new Request(input, init);
  const signal = req.signal;
  if (signal && signal.aborted) throw signal.reason;
  if (req._bodyFormData) {
    throw new TypeError("FormData bodies aren't supported in server code; send a string, URLSearchParams or bytes");
  }

  const payload = {
    url: req.url,
    method: req.method,
    headers: [...req.headers],
    redirect: init.redirect || (input && input.redirect) || "follow",
  };
  if (req._bodyInit != null) {
    if (req._bodyArrayBuffer) payload.bodyB64 = bytesToB64(new Uint8Array(await req.arrayBuffer()));
    else payload.body = req._bodyText;
  }

  // An abort settles the caller's promise now; the host request still runs to
  // completion in the background and its result is dropped.
  const pending = __host_fetch(JSON.stringify(payload)).then((j) => JSON.parse(j));
  const raw = await new Promise((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    if (signal) signal.addEventListener("abort", onAbort);
    pending.then(
      (v) => (signal && signal.removeEventListener("abort", onAbort), resolve(v)),
      (e) => (signal && signal.removeEventListener("abort", onAbort), reject(e)),
    );
  });
  if (raw.error) throw new TypeError(`fetch failed: ${raw.error}`);

  const body = raw.bodyB64 !== undefined ? b64ToBytes(raw.bodyB64) : raw.body;
  const inRange = raw.status >= 200 && raw.status <= 599;
  const res = new Response(body, { status: inRange ? raw.status : 200, statusText: raw.statusText, headers: raw.headers, url: raw.url });
  if (!inRange) {
    res.status = raw.status;
    res.ok = false;
  }
  // whatwg-fetch adds a text/plain content-type for string bodies; keep the server's.
  if (!raw.headers.some(([k]) => k === "content-type")) res.headers.delete("content-type");
  res.redirected = !!raw.redirected;
  res.type = "basic";
  return res;
}

globalThis.fetch = fetch;
globalThis.Headers = Headers;
globalThis.Request = Request;
globalThis.Response = Response;
