# singlepage-bundler

Bundles a site's `server/` and `cron/` entries into one self-contained ES
module each, with [Rolldown](https://rolldown.rs) embedded as a library, for
the `singlepage` CLI. Browser entries (the files directly in `client/`) are
bundled the same way for the browser, without the sandbox's shims, and
uploaded under `public/`. It also builds the sandbox runtime the server embeds
(below). Background: `docs/rolldown-findings.md`.

```rust
singlepage_bundler::bundle_entry("server/hello.ts", project_dir)?; // Bundle { code, inputs }
```

`bundle_entry` blocks; it can be called from any thread, including inside a
tokio runtime (it runs the build on its own thread and runtime). See the
rustdoc in `src/lib.rs`.

## Layout

| Path | What |
| --- | --- |
| `src/guard.rs` | The plugin mapping Node built-ins to shims, polyfills, `{}` or build errors |
| `src/build.rs` | One Rolldown build, and `file:line:col: message` error rendering |
| `src/builtins.rs` | Built-in tables and the polyfill list; embeds `generated/` |
| `src/regen.rs` | Generator for `generated/`, `THIRD_PARTY_NOTICES` and the sandbox runtime |
| `generated/polyfills/` | Pre-bundled polyfills (checked in, generated) |
| `shims/` | The `node:crypto` and Node-globals shims (hand-written source) |
| `polyfills/` | `package.json` + lockfile for the polyfill npm packages |
| `THIRD_PARTY_NOTICES` | Licences of the embedded polyfill packages (generated) |
| `tests/fixtures/corpus/` | Package corpus: `package.json` + `bun.lock`, entries in `server/`, recorded results in `expected.json` |

`cargo build` needs neither npm nor bun: everything embedded is checked in.

The crate lives in the `cli/` Cargo workspace with the CLI, not the root
one: Rolldown enables `serde_json`'s `arbitrary_precision`, which must never
be unified into the server's build (see the root `Cargo.toml`). Commands
below run from the repo root.

## Node built-ins

| Built-in | Becomes |
| --- | --- |
| `crypto` | the host-backed shim (`shims/node-crypto.js`) |
| assert, buffer, console, constants, domain, events, os, path, process, punycode, querystring, stream, string_decoder, timers, tty, url, util, zlib | a polyfill from [`node-stdlib-browser`](https://github.com/niksy/node-stdlib-browser)'s packages |
| `sys` | the `util` polyfill |
| fs, fs/promises, net, http, https | `{}` when a package imports them; a build error from site code |
| child_process, cluster, worker_threads, tls, dgram, http2, dns, module, vm | a build error from site code, with a reason; packages: as the next row |
| anything else (v8, async_hooks, ...) | a package's `require()` stays and throws if it runs; an `import` fails the build |

A package's own `browser` field (e.g. `{"stream": false}`) wins over all of this.
Compared with Bun's browser polyfills, `http` and `https` (stream-http over
fetch, ~50 KB) are dropped: server code uses `fetch`, and site code importing
them is already an error. `zlib` stays: it is pure JS (pako) and works in the
sandbox.

## Commands

```sh
cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler          # fast set: no network, no npm install
```

The corpus test (`tests/corpus.rs`) bundles every corpus entry, runs it in
the Rust sandbox and requires the result recorded in
`tests/fixtures/corpus/expected.json`. The recorded results were taken when
Bun's bundles of the same entries gave identical ones. It is skipped unless
the corpus is installed (Bun is only its package manager here):

```sh
bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus
cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler --test corpus -- --nocapture   # prints a size/time table
CORPUS_RECORD=1 cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler --test corpus  # rewrite expected.json
```

A changed result is a behaviour change for sites using that package: review
the `expected.json` diff before recording it.

## Checked-in artifacts

`examples/regenerate.rs` (over `src/regen.rs`) writes two sets of artifacts:

| Set | Inputs | Outputs |
| --- | --- | --- |
| polyfills | `cli/bundler/polyfills/` (an npm lockfile) | `generated/polyfills/*.js`, `THIRD_PARTY_NOTICES` |
| sandbox runtime | `crates/sandbox/runtime/` (hand-written sources, no packages) | `crates/sandbox/src/js/sandbox-runtime.js` |

The sandbox runtime is built here, not in the server workspace, because the
server must never depend on Rolldown. It imports nothing outside its
directory (the generator refuses a package import), and its `*.lazy.js`
sources are minified with the same oxc and embedded as text. Regenerating the
polyfills needs Node's `npm` (for `npm ci`) and network access to the npm
registry, nothing else; the runtime needs nothing:

```sh
npm ci --prefix cli/bundler/polyfills
cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate      # --check: exit 1 if stale
```

`--polyfills` or `--runtime` limits it to one set. `tests/artifacts.rs` fails
when an artifact is stale: the runtime always, the polyfills when their
packages are installed. The sandbox crate's `tests/artifact.rs` also checks
that the runtime's sources still match the digest recorded in the artifact's
first line.

`cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example bundle -- <project> <entry> [--code]`
bundles one entry, for debugging.

## Upgrading Rolldown

Every `rolldown*` crate is pinned with `=`, as are `oxc_resolver` and the
`oxc_*` crates `src/regen.rs` minifies with (they must match the versions
Rolldown uses). Minor releases of the 1.x crates break small things, so:

1. Bump all `rolldown*` pins in `Cargo.toml` to the same version, and
   `oxc_resolver` and the other `oxc_*` pins to the versions Rolldown now
   requires (`cargo tree --manifest-path cli/Cargo.toml -p singlepage-bundler -i oxc_resolver`,
   and `-i oxc_minifier`).
2. `cargo build --manifest-path cli/Cargo.toml -p singlepage-bundler` and fix API changes. The likely spots
   are the plugin hooks in `src/guard.rs` / `src/regen.rs`,
   `rolldown_plugin::__inner::SharedPluginable` and diagnostics
   (`src/build.rs`).
3. Install the polyfills and the corpus (commands above) and regenerate the artifacts. Review the `generated/` and
   `sandbox-runtime.js` diffs: Rolldown's output changes with upgrades. Run
   the server's tests and conformance suite too, since the runtime changed.
4. Gate: `cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler` with the corpus installed, so the
   artifact and corpus tests run rather than skip. All corpus entries must be
   as recorded (and the known failures still known). Also check
   `cargo clippy --manifest-path cli/Cargo.toml -p singlepage-bundler --all-targets -- -D warnings`.

Upgrading the polyfill packages is the same from step 3, starting with
`npm install --prefix cli/bundler/polyfills <package>@<version>`; check the
licence summary at the top of the regenerated `THIRD_PARTY_NOTICES`.

## Differences from the Bun CLI's bundles

- Site code importing a built-in with no polyfill as `node:x` (e.g.
  `node:v8`, `node:async_hooks`) fails the build; Bun silently makes it `{}`
  (and fails for the unprefixed name).
- Polyfill versions differ (buffer 5 and readable-stream 3 against Bun's
  newer copies; `util` here has a working `format`; `url` is larger).
- Error text: the same `file:line:col: message` / `file: message` shape and
  the same wording for the guard's errors and unresolved imports; parse and
  other errors carry Rolldown's (oxc's) wording.
- `inputs` lists every module Rolldown parsed, including tree-shaken ones
  (more files than Bun's metafile for packages like date-fns), and never the
  embedded polyfills.
- `.jsx` files get the JSX settings of the nearest tsconfig.json /
  jsconfig.json from the entry up to the project root; Bun uses each file's
  nearest one.
