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
| `Event`, `EventTarget` | `events.js` | every context |
| `AbortController`, `AbortSignal` | `abort.js` | every context |
| `TextEncoder`, `TextDecoder`, `atob`, `btoa` | `text.js`, `small.js` over host UTF-8 and base64 (unchanged) | every context |
| `FormData` | `formdata.js`, string fields only (unchanged) | every context |
| `fetch`, `Headers`, `Request`, `Response` | `fetch.lazy.js`; `fetch.js` holds the lazy globals and the driver's `__reply` helper | first touch |
| `structuredClone` | `structured-clone.lazy.js` | first call |
| `crypto.subtle`, `CryptoKey` | `subtle.lazy.js` (unchanged) | first touch |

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
  - always has a `signal`.
- **AbortSignal** has `abort()`, can't be constructed directly, and dependent
  signals from `any()` follow the original sources. `addEventListener`'s
  `signal` option must be a real `AbortSignal`.
- **atob and btoa** throw the standard `InvalidCharacterError` `DOMException`.
- **structuredClone**:
  - throws `DataCloneError` for functions, symbols, promises, weak
    collections and the runtime's classes;
  - supports `transfer` of `ArrayBuffer`s;
  - clones a typed-array subclass such as `Buffer` as its base type.
- **Not supported**, as before: streams (`body` is `null`), `Blob`, and
  `FormData` bodies.
- **Aborting a fetch** settles its promise at once. The host request still
  runs to completion, and its result is dropped.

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
