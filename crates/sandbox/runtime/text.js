// TextEncoder / TextDecoder for the Rust sandbox, bundled in place of
// src/sandbox-runtime/text.js (see tools/build-runtime.ts).
//
// The Bun sandbox's polyfill (text-encoding-utf-8) is O(n²) in QuickJS: 256 KB
// took seconds and 2 MB ran out of heap. Here the classes are thin wrappers and
// the UTF-8 work is native (src/text.rs): strings go to the host as-is (made
// well-formed first, as the standard's USVString conversion does), bytes go as
// base64 from the engine's native Uint8Array.prototype.toBase64.
//
// Kept from the polyfill (both servers agree): the fatal error is
// TypeError("Decoder error"); option bags that aren't objects throw
// TypeError("Could not convert argument to dictionary"). Otherwise this
// follows the Encoding Standard: every UTF-8 label, RangeError for others,
// encodeInto, getters on the prototype.

const g = globalThis;
const nativeEncode = g.__host_utf8_encode;
const nativeEncodeInto = g.__host_utf8_encode_into;
const nativeDecode = g.__host_utf8_decode;
// Internal to the runtime: site code never sees them.
delete g.__host_utf8_encode;
delete g.__host_utf8_encode_into;
delete g.__host_utf8_decode;

const EMPTY = new Uint8Array(0);
const LABELS = ["unicode-1-1-utf-8", "unicode11utf8", "unicode20utf8", "utf-8", "utf8", "x-unicode20utf8"];

const usv = (s) => (s.isWellFormed() ? s : s.toWellFormed());

function dictionary(o) {
  if (o === undefined || o === null) return {};
  if (typeof o === "object" || typeof o === "function") return o;
  throw new TypeError("Could not convert argument to dictionary");
}

function bytesOf(input) {
  if (input === undefined) return EMPTY;
  if (input instanceof ArrayBuffer || input instanceof SharedArrayBuffer) return new Uint8Array(input);
  if (ArrayBuffer.isView(input)) return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  throw new TypeError("TextDecoder.decode expects an ArrayBuffer or an ArrayBuffer view");
}

// How many bytes at the end of `b` are the start of a UTF-8 sequence that more
// input could still complete (0-3). Streaming decode holds those back.
function incompleteTail(b) {
  const n = b.length;
  for (let k = 1; k <= 3 && k <= n; k++) {
    const lead = b[n - k];
    if (lead < 0x80) return 0;
    if (lead < 0xc0) continue; // continuation byte: look further back
    if (lead < 0xc2 || lead > 0xf4) return 0;
    const need = lead >= 0xf0 ? 4 : lead >= 0xe0 ? 3 : 2;
    if (k >= need) return 0;
    for (let i = 1; i < k; i++) {
      const c = b[n - k + i];
      let lo = 0x80;
      let hi = 0xbf;
      if (i === 1) {
        if (lead === 0xe0) lo = 0xa0;
        else if (lead === 0xed) hi = 0x9f;
        else if (lead === 0xf0) lo = 0x90;
        else if (lead === 0xf4) hi = 0x8f;
      }
      if (c < lo || c > hi) return 0;
    }
    return k;
  }
  return 0;
}

class TextEncoder {
  get encoding() {
    return "utf-8";
  }

  encode(input = "") {
    return nativeEncode(usv(String(input)));
  }

  encodeInto(source, destination) {
    if (!(destination instanceof Uint8Array)) throw new TypeError("TextEncoder.encodeInto: destination must be a Uint8Array");
    const [bytes, read] = nativeEncodeInto(usv(String(source)), destination.length);
    destination.set(bytes);
    return { read, written: bytes.length };
  }
}

class TextDecoder {
  #fatal;
  #ignoreBOM;
  #pending = EMPTY; // an incomplete sequence held back by a streaming decode
  #bomSeen = false;
  #streaming = false;

  constructor(label = "utf-8", options = undefined) {
    const name = String(label).replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "").toLowerCase();
    if (!LABELS.includes(name)) throw new RangeError("Encoding not supported. Only utf-8 is supported");
    const opts = dictionary(options);
    this.#fatal = Boolean(opts.fatal);
    this.#ignoreBOM = Boolean(opts.ignoreBOM);
  }

  get encoding() {
    return "utf-8";
  }

  get fatal() {
    return this.#fatal;
  }

  get ignoreBOM() {
    return this.#ignoreBOM;
  }

  decode(input = undefined, options = undefined) {
    let bytes = bytesOf(input);
    const stream = Boolean(dictionary(options).stream);
    if (!this.#streaming) {
      this.#pending = EMPTY;
      this.#bomSeen = false;
    }
    this.#streaming = stream;
    if (this.#pending.length) {
      const joined = new Uint8Array(this.#pending.length + bytes.length);
      joined.set(this.#pending);
      joined.set(bytes, this.#pending.length);
      bytes = joined;
    }
    const tail = stream ? incompleteTail(bytes) : 0;
    this.#pending = tail ? bytes.slice(bytes.length - tail) : EMPTY;
    const body = tail ? bytes.subarray(0, bytes.length - tail) : bytes;
    if (!body.length) return "";
    const out = nativeDecode(body.toBase64(), this.#fatal, !this.#ignoreBOM && !this.#bomSeen);
    this.#bomSeen = true;
    if (out === null) {
      this.#pending = EMPTY;
      this.#streaming = false;
      throw new TypeError("Decoder error");
    }
    return out;
  }
}

// (The bundler renames the classes, which shadow the globals they become.)
for (const [C, name] of [[TextEncoder, "TextEncoder"], [TextDecoder, "TextDecoder"]]) {
  Object.defineProperty(C, "name", { value: name, configurable: true });
  Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
}

if (typeof g.TextEncoder === "undefined") g.TextEncoder = TextEncoder;
if (typeof g.TextDecoder === "undefined") g.TextDecoder = TextDecoder;
