# singlepage-bundler

Bundles a site's `server/` and `cron/` entries into one self-contained ES
module each, with [Rolldown](https://rolldown.rs) embedded as a library. It is
the Rust port of `src/bundle.ts` (`bundleEntry`), for the Rust `singlepage`
CLI. Background: `spikes/rolldown-bundler/FINDINGS.md`.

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
| `src/regen.rs` | Generator for `generated/` and `THIRD_PARTY_NOTICES` |
| `generated/polyfills/` | Pre-bundled polyfills (checked in, generated) |
| `generated/shims/` | `src/bundle-shims.ts`'s shims, extracted (checked in, generated) |
| `polyfills/` | `package.json` + lockfile for the polyfill npm packages |
| `THIRD_PARTY_NOTICES` | Licences of the embedded polyfill packages (generated) |
| `tests/fixtures/corpus/` | Package corpus: `package.json` + `bun.lock`, entries in `server/` |

`cargo build` needs neither npm nor bun: everything embedded is checked in.

The crate lives in the `cli/` Cargo workspace with the CLI, not the root
one: Rolldown enables `serde_json`'s `arbitrary_precision`, which must never
be unified into the server's build (see the root `Cargo.toml`). Commands
below run from the repo root.

## Node built-ins

| Built-in | Becomes |
| --- | --- |
| `crypto` | the host-backed shim (`src/bundle-shims.ts`) |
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

The corpus comparison (`tests/corpus.rs`) bundles every corpus entry with Bun
(`src/bundle.ts`, via `tests/tools/bun-bundle.ts`) and with this crate, runs
both in the Rust sandbox and requires identical results. It is skipped unless
bun is on PATH and the corpus is installed:

```sh
bun install --frozen-lockfile --cwd cli/bundler/tests/fixtures/corpus
cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler --test corpus -- --nocapture   # prints a size/time table
```

`tests/artifacts.rs` fails when `generated/` or `THIRD_PARTY_NOTICES` is
stale. The shims are always checked; the polyfills and notices only when the
polyfill packages are installed. To regenerate:

```sh
npm ci --prefix cli/bundler/polyfills
cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate      # --check: exit 1 if stale
```

`cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example bundle -- <project> <entry> [--code]`
bundles one entry, for debugging.

## Upgrading Rolldown

Every `rolldown*` crate is pinned with `=`, as is `oxc_resolver` (it must match
the version `rolldown_common` uses). Minor releases of the 1.x crates break
small things, so:

1. Bump all `rolldown*` pins in `Cargo.toml` to the same version, and
   `oxc_resolver` to the version that `rolldown_common` now requires
   (`cargo tree --manifest-path cli/Cargo.toml -p singlepage-bundler -i oxc_resolver`).
2. `cargo build --manifest-path cli/Cargo.toml -p singlepage-bundler` and fix API changes. The likely spots
   are the plugin hooks in `src/guard.rs` / `src/regen.rs`,
   `rolldown_plugin::__inner::SharedPluginable` and diagnostics
   (`src/build.rs`).
3. Install the polyfills and corpus (commands above) and regenerate the
   artifacts. Review the `generated/` diff: Rolldown's output changes with
   upgrades.
4. Gate: `cargo test --manifest-path cli/Cargo.toml -p singlepage-bundler` with the corpus installed, so the
   artifact and corpus tests run rather than skip. All corpus entries must be
   `same` (and the known failures still known). Also check
   `cargo clippy --manifest-path cli/Cargo.toml -p singlepage-bundler --all-targets -- -D warnings`.

Upgrading the polyfill packages is the same from step 3, starting with
`npm install --prefix cli/bundler/polyfills <package>@<version>`; check the
licence summary at the top of the regenerated `THIRD_PARTY_NOTICES`.

## Differences from Bun's bundles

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
