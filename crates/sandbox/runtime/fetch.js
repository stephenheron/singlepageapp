// fetch, Headers, Request and Response, compiled from fetch.lazy.js the first
// time site code touches one of them, so contexts that never do don't pay
// for it. fetch sends the request to the host (src/fetch.rs, which applies
// the SSRF guard):
//
//   __host_fetch({ url, method, headers: [[name, value]], body: Uint8Array | null, redirect })
//     -> Promise<{ status, statusText, url, redirected, headers, body: Uint8Array | null }>
//     (rejects with the reason the request failed)
import FETCH_SOURCE from "./fetch.lazy.js"; // as text (see regen.rs)
import { AbortController, AbortSignal, addStep } from "./abort.js";
import { FormData } from "./formdata.js";
import { defineGlobal, idlClass, needArgs, str, usv } from "./webidl.js";

const indirectEval = eval;
let api;
const load = () => (api ??= indirectEval(FETCH_SOURCE)({ AbortController, AbortSignal, addStep, FormData, idlClass, needArgs, str, usv }));

// Accessors until first read; reading or assigning one makes it a plain global.
for (const name of ["fetch", "Headers", "Request", "Response"]) {
  Object.defineProperty(globalThis, name, {
    get() {
      const value = load()[name];
      defineGlobal(name, value);
      return value;
    },
    set(value) {
      defineGlobal(name, value);
    },
    configurable: true,
    enumerable: false,
  });
}

// For the per-call driver (src/js.rs), without compiling fetch.lazy.js: no
// Response or Headers can exist before it is.
defineGlobal(
  "__reply",
  Object.freeze({
    response: (value) => (api ? api.reply.response(value) : undefined),
    headers: (value) => (api ? api.reply.headers(value) : value),
  }),
);
