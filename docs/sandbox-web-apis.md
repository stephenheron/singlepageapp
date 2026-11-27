# Web APIs in the sandbox

The sandbox runtime (`crates/sandbox/runtime/`, bundled into
`crates/sandbox/src/js/sandbox-runtime.js`) gives QuickJS the web APIs that
site code and npm packages expect. It used to be mostly npm polyfills:
core-js, whatwg-fetch, event-target-shim, abortcontroller-polyfill and
@ungap/structured-clone. Now it uses no npm packages. Each API is the
engine's own, a small class over a host call, or code written for the
runtime. Rarely used APIs are compiled the first time site code touches them.

## What is where

| API | Implementation | Compiled |
| --- | --- | --- |
| `DOMException` | quickjs-ng's own (the `DOMException` intrinsic) | n/a |
| `URL`, `URLSearchParams` | `url.js` over `__host_url_parse`, `__host_url_set` and `__host_form_parse` (`src/web_url.rs`: the `url` crate's WHATWG `quirks` API and `form_urlencoded`) | every context |
| `Event`, `CustomEvent`, `EventTarget` | `events.js` | every context |
| `AbortController`, `AbortSignal` | `abort.js` | every context |
| `TextEncoder`, `TextDecoder`, `atob`, `btoa` | `text.js`, `small.js` over host UTF-8 and base64 (unchanged) | every context |
| `FormData` | `formdata.js`, string fields only (unchanged) | every context |
| `fetch`, `Headers`, `Request`, `Response` | `fetch.lazy.js`; `fetch.js` holds the lazy globals and the driver's `__reply` helper | first touch |
| `structuredClone` | `structured-clone.lazy.js` | first call |
| `crypto.subtle`, `CryptoKey` | `subtle.lazy.js` (unchanged) | first touch |
| `WebAssembly` | `wasm.lazy.js` over the `__host_wasm_*` calls (`src/engine/quickjs/wasm.rs`, `src/wasm/`: the `wasmi` interpreter) | first touch |
| `Intl.Segmenter` | `intl.lazy.js` over `__host_segment` (`src/segment.rs`: the `unicode-segmentation` crate's UAX #29 rules) | first touch of `Intl` |

A lazy global is an accessor until it is first read or assigned, and then a
plain global. The driver (`src/js.rs`) reads a returned `Response` or
`Headers` through `__reply`. `ctx.fetch` reads the global when used. And
`structuredClone` skips globals that haven't been compiled yet. So a handler
that only returns values never compiles fetch. The generator minifies the
`*.lazy.js` sources with Rolldown's oxc before it embeds them as text.

**URL in JS over host calls, not as rquickjs classes.** The host calls follow
`docs/host-calls.md`: strings in, strings out, no engine values. So they would
work unchanged behind a stronger boundary, such as QuickJS under wasmtime, and
the classes stay behind the engine seam.

**Events, abort signals and the Fetch classes in JS.** These hold and call JS
values (listeners, bodies, promises), so a Rust version would still call back
into JS for most of what they do.

## Behaviour

Each API follows its standard. These are the changes site code can see:

- **URL** is the `url` crate's parser, the one the host's fetch already used,
  so `new URL(x)` and the request fetch sends agree.
  - On the web-platform-tests vectors it passes 845 of 904 parser cases and
    263 of 284 setter cases. core-js passed 861 and 280.
  - The misses are `file:` URLs with a host, trailing spaces in opaque paths
    and `xn--` labels, where the crate differs from the current standard.
  - `URL.parse`, `URLSearchParams.size`, and `delete`/`has` with a value are
    new.
- **Headers** do the following:
  - validate names and values (`TypeError`);
  - iterate sorted by lower-case name, with repeated values joined by `", "`
    except `Set-Cookie`;
  - are immutable on a fetched response.
  - No header names are forbidden, because server code sets `Set-Cookie`.
- **Response** checks its status (`RangeError` outside 200-599), its status
  text and null-body statuses. `Response.json`, `Response.redirect` and
  `Response.error` are new. Reading a body twice is a `TypeError`.
- **Request**:
  - normalises the standard methods;
  - rejects `CONNECT`/`TRACE`/`TRACK`, a body on GET or HEAD, relative URLs
    and URLs with credentials;
  - validates the enum options;
  - always has a `signal`;
  - takes its input's body only once nothing else can throw, so a failed
    `new Request(req, init)` leaves `req` usable;
  - takes the body of a `Request` passed as `init` (`new Request(url, req)`),
    as a browser does through its body stream.
- **fetch** answers `data:` URLs itself (the Fetch standard's data: URL
  processor) without the host. Every other scheme but `http` and `https` is
  refused.
- **AbortSignal** has `abort()`, can't be constructed directly, and dependent
  signals from `any()` follow the original sources. `addEventListener`'s
  `signal` option must be a real `AbortSignal`.
- **atob and btoa** throw the standard `InvalidCharacterError` `DOMException`.
- **structuredClone**:
  - throws `DataCloneError` for functions, symbols, promises, weak
    collections and the runtime's classes;
  - supports `transfer` of `ArrayBuffer`s;
  - clones an error's own `cause`;
  - clones a typed-array subclass such as `Buffer` as its base type.
- **WebAssembly** is the WebAssembly JavaScript Interface on the `wasmi`
  interpreter (below).
- **Intl** has only `Intl.Segmenter` (QuickJS has no `Intl`), added because
  satori needs it to wrap text.
  - `grapheme`, `word` and `sentence` follow the default Unicode rules
    (UAX #29), the same for every locale. A locale is checked, canonicalised
    and reported by `resolvedOptions()`, and changes nothing else.
  - There is no dictionary, so unspaced scripts differ from a browser's ICU:
    a run of Han characters comes back one character per word, and Thai as
    one word per run.
  - `isWordLike` is true for a segment with a letter or a digit.
  - Nothing else is on `Intl`: `new Intl.DateTimeFormat()` and the like are a
    `TypeError`. Code that only checks `typeof Intl` before using them now
    reaches that error, where before it took its no-`Intl` path.
- **Not supported**, as before: streams (`body` is `null`), `Blob`, and
  `FormData` bodies.
- **Aborting a fetch** settles its promise at once. The host request still
  runs to completion, and its result is dropped.

## WebAssembly

`WebAssembly` runs modules on [wasmi](https://github.com/wasmi-labs/wasmi), an
interpreter, so a context still never generates machine code. It covers
`validate`, `compile`, `instantiate` (bytes or a module), `Module` (with
`imports`, `exports`, `customSections`), `Instance`, `Memory`, `Table`,
`Global`, `CompileError`, `LinkError` and `RuntimeError`.
`compileStreaming` and `instantiateStreaming` take a `Response` (or a promise
of one) with an `application/wasm` body, as in a browser. wasm-bindgen and
emscripten output work unchanged: `@resvg/resvg-wasm` and satori's yoga and
harfbuzz builds are checked end to end (measurements below).

What site code can see:

- **Values**: i64 is a BigInt both ways (a Number is a `TypeError`), f32 rounds,
  funcref is `null` or an exported function, externref is any JS value. v128
  can't cross to JS (`TypeError`), as in browsers.
- **Imports** can be any JS function, and calls nest: wasm can call JS that
  calls wasm, up to 16 imports deep (then a `RangeError`). An exception thrown
  by an import propagates out of the wasm call as the same value. A trap is a
  `WebAssembly.RuntimeError` with wasmi's reason (`unreachable`, `integer
  divide by zero`, out-of-bounds access, stack overflow).
- **Memory**: `memory.buffer` is an `ArrayBuffer` over the wasm memory's own
  bytes, so writes either side are seen by the other. Growing detaches the old
  buffer (length 0) and the next `buffer` read is a new one over the same
  bytes. A memory's buffer can't be transferred (`transfer()`,
  `transferToFixedLength()` and `transferToImmutable()` throw a `TypeError`).
- **Not supported**: shared memories and threads, memory64, SIMD
  (`v128` is rejected at compile time), exception handling, GC types, and the
  JS String Builtins and ESM integration proposals. Bulk memory, reference
  types, multi-value, tail calls, sign extension, saturating float-to-int, the
  extended constant expressions and multi-memory are on.
- **Each instance is in its own store.** A Memory, Table or Global made in JS
  joins the store of the first instance that imports it, so one module's
  imports must come from one store (`LinkError` otherwise: create them before
  anything that uses one of them). A function of one instance used by another
  (an import, or set into its table) is called through JS.

### Limits

- **Time**: wasm runs with fuel (about one unit per instruction). Every 2^20
  units (roughly a millisecond of wasm, estimated, not measured) it stops, the host checks the call's deadline, and resumes. Past the
  deadline the call ends as a timeout exactly like a JS loop: the context is
  retired, nothing in it can catch it. Translating a function on its first
  call isn't metered (it is bounded by the function's size).
- **Memory**: all linear memories and tables in a context share one budget,
  `SandboxConfig::wasm_memory_limit` (128 MiB by default, at most 1 GiB),
  counted at their current size, separate from the 64 MB JS heap. `memory.grow`
  past it returns -1 in wasm and throws a `RangeError` from
  `WebAssembly.Memory.prototype.grow`; creating one past it is a `RangeError`.
  It is given back when the garbage collector frees the instance. QuickJS
  doesn't see wasm memory as pressure on its heap, so the binding runs a
  collection itself around wasm operations once the budget's use (or the
  number of memories) has doubled since the last one, from 16 MiB (or 8
  memories) up. Garbage is so bounded by what is live, not by the whole
  budget: a handler that makes a new instance on every call (hash-wasm does)
  holds about one call's memory. A `RangeError` also runs a collection first
  and tries again. Growth from inside running wasm can't collect, so
  `memory.grow` there returns -1 if what is live plus that bounded garbage
  doesn't leave room. A context also has at
  most 32 memories, 1000 instances per store, and compiled modules count their
  size against the same budget.
- Each memory is an anonymous mapping (`memmap2`) of its maximum size (at
  most the budget), so it never moves. It is mapped from the OS, not taken
  from the allocator: pages become resident as they are written (a memory's
  current size always is, wasmi zero-fills it) and all go back when the
  memory is freed, whatever allocator the server runs on. An earlier version
  allocated them zeroed from the system allocator; on macOS the allocator
  kept freed blocks and zero-filled whole reservations on reuse, and one
  context running argon2 reached 1.2 GB resident.

### How it is built

`src/wasm/mod.rs` is engine-agnostic (stores, budget, fuel loop, calls) and
`src/engine/quickjs/wasm.rs` is the binding behind the engine seam. Every
argument is checked on the Rust side again, after the runtime's own checks.

- **JS never runs inside wasmi.** An imported JS function is a wasmi host
  function that returns a "call JS" error; the call is resumable, so the host
  returns to the runtime with the arguments, the runtime calls the JS function
  and resumes the wasm call with its results. No store borrow is held while JS
  runs, which is what makes re-entrancy safe. At most 16 wasm calls can be
  suspended at once.
- **Start functions** run the same way: the module is rewritten
  (`src/wasm/rewrite.rs`) so that its start function is a hidden export the
  runtime calls after linking, with fuel and imports. Likewise each memory the
  module defines becomes a hidden import the host creates, so every memory has
  the fixed backing `shared_memory.rs` needs.
- **The `ArrayBuffer` over linear memory** is the one place engine values
  cross the host boundary (`docs/host-calls.md`), and `src/wasm/shared_memory.rs`
  is the crate's only `unsafe` code (`unsafe_code = "deny"`, allowed in that
  module only). Its module docs carry the safety argument: one allocation per
  memory that never moves, freed after the last of the store and every buffer,
  views checked against it, no Rust reference to the bytes while JS runs, one
  thread.
- **Freeing**: wasmi frees nothing in a store until the store is dropped, so
  each instance gets its own store, owned by an opaque token on its JS objects.
  When the garbage collector frees them, the store, its memories and its
  budget go too.

## web-platform-tests

`tests/wpt.rs` runs every `*.any.js` test in the WPT directories below in the
real sandbox, under WPT's own `testharness.js`. The files are vendored in
`crates/sandbox/tests/wpt/` (`update.sh` re-vendors them; the commit is in
`COMMIT`). `expectations.json` lists each file's failing subtests, and the
test fails on any change in either direction. `WPT_RECORD=1` rewrites it;
review the diff and update this section. It runs in `cargo test --workspace`
and takes about 2.5 s.

The harness loads each file as a classic global script, as a page would. It
adds three things: the `GLOBAL` object WPT's `.any.js` wrapper defines (as a
worker), a stand-in page URL (`https://wpt.test/<path>`) as `location`, and a
`Request` that resolves its input against that URL, because tests write
`new Request("")` at load time. Nothing else is resolved, so a relative
`fetch` still fails.

At wpt `ed5a113` (2026-11-26), with the fixes below:

| Directory | Pass | Of | Files run | Skipped |
| --- | --- | --- | --- | --- |
| `dom/events` | 38 | 41 | 9 | 0 |
| `dom/abort` | 34 | 35 | 4 | 0 |
| `fetch/api/headers` | 118 | 239 | 14 | 0 |
| `fetch/api/request` | 96 | 182 | 13 | 9 |
| `fetch/api/response` | 67 | 191 | 24 | 1 |
| `html/webappapis/structured-clone` | 84 | 101 | 1 | 0 |
| **Total** | **437** | **789** | 65 | 10 |

The skipped files need the WPT server or a window: the `request-cache-*`
files, `request-keepalive`, `request-bad-port` and `response-blob-realm`.

Most of the 352 failures are things the runtime leaves out on purpose:

| Cause | Failures |
| --- | --- |
| Streams, `Blob` and `FormData` bodies aren't provided. Eight files stop at load on a missing `Blob` or `ReadableStream`, so their later subtests never run. | 166 |
| Forbidden and no-cors header rules. Server code may set any header, `Set-Cookie` included. | 119 |
| Relative `fetch` to the WPT server's resources. | 40 |
| `MessageChannel` and `OffscreenCanvas` aren't provided. | 5 |
| **Spec gaps, below** | **22** |

The first run of this suite found 33. These were fixed, turning 12 subtests
to passes:

- `removeEventListener` with a null listener was reported as throwing; the
  test calls it on the global object, which isn't an `EventTarget` here (see
  below).
- `structuredClone` dropped an error's `cause` (7 subtests).
- A failed `new Request(req, init)` marked `req` as used.
- `CustomEvent` was missing (2 subtests).
- `fetch` refused `data:` URLs.
- `new Request(url, otherRequest)` got an empty body, because the init's
  `body` reads as `null` without streams.

The 22 left:

- **Events (4):**
  - The global object isn't an `EventTarget`: it has no
    `addEventListener`/`removeEventListener`. Nothing would dispatch events
    to it, so listeners there would never run.
  - `addEventListener` doesn't read `passive`.
  - `{ signal: null }` doesn't throw.
  - An abort event has `isTrusted` false.
- **Headers (6):**
  - Copying a `Headers` that has its own `Symbol.iterator` ignores the iterator.
  - `keys()`, `values()` and `entries()` report `[object Generator]`, not
    `[object Iterator]` (3 subtests).
  - Converting a record reads its properties in a different order (2 subtests).
- **Request (8):** these init values aren't rejected:
  - a non-null `window`;
  - `mode: "navigate"`;
  - an invalid `referrer`;
  - no-cors with a non-simple method;
  - `only-if-cached` outside same-origin mode (3 subtests);
  - an invalid `priority`.
- **structuredClone (4):**
  - Views on a resizable `ArrayBuffer` don't track its length after transfer
    (2 subtests).
  - Transferring an out-of-bounds view doesn't throw `DataCloneError`
    (2 subtests).

Without body streams, `new Response(upstream.body, upstream)` still gets an
empty body, because `upstream.body` is `null`. That is the common way to pass
a fetched response through, and only streams would fix it; return `upstream`
itself, or `new Response(await upstream.arrayBuffer(), upstream)`.

## Measurements

Release build, Apple silicon, median of 200 cold builds and RSS over 400 idle
contexts (`tests/bench.rs`). Before is `23101a6`.

| Step | Commit | Runtime | Cold build | Idle context |
| --- | --- | --- | --- | --- |
| Before | `23101a6` | 111 KB | 5.74 ms | 1024 KB |
| Engine `DOMException` | `1a6be17` | 105 KB | 5.42 ms | 986 KB |
| `URL` on the `url` crate | `c496833` | 57 KB | 2.26 ms | 570 KB |
| `Event`, `EventTarget` | `44a1a06` | 49 KB | 1.94 ms | 522 KB |
| `AbortController`, `AbortSignal` | `7f2665d` | 43 KB | 1.70 ms | 485 KB |
| `structuredClone`, lazy | `0167ccc` | 46 KB | 1.56 ms | 481 KB |
| Fetch classes, lazy | `801790a` | 53 KB | 1.27 ms | 439 KB |
| Minified lazy sources | `178e7e4` | 38 KB | 1.19 ms | 422 KB |
| `WebAssembly`, lazy (uncommitted) | | 53 KB | 1.66 ms | 457 KB |

The last row was measured later on a busier machine: the same binary with the
previous runtime measured 1.46 ms and 446 KB then, so `WebAssembly` costs
about 0.2 ms and 11 KB per context, nearly all of it the 14 KB of embedded API
source. Serving that source from the host on first touch instead would win
most of it back.

**WebAssembly** (release, Apple silicon, one pooled context, `tests/wasm.rs`
`e2e_bundle`): `@resvg/resvg-wasm` 2.6.2 (a 2.4 MB module, wasm-bindgen)
renders a 1200×630 SVG with a gradient to PNG in 186 ms warm (Node 26 with
its JIT: 40 ms); the first call adds ~140 ms to translate the functions it
uses. satori 0.63 (emscripten yoga and harfbuzz) lays out a text card in
~8 ms on the first call and 1 ms after, and resvg renders its SVG in 314 ms
(Node: 21 ms and 31 ms). The PNGs are byte-identical to Node's. Process RSS
went from 11 MB to 44 MB over the first resvg call (the module's code, its
translated functions and 8 MiB of linear memory) and 78 MB for satori and
resvg together.

A context that compiles fetch on its first call builds in ~1.7 ms. One that
touches `crypto.subtle` builds in ~1.4 ms.

**Why so much went.** A context with no runtime at all builds in 0.20 ms and
takes 254 KB. quickjs-ng keeps the source text and bytecode of every live
function, so a context's memory grows by about 6 bytes for every byte of
runtime source, on top of the time to parse it. Removing each old piece from
the old bundle saved:

| Piece | Source | Cold build | Idle |
| --- | --- | --- | --- |
| core-js `URL`, `URLSearchParams` | 36.5 KB | 2.36 ms | 289 KB |
| event-target-shim | 11.6 KB | 0.57 ms | 96 KB |
| whatwg-fetch and its patches | 13.3 KB | 0.47 ms | 75 KB |
| abortcontroller-polyfill | 8.1 KB | 0.44 ms | 42 KB |
| core-js `DOMException` | 5.9 KB | 0.33 ms | 40 KB |
| @ungap/structured-clone | 3.7 KB | 0.21 ms | 25 KB |

Micro-benchmarks, 1000 operations each, in a fresh context, so the lazy ones
include their first compile:

| Case | Before | After |
| --- | --- | --- |
| `new URL(absolute)` + `href` | 52 ms | 1 ms |
| `new URL(relative, base)` + 4 getters | 40 ms | 1 ms |
| URL setters (pathname, search, hash) | 20 ms | 3 ms |
| `URLSearchParams` parse 20 pairs + get + toString | 57 ms | 27 ms |
| `Headers` from 10 entries + get/set/iterate | 10 ms | 16 ms |
| `new Response(string).text()` | 2 ms | 3 ms |
| `new Response(json).json()` + clone | 6 ms | 6 ms |
| `new Request(url, init)` | 4 ms | 9 ms |
| `structuredClone` of a 30-node object | 28 ms | 10 ms |
| `EventTarget` add + dispatch + remove | 3 ms | 2 ms |
| `AbortController` + listener + abort | 5 ms | 4 ms |

The 5 MB body paths in `docs/host-calls.md` are unchanged. `Headers` and
`Request` are slower per operation than whatwg-fetch for two reasons: they
validate names, values and URLs as the standard says, and the first use
compiles fetch (~0.5 ms). An outbound request is dominated by the network.

## LLRT's modules

We checked LLRT's module crates as a source (awslabs/llrt, 2026-11-26):

- **crates.io:** only a third-party upload of 0.8.1-beta is there, which
  targets rquickjs 0.11 and can't share types with our 0.14. Only LLRT's git
  main (0.10.0-beta) uses rquickjs 0.14, and LLRT's README says to use it as
  a path dependency.
- **`llrt_fetch`:** it brings its own hyper client, TLS, DNS cache and
  compression stack, with no hook for an embedder's request function. It
  would go around the SSRF-pinned fetch, and its `Headers`, `Request` and
  `Response` come only with it.
- **`llrt_abort`:** its `AbortSignal.timeout` needs LLRT's timers or its
  async context.
- **`structuredClone`:** it lives in `llrt_core`.
- **Usable:** `llrt_url` (also the `url` crate), `llrt_events` and
  `llrt_exceptions` would work on a synchronous runtime. But they pull in
  `llrt_utils` (tokio, simd crates), would be native classes on the engine
  side of the seam, and bring less than what we have now.

So we took nothing from LLRT. Its code and its web-platform-tests harness are
a reference if we need one.
