// Web-platform runtime for the QuickJS sandbox.
//
// QuickJS is a bare ECMAScript engine: no URL, TextEncoder, fetch, timers or
// crypto. This folder is bundled into one script, checked in as
// src/js/sandbox-runtime.js, and evaluated into every context before the ctx
// prelude. How to regenerate it: src/js.rs. Design: docs/sandbox-web-apis.md.
//
// Everything here is written for the runtime; it uses no npm packages. What
// needs the host (timers, randomness and crypto, text encoding, URL parsing,
// the network) calls the host functions in src/engine/quickjs.rs. Rarely used
// APIs (crypto.subtle, structuredClone, fetch and its classes) live in
// *.lazy.js files, compiled the first time site code touches them.
//
// Modules evaluate in import order; later ones use globals the earlier ones
// define.
import "./host-bridges.js"; // self/global/process, timers, crypto -> host
// DOMException is the engine's own.
import "./url.js"; // URL / URLSearchParams (native parser)
import "./small.js"; // structuredClone, atob/btoa, queueMicrotask
import "./text.js"; // TextEncoder / TextDecoder (native UTF-8)
import "./events.js"; // Event / EventTarget
import "./abort.js"; // AbortController / AbortSignal
import "./formdata.js";
import "./fetch.js"; // Headers / Request / Response + fetch -> host
import "./wasm.js"; // WebAssembly (lazy) -> host's wasmi
import "./intl.js"; // Intl.Segmenter (lazy) -> host's UAX #29 segmentation
