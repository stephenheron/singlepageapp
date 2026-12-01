# Sandbox host calls

Site code runs in QuickJS (`crates/sandbox`). Everything it can't do in pure
JavaScript, it does by calling `__host_*` functions that the engine installs
on the global object (`src/engine/quickjs.rs`). The prelude, the runtime
(`crates/sandbox/runtime/`) and the bundler's `node:crypto` shim
(`cli/bundler/shims/node-crypto.js`) are the only callers. This boundary is
the sandbox's trust boundary, so every argument is checked on the Rust side.

## Values

Every call takes and returns only strings, numbers, booleans, byte arrays
and small records of these. No engine value crosses the boundary, so any
call can be written as bytes in and bytes out. That keeps the calls portable
to an engine behind a stronger boundary, such as QuickJS under wasmtime.

**The one exception is WebAssembly** (the `__host_wasm_*` calls, below). The
JS API requires `WebAssembly.Memory.prototype.buffer` to be an `ArrayBuffer`
over the wasm memory's own bytes, which glue code keeps views of between
calls; copying in and out would break it. So `__host_wasm_memory_buffer`
returns an `ArrayBuffer` whose backing store is the linear memory, and the
calls that create a module or a store return an opaque token (an empty
`ArrayBuffer` that owns the Rust object, freed with it by the garbage
collector). Both are made in `src/wasm/shared_memory.rs`, the crate's only
`unsafe` code, whose module docs give the safety argument. Under a stronger
boundary the wasm memory would have to live inside the engine's own address
space (for QuickJS under wasmtime, wasmi would run in the same guest).

- **Bytes** are `Uint8Array`s in both directions.
  - Into the host: the engine reads them through the intrinsic
    `Uint8Array.prototype.toBase64`, captured before site code runs. rquickjs
    can only read typed-array memory with `unsafe`, and the crate denies
    `unsafe` outside `src/wasm/shared_memory.rs`.
  - Out of the host: bytes are copied into a new `Uint8Array` on the engine
    heap, so they count toward the 64 MB heap limit.
  - Anything else where bytes are expected is a `TypeError`, and so is a
    detached buffer. Strings are never coerced to bytes.
- **Records** (the fetch request and response, and an imported key) are plain
  objects. Header lists are arrays of `[name, value]` pairs, at most 1000.
- **KV values** stay JSON text: the store keeps JSON, and `/__kv` serves it
  as JSON.
- **SQL values** are `null`, numbers, BigInts (integers outside the safe
  range), strings and byte arrays, in both directions (`docs/sql.md`).
- **Stored files** (`docs/file-storage.md`): an info record is `{ key, size,
  sha256, contentType, public, modified }` (`modified` in ms). A key is a
  string of 1 to 1024 bytes without control characters, checked before the
  host is called. A failed precondition throws `Error("precondition
  failed")`; a call that starts after the call's deadline throws.
- **Errors**:
  - A bad argument throws a `TypeError` (wrong type) or a `RangeError` (out of
    range). It is never coerced and never panics.
  - A host failure throws an `Error` with the reason.
  - The runtime turns these into what the web API would throw: `DOMException`
    for `crypto.subtle`, and `TypeError("fetch failed: …")` for `fetch`.

## Calls

| Call | Returns | Notes |
| --- | --- | --- |
| `__host_kv_get(key)` | string or `null` | JSON text |
| `__host_kv_set(key, json, class?)` | | quota and class checks in the server |
| `__host_kv_set_class(key, class)` | | |
| `__host_kv_remove(key)` | | |
| `__host_kv_keys()` | string array | |
| `__host_sql(statements)` | array of result records | see `docs/sql.md` |
| `__host_sql_exec(script)` | | one transaction |
| `__host_log(level, message)` | | |
| `__host_files_put(key, bytes, options)` | info record | `options` `{ contentType, public, ifMatch, ifNoneMatch }`, each `null` when absent; at most 16 MiB |
| `__host_files_get(key, offset, length)` | `{ info, bytes }` or `null` | `offset`/`length` numbers or `null`; at most 16 MiB |
| `__host_files_head(key)` | info record or `null` | |
| `__host_files_delete(key)` | boolean | whether it existed |
| `__host_files_list(prefix, delimiter, after, limit)` | `{ objects, prefixes, next }` | each `null` when absent; `limit` 1 to 1000 |
| `__host_files_copy(from, to, options)` | info record | options as for put |
| `__host_files_set_public(key, public)` | | throws if there is no such key |
| `__host_fetch(request)` | Promise of response | async; see below |
| `__host_sleep(id, ms)` | Promise of `"fired"` / `"cancelled"` | async; timers |
| `__host_clear_sleep(id)` | | |
| `__host_random(n)` | bytes | `n` an integer from 0 to 65536; larger requests are filled in chunks by the caller |
| `__host_uuid()` | string | v4 |
| `__host_digest(hash, data)` | bytes | |
| `__host_hmac(hash, key, data)` | bytes | |
| `__host_hmac_verify(hash, key, data, mac)` | boolean | constant time |
| `__host_key_import(format, data, curve?)` | key record | see "Keys" |
| `__host_sign(scheme, hash, pkcs8, data, encoding)` | bytes | |
| `__host_verify(scheme, hash, spki, signature, data, encoding)` | boolean | a malformed signature is `false` |

Some helpers are internal to the runtime: it captures them and then deletes
them from the global object, so site code never sees them.

- `__host_utf8_encode`, `__host_utf8_encode_into`, `__host_utf8_decode`,
  `__host_atob` and `__host_btoa` back `TextEncoder`/`TextDecoder`/`atob`/`btoa`.
- `__host_url_parse(input, base?)` and `__host_url_set(href, setter, value)`
  back `URL`. They return the URL's eleven component strings (`href`, `origin`,
  `protocol`, `username`, `password`, `host`, `hostname`, `port`, `pathname`,
  `search`, `hash`), or `null` for an invalid URL. The host keeps no URL state:
  a setter gets the current `href` back with the change.
- `__host_form_parse(query)` returns `[[name, value]]` and backs
  `URLSearchParams`.

All three URL helpers use the `url` crate (`src/web_url.rs`). See
`docs/sandbox-web-apis.md`.

- `__host_segment(text, granularity)` backs `Intl.Segmenter`
  (`src/segment.rs`, the `unicode-segmentation` crate). `granularity` is
  `"grapheme"`, `"word"` or `"sentence"`. It returns `[ends, wordLike]`: the
  UTF-16 index where each segment ends and, for `"word"`, one boolean per
  segment (`null` otherwise).

- `__host_wasm_*` back `WebAssembly` (`src/engine/quickjs/wasm.rs` lists
  them). The runtime captures them in `wasm.js` and compiles the API
  (`wasm.lazy.js`) on first touch. Modules, stores ("groups") and their
  functions, memories, tables and globals are numbers (ids and handles) that
  the host checks against the context's own tables; values cross as
  one-letter type codes and raw values (`i` i32, `I` i64 as a BigInt, `f`
  f32, `d` f64, `r` funcref handle or `null`, `e` externref index or `null`).
  A call into wasm returns `[results]`, or `[call, func, args]` when wasm
  calls an imported JS function: the runtime runs it and passes its results to
  `__host_wasm_resume(call, results)`, or `__host_wasm_abort(call)` if it threw.
  Errors are `WebAssembly.CompileError`, `LinkError`, `RuntimeError`,
  `RangeError` (the memory budget) and `TypeError`; running out of time is the
  same uncatchable interrupt as a JS loop. See `docs/sandbox-web-apis.md`.

`hash` is one of `SHA-1`, `SHA-256`, `SHA-384` or `SHA-512`, spelled exactly
like that. Callers normalise case and Node's names, such as `sha256`.

**Fetch request:**

```
{ url, method, headers: [[name, value]], body: Uint8Array | null,
  redirect: "follow" | "manual" | "error" }
```

**Fetch response:**

```
{ status, statusText, url, redirected, headers: [[name, value]],
  body: Uint8Array | null }
```

The SSRF guard, the redirect limit, the timeout and the 5 MB response cap are
in `src/fetch.rs` (limits in `src/config.rs`). Request bodies are bounded by
the heap limit.

**A call** (the driver in `src/js.rs`):

- The handler gets `req.body`, the decoded text (UTF-8, BOM dropped, invalid
  sequences replaced), and `req.bytes`, the exact bytes.
- The driver resolves to `[json]` or `[json, bytes]`. The bytes come from a
  returned `Response`, or from a descriptor whose `body` is an `ArrayBuffer`
  or a typed array. They are sent as they are; the default content type is
  `application/octet-stream`.
- A handler that returns `ctx.files.response(key, ...)` resolves to
  `[json, undefined, true]`, `json` being `{ key, status, headers, download }`.
  The prelude records each descriptor it makes in a private `WeakSet`, so an
  object that merely looks like one is plain JSON. The server streams the
  stored object itself.
- `RunResult::Ok(Reply { json, body, file })` carries these to the server.

## Keys

The host does public-key crypto with RustCrypto (`src/keys.rs`: `rsa`, `p256`,
`p384`, `x509-cert`). It holds no key state. `__host_key_import` parses a key
and returns its DER form, and each later `__host_sign` or `__host_verify`
passes that DER back in.

- **Import formats:**
  - `pem`: the first block, one of SPKI, PKCS#8, PKCS#1, SEC1 or an X.509
    certificate (its public key);
  - DER as `spki`, `pkcs8`, `pkcs1` or `sec1`;
  - `jwk`: the JWK's JSON as bytes;
  - `raw`: an uncompressed EC point, with `curve`.
- **Key record:**
  - `type` (`public` or `private`) and `kty` (`RSA` or `EC`);
  - `modulusLength` and `publicExponent` for RSA, or `namedCurve` for EC;
  - `der` (PKCS#8 for private keys, SPKI for public ones) and `spki`.
- **Schemes and encodings:**
  - `RSASSA-PKCS1-v1_5` (RS1, RS256, RS384, RS512) with RSA keys of up to 4096
    bits;
  - `ECDSA` over P-256 or P-384, with signatures encoded as `ieee-p1363`
    (Web Crypto and JOSE) or `der` (Node's default).

On top of these calls:

- **`crypto.subtle`:**
  - `digest`;
  - HMAC `importKey` (raw, jwk), `exportKey`, `generateKey`, `sign` and
    `verify`;
  - RSASSA-PKCS1-v1_5 and ECDSA `importKey` (spki, pkcs8, jwk, and raw for EC
    public keys), `exportKey` (spki, pkcs8), `sign` and `verify`.

  It lives in `runtime/subtle.lazy.js`. The runtime build embeds that file as
  text and compiles it the first time code touches `crypto.subtle` or
  `CryptoKey`, so a context that never uses them builds no slower.
- **`node:crypto` shim:**
  - `KeyObject`, `createSecretKey`, `createPublicKey` and `createPrivateKey`
    (PEM, DER, JWK);
  - `createSign`/`createVerify` and one-shot `sign`/`verify`;
  - `createHash`, `createHmac`, `randomBytes`, `randomUUID`, `randomInt` and
    `timingSafeEqual`.

  With these, jsonwebtoken and jose work for HS*, RS*, ES256 and ES384. The
  bundler corpus checks that the tokens they produce match the same packages
  under Node.

**Not supported** (each rejects with a clear error), and why:

- **RSA-PSS (PS\*), Ed25519, P-521 (ES512).** They are rare in JWTs from
  identity providers and webhooks. Adding them would mean more crates and
  more code at the boundary.
- **Asymmetric `generateKey`.** RSA key generation is slow enough to threaten
  a call's deadline. Sites import keys made elsewhere.
- **JWK export of asymmetric keys, encrypted PEM keys.** Neither is needed to
  verify or sign tokens.
- **Ciphers, `pbkdf2`, `scrypt`, `hkdf`, `deriveKey`, `wrapKey`.** No use case
  yet. Each would be a new host call with its own checks.

## Measurements

Release build, Apple silicon. Before is `c97f737`, after is this change.

| | Before | After |
| --- | --- | --- |
| Cold context build (median) | 5.87 ms | 5.79 ms |
| Idle context | ~1017 KB | ~1011 KB |
| `crypto.subtle.digest` SHA-256 of 5 MB | 27 ms | 4 ms |
| HMAC-SHA-256 of 5 MB | 27 ms | 4 ms |
| fetch + `arrayBuffer()` of a 5 MB binary | 14 ms | 4 ms |
| fetch POST with a 5 MB `Uint8Array` body | 43 ms | 8 ms |
| digest of 64 B ×1000 | 3 ms | 1 ms |
| HMAC sign + verify of 64 B ×1000 | 8 ms | 3 ms |
| RS256 sign ×100 / verify ×100 (2048-bit) | n/a | 108 ms / 4 ms |
| ES256 sign + verify ×100 | n/a | 42 ms |

One case got slower. `Response.text()` on 5 MB went from 0 ms to 11–14 ms,
because bodies now arrive as bytes and are decoded on demand. fetch + `text()`
of 5 MB still improved overall, from 22 ms to 13 ms.

To reproduce:

```
cargo test --release -p singlepage-sandbox --test bench -- --ignored --nocapture
```
