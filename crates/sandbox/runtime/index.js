// Web-platform runtime for the QuickJS sandbox.
//
// QuickJS is a bare ECMAScript engine: no URL, TextEncoder, fetch, timers or
// crypto. This folder (with its npm dependencies) is bundled into one script,
// checked in as src/js/sandbox-runtime.js, and evaluated into every context
// before the ctx prelude. How to regenerate it: src/js.rs.
//
// The web APIs come from existing, well-tested polyfills. The only code written
// here is what QuickJS can't get from a library, because it has to cross into
// the host: timers, secure randomness + hashing, and the network (fetch). See
// host-bridges.js and fetch.js; their host halves live in src/engine/quickjs.rs
// and src/fetch.rs.
//
// Import order matters: several polyfills feature-detect globals when they are
// first evaluated (abortcontroller-polyfill needs `self`; whatwg-fetch checks
// for URLSearchParams and FormData), and ES modules evaluate in import order.
import "./host-bridges.js"; // self/global/process, timers, crypto -> host
// core-js for the spec-heavy ones. (Its other polyfills share ~50 KB of
// internals each, so the small APIs come from lighter packages in small.js.)
import "core-js/actual/dom-exception";
import "core-js/actual/url";
import "core-js/actual/url-search-params";
import "./small.js"; // structuredClone, atob/btoa, queueMicrotask
import "./text.js"; // TextEncoder / TextDecoder (native UTF-8)
import "./events.js"; // Event / EventTarget (event-target-shim)
import "abortcontroller-polyfill/dist/abortcontroller-polyfill-only";
import "./formdata.js";
import "./fetch.js"; // Headers / Request / Response (whatwg-fetch) + fetch -> host
