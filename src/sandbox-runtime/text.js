// TextEncoder / TextDecoder (UTF-8, incl. `fatal` and `stream`), from
// text-encoding-utf-8 — a UTF-8-only build of the WHATWG Encoding polyfill.
import { TextEncoder, TextDecoder } from "text-encoding-utf-8";

if (typeof globalThis.TextEncoder === "undefined") globalThis.TextEncoder = TextEncoder;
if (typeof globalThis.TextDecoder === "undefined") globalThis.TextDecoder = TextDecoder;
