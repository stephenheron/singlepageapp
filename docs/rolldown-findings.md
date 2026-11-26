# Spike findings: Rolldown as the CLI bundler

Historical: the spike's code (`spikes/rolldown-bundler`) became
`cli/bundler` and was then deleted with the Bun implementation; its corpus
lives on in `cli/bundler/tests/fixtures/corpus`. Paths below are as they were
at the time.

Question: can the `singlepage` CLI's bundler move to Rust by embedding Rolldown
as a library in place of `Bun.build`?

**Recommendation: go.** Rolldown works as a Rust library from outside its own
repo (crates.io, pinned at `=1.3.2`). The spike bundles the package corpus and
the existing bundle scenarios to the same results as Bun. Node polyfills come
from maintained npm packages (`node-stdlib-browser`), bundled at compile time
and embedded in the binary.

## What works

- **Bundle tests.** The four `src/bundle.test.ts` scenarios pass against the
  binary (`scripts/bundle-port.ts`). Banned-import errors use the same wording
  as Bun; syntax and resolve errors come out as `file:line:col` (1-based).
- **Package corpus.** All 11 fixtures give identical results in the real
  sandbox (`runModule`) with Bun's bundle and Rolldown's: zod, dayjs +
  date-fns, lodash (CommonJS-only), iconv-lite (Buffer), jsonwebtoken
  (`node:crypto` HMAC plus Buffer/stream/util), jose, nanoid + uuid (exports
  conditions and the `browser` field), axios (Node-only http adapter hidden by
  the `browser` field), dotenv (top-level `require` of fs/os/path/url),
  superjson + qs, and a fixture importing nine built-ins directly.
- **Sandbox runtime.** The same bundler builds `src/sandbox-runtime/index.js` as
  an IIFE (245 KB against Bun's 259 KB). With a test preload swapping it in,
  `sandbox-runtime.test.ts`, `sandbox.test.ts` and `bundle.test.ts` pass 37/37.
  This removes Bun from the server build but not npm: `npm ci` is still needed
  at build time for core-js and the polyfill packages.

> **Correction (after productionising, see `cli/bundler`):** the jwt fixture
> does not work under either bundler. Both bundles fail in the sandbox with
> `invalid 'instanceof' right operand`, because jsonwebtoken checks
> `key instanceof crypto.KeyObject` and the `node:crypto` shim in
> `src/bundle-shims.ts` has no `KeyObject`. The "same" in the table below is two
> identical failures: parity between the bundlers holds, but jsonwebtoken was not
> usable in server code then. The other ten fixtures run correctly. (The shim
> has since gained `KeyObject` and RSA/ECDSA signatures, and jsonwebtoken works:
> `docs/host-calls.md`.)

## Measurements

| Fixture | Bun KB | Rolldown KB | Bun ms (warm, in-process) | Rolldown ms (in-process; wall incl. spawn) | Sandbox result |
| --- | --- | --- | --- | --- | --- |
| axios | 184.1 | 148.7 | 6 | 15 (19) | same |
| buffer | 242.0 | 221.6 | 6 | 13 (17) | same |
| builtins | 439.4 | 317.7 | 7 | 21 (25) | same |
| dates | 64.7 | 57.5 | 6 | 13 (18) | same |
| dotenv | 38.4 | 100.8 | 2 | 8 (11) | same |
| ids | 8.2 | 7.4 | 1 | 4 (6) | same |
| jose | 31.8 | 30.9 | 2 | 5 (8) | same |
| jwt | 398.7 | 254.1 | 11 | 22 (26) | same |
| lodash | 268.6 | 218.2 | 8 | 20 (24) | same |
| superjson | 141.8 | 128.2 | 3 | 8 (11) | same |
| zod | 163.6 | 153.7 | 4 | 10 (14) | same |

- **Bundle size:** Rolldown is smaller on 10 of 11. dotenv is the exception:
  the npm `url` polyfill is 67 KB against Bun's 16 KB.
- **Binary size:** 15.1 MB release, stripped, including about 420 KB of
  embedded polyfills. `bun build ./src/cli.ts --compile` gives 62.3 MB.
- **Build time:** 68 s clean release build (15-core M5 Pro), 15 s incremental.
  Rolldown compiles twice (once for `build.rs`, once for the binary).
- **Dependencies:** 245 crates (251 including build-only), 53 of them
  `rolldown_*` / `oxc_*`.

## Differences from Bun (found and resolved in the spike)

1. Rolldown keeps JSDoc comments, which doubled the lodash bundle. Fixed with
   the `comments` option.
2. A missing package is only a warning in Rolldown and is left as an external
   `import`. The spike treats it as an error.
3. Packages that map a built-in to `false` in their `browser` field (iconv-lite
   does this for `stream`) were ignored at first. Fixed by reading the
   importer's `package.json`.
4. Bun's own `util` polyfill is buggy: `import util from "util"; util.format`
   fails with "not a function". The npm version works.
5. Bun is inconsistent with `node:async_hooks` from site code: it builds and
   silently becomes `{}`, while plain `async_hooks` fails. Rolldown fails both.
6. `.jsx` files: Bun applies tsconfig's `jsxFactory`; Rolldown defaults to
   `react/jsx-runtime`. Both honour tsconfig for `.tsx`.

A package's `require()` of a built-in with no polyfill throws at runtime under
both.

## Risk in depending on Rolldown

- **Releases:** about one a week since 1.0 (May 2026); older minors still get
  same-day patches.
- **API churn:** minor versions break small things. Between 1.2 and 1.3 the
  plugin trait gained hooks (additive) and one export was removed. Expect small
  fix-ups per minor, not rewrites.
- **Documentation:** the Rust API is auto-generated rustdoc only. The
  supported, documented API is the JavaScript one.
- **Hidden type:** passing a list of plugins means naming
  `rolldown_plugin::__inner::SharedPluginable`, marked "do not use directly".

## Node polyfills: options considered

Bun polyfills 23 built-ins from hand-maintained files in its own repo plus ten
npm packages; `fs` becomes `{}`; other ESM imports of built-ins fail the build.

- **(A) Maintained npm packages, embedded. Recommended and implemented.**
  `polyfills/` holds only `package.json` + `package-lock.json` for
  `node-stdlib-browser@1.3.1`. `build.rs` pre-bundles each polyfill with
  Rolldown and the binary embeds the output, so users install nothing. Each
  polyfill appears at most once per bundle, with one shared Buffer class.
  - Differences from Bun's set: buffer 5 and readable-stream 3 are older; `net`
    is empty; `url` is larger; `util` is more correct.
  - Licences are all MIT / ISC / BSD / Zlib. Production needs an attribution
    file.
  - The packages are mature but mostly dormant (last `node-stdlib-browser`
    release February 2025). Depending on individual newer packages is an easy
    follow-up.
- **(B) Resolve built-ins from the user's `node_modules`. Rejected.** 7 of 11
  fixtures would break, 5 through packages the user never imported directly.
  npm names don't match the built-ins (npm `stream` is unrelated; the real one
  is `stream-browserify`), so an alias table would still be needed.
- **(C) Node modules natively in the sandbox via LLRT. Credible later, not
  now.** crates.io only has `0.8.1-beta` on rquickjs 0.11; LLRT's main branch
  is on rquickjs 0.14, so it would be a git dependency on a beta. Default
  features include fs, child-process, net, dns, tls, https and fetch; its fetch
  and http bypass our SSRF guard and must be excluded crate by crate. It has no
  Node-style stream, querystring or zlib in the safe subset, and it changes the
  sandbox contract (bundles would leave `node:*` imports external). Worth
  revisiting in the sandbox phase as a speed-up, for example a native Buffer.

The esbuild fallback was not needed. It could not express the "error from site
code, allow from `node_modules`" rule without a Go or JS plugin.

## Remaining gaps (each small)

- Error wording differs (a `[KIND]` prefix, other text).
- JSX config for `.jsx` files.
- The `browser`-field check isn't cached.
- Polyfill set decisions: newer packages; whether to drop the http / https /
  zlib polyfills (about 105 KB; http can't work in the sandbox anyway);
  aliasing `sys` to `util`.
- Rolldown compiles twice in the build.
- An `npm ci` step in CI and the Dockerfile.
- A third-party licence notices file.

**Estimate to productionise:** 5–8 engineer-days for the bundler part of a Rust
CLI, plus an hour to a day per Rolldown minor upgrade, gated by the corpus
scripts.

## Rerunning

From this directory:

```sh
npm ci --prefix polyfills && cargo build --release && bun scripts/compare.ts --release
```

Sandbox runtime check, from the repo root:

```sh
SINGLEPAGE_SITES_DIR=$(mktemp -d) bun test \
  --preload ./spikes/rolldown-bundler/scripts/rolldown-runtime-preload.ts \
  src/sandbox-runtime.test.ts src/sandbox.test.ts src/bundle.test.ts
```

The corpus comparison was rerun independently after the spike and reproduced
the table above. The bundle-test port and the 37/37 runtime result are as
reported by the spike and were not rerun.
