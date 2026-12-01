# single-page

A small, multi-tenant web host written in Rust. Each **site**
lives on its own subdomain and gets a static `public/` directory, a sandboxed
server-function runtime, scheduled cron jobs, a per-site key/value store, and
live reload — all from one process, with zero per-site DNS or config.

```
<site>.<BASE_DOMAIN>  ->  sites/<site>/public/   (static files)
                          sites/<site>/server/   (server functions, /__fn/*)
                          sites/<site>/cron/      (scheduled jobs)
                          sites/<site>/data/      (site.sqlite: meta + logs + stats; kv.sqlite: KV)
```

Locally, browsers resolve `*.localhost` to `127.0.0.1` automatically (RFC 6761),
so `http://test-site.localhost:3000` just works.

## Quick start

Build and start the server (needs only a Rust toolchain, 1.88 or newer):

```bash
cargo build --release -p singlepage-server   # produces target/release/singlepage-server
SINGLEPAGE_APP_TOKEN=dev-secret ./target/release/singlepage-server
```

(`cargo run -p singlepage-server` builds and runs a debug build in one step.)

`SINGLEPAGE_APP_TOKEN` is the **admin token** (required — the server refuses to start
without it). It authorizes site creation and deploy-key rotation, nothing else.
The server reads its configuration from its process environment only: it never
loads a `.env` file of its own. To keep settings in a file, export them into the
shell first (`set -a; . ./server.env; set +a`).

Now create and deploy a site with the `singlepage` CLI. Build it once, then work
from your project directory:

```bash
cargo build --release --manifest-path cli/Cargo.toml   # produces cli/target/release/singlepage

mkdir my-site && cd my-site
SINGLEPAGE_APP_TOKEN=dev-secret singlepage init --endpoint http://localhost:3000
singlepage watch                              # uploads to the preview + live-syncs on change
singlepage promote                            # puts the preview live as a release
```

`init` calls the server, creates the site (named after the directory), scaffolds
the dirs, and writes:

- **`singlepage.json`** — endpoint, site name, site URL, the `cron` map, the
  `routes` map ([Routes](#routes)), and `access` when the site is private.
  Synced to the server; carries no secrets.
- **`.singlepage.credentials.json`** — the admin token and this site's **deploy
  key**, gitignored (owner-only permissions) and never synced.
- **Type declarations** — `singlepage.d.ts` (types for server and cron
  handlers: `import type { Handler } from "singlepage"`) and
  `client/inject.d.ts` (types for `import ... from "/__inject.js"`), plus a
  `tsconfig.json` when the project has none. TypeScript won't take a
  `declare module` for a path starting with `/`, so the `tsconfig.json` maps
  `/__inject.js` to its types with `paths`; an existing `tsconfig.json` is
  never changed, and `init` prints the entry to add instead. The two `.d.ts`
  files belong to the CLI and are rewritten by `init` and `regen-docs`.
  Nothing type-checks during `watch`: the types are for editors and `tsc`.
- **An agent guide** — a frontend-focused guide for AI coding agents, installed as
  both a Claude skill (`.claude/skills/singlepage/SKILL.md`) and a vendor-neutral
  `AGENTS.md` block at the project root (the block is updated in place, leaving
  any other content untouched).

Without `--endpoint`, `init` asks for it (default `http://localhost:3000`). The
endpoint must be a host name, not an IP address: sites are served on its
subdomains (`<site>.<host>`), so use `http://localhost:3000` rather than
`http://127.0.0.1:3000` for a local server.

Running `init` again in a project that already has a site doesn't create
another one or touch `singlepage.json`; it only refreshes the agent guide and
the type declarations. A
`singlepage.json` written by hand before the first `init` (say, with a `cron`
map) keeps its keys; `init` adds the endpoint, site and URL.

`init --private` makes a site that only people with its link can open; see
[Private sites](#private-sites).

`watch` deploys to the site's private preview and prints its link (e.g.
`http://preview--my-site.localhost:3000/?__preview=…`). Edit files under
`public/`, `server/`, `cron/` or `client/` and `watch` deploys them; open pages
live-reload (CSS hot-swaps without a full reload). `promote` copies the
preview's code to the live site (e.g. `http://my-site.localhost:3000/`); see
[Previews and releases](#previews-and-releases).

### CLI commands

| Command | What it does |
| --- | --- |
| `singlepage init [--endpoint URL] [--private]` | Create a site (admin token), scaffold `public/ server/ cron/` + a gitignored `.env`, save config + credentials, and install the agent guide (`SKILL.md` + `AGENTS.md`) and the type declarations (`singlepage.d.ts`, `client/inject.d.ts`, and a `tsconfig.json` if there is none). `--private` creates the site private (`"access": "link"`) and prints its link. In an existing project: refresh the agent guide and type declarations only. |
| `singlepage watch [--live]` | Upload the project to the site's preview (with `--live`: to the live site), print the preview link, then watch `public/ server/ cron/ migrations/ client/` + `singlepage.json` + `.env` and sync changes (deploy key). Browser code in `client/` is bundled into `public/` (see [Browser code](#browser-code-client)). New migrations are run on the preview's database once they are uploaded (see [Migrations](#migrations)). `.env` always goes to the site itself (live and preview share it). Stops before uploading if the server has no previews, since it would put the files live. `server/` and `cron/` entries are bundled first (npm packages, shared code, TypeScript; see below). A failed upload or delete is retried on the next pass (every 2 s at most). A missing `public/`, `server/` or `cron/` is skipped, not treated as deleted: its files stay on the server until the directory exists again. |
| `singlepage promote [-m MSG] [-y]` | Show the files the preview would change on live, the migrations it would run on live's database, and any change of access; ask; then run those migrations and put the preview's code live as a new release (deploy key). Refused while the preview has migrations that haven't run on it. Records the git commit (and whether the tree is dirty) when run in a git work tree. A promote that makes the site public asks even with `-y`; one that makes it private prints the link. |
| `singlepage rollback [--to ID] [-y]` | Show the target release and the files that change, warn about live changes no release holds, ask, then restore it as a new release. Default: the release before the current one. Access changes are shown and asked about as for `promote`. |
| `singlepage releases [show ID]` | List the releases, newest first (`*` = live), or one release's files. Says when live has changes no release holds. |
| `singlepage diff A [B]` | The files added, changed and removed between two releases (default B: the current one). |
| `singlepage release [-m MSG]` | Record live as it is as a release (for `watch --live`). |
| `singlepage preview url [--rotate]` | Print the preview's private link; `--rotate` issues a new one, so earlier links and cookies stop working. |
| `singlepage preview reset [--from-live]` | Empty the preview (files, KV, logs, stored files); `--from-live` makes it a copy of live's code, KV, SQL database and stored files. |
| `singlepage preview delete` | Remove the preview. |
| `singlepage access` | Whether live is public or private, its link when private, and whether the local `singlepage.json` asks for something else. |
| `singlepage access link [--rotate]` | Print the private site's link; `--rotate` issues a new one, so earlier links and cookies stop working. |
| `singlepage migrations [--live]` | Where the preview's (or live's) migrations stand: ran, pending, changed since they ran, or deleted after running. |
| `singlepage migrate [--live]` | Run the pending migrations now. `watch` and `promote` do this themselves. |
| `singlepage stats [--days N] [--hourly] [--json]` | Page loads per page and calls, errors (5xx) and average time per server function, summed over the last N UTC days (default 30, at most 90; deploy key). `--hourly` prints one line per hour instead (loads, calls, errors) in the local time zone, for the last N × 24 hours (default 24). `--json` prints the server's response as it is. See [Stats](#stats). |
| `singlepage logs [--live] [-n N] [-f] [--json]` | What server and cron code logged (`console.*`) and the host's messages about the site, oldest first: the preview's, or with `--live` live's (deploy key). `-n` is how many of the newest lines (default 100, at most 1000, all the server keeps); `-f` keeps printing new lines until Ctrl-C; `--json` prints one `{ id, ts, source, level, message }` object per line. |
| `singlepage eval [CODE] [--file PATH] [--live] [--timeout SECS] [--json]` | Run JavaScript on the server with the site's `ctx` and print the value it `return`s as JSON (deploy key). The code (an argument, a file, or stdin) is the body of an async function with `ctx` in scope; `ctx.user` is `null`. Runs against the preview's data, or with `--live` live's; writes are real. Console lines go to stderr, and the site's logs get one line recording the run. A throw or timeout exits non-zero with the message; `--timeout` is 1–60 s (default 30). |
| `singlepage files ls [PREFIX] [-r] [--live] [--json]` | List stored files ([`ctx.files`](#stored-files-ctxfiles)) under `PREFIX`: one level (sub-prefixes shown as `dir/`), or everything with `-r`. The preview's, or with `--live` live's (as for all `files` commands; deploy key). |
| `singlepage files put <LOCAL> <KEY> [--public] [--content-type T] [--live]` | Upload one file, streamed from disk with a `Content-Digest`. A `KEY` ending in `/` gets the file's name appended. Without `--content-type`, re-uploading keeps the stored type (a new key's is guessed). On a site with no preview, the `files` commands without `--live` stop with a hint: they never create the preview (`watch` does). Waits out the server's 503s. |
| `singlepage files get <KEY> [LOCAL] [--live]` | Download one object (default: the key's last segment here; `-` for stdout), via a temp file and rename. |
| `singlepage files rm <KEY>... [-r PREFIX] [-y] [--live]` | Delete objects; `-r PREFIX` deletes everything under a prefix after showing the count and asking. |
| `singlepage files public <KEY> [--off] [--live]` | Make an object public (served from `/__files/<key>`), or private again. |
| `singlepage files sync <DIR> [PREFIX] [--public] [--delete] [--dry-run] [-y] [--live]` | One-way, local to remote: upload files that are new or whose size or SHA-256 differ, 4 at a time (the server's per-slot upload limit), each retried twice; a 503 is waited out for its `Retry-After` without counting as a failure. `--public` makes the uploads public and also makes unchanged private files public; without it, existing flags are kept and new files are private. Symlinks and dotfiles are skipped. Remote objects with no local file stay unless `--delete`, which lists them and asks (`-y` skips the question on the preview; on live it always asks). Exits 1 if any file failed. |
| `singlepage files usage [--live] [--json]` | Bytes and objects used against the slot's quota, and the per-object cap. |
| `singlepage rotate-key` | Issue a new deploy key for the site and save it to the credentials file; the old one stops working. Also how a checkout without the credentials file gets a key. |
| `singlepage regen-docs` | Re-render the agent guide (`SKILL.md` + `AGENTS.md`) from the current binary's template, using the existing project's config, and rewrite the type declarations (`singlepage.d.ts`, `client/inject.d.ts`; a `tsconfig.json` is created only if there is none). Run after upgrading the CLI so a project scaffolded by an older binary picks up the changes. |
| `singlepage delete` | Delete this project's site on the server (admin token, confirmation prompt): deployed files, KV data, logs, cron schedules, and custom domains. Local files stay; the project is unlinked from the site (`site` and `url` are removed from `singlepage.json`, keeping `endpoint`, `cron` and the rest, and the deploy key from the credentials file), so `init` then creates a new site for it. A site that is already gone on the server is unlinked the same way. |
| `singlepage domain add <domain>` | Attach a custom domain (admin token). Prints the DNS record to create, then waits ~1 min for it to resolve here. `--primary` / `--no-primary` override the default (the first domain becomes primary). |
| `singlepage domain list` | Show the site's custom domains with status (`pending` / `active`) and the last DNS check. |
| `singlepage domain verify <domain>` | Re-check a pending domain's DNS now (the server also re-checks every 10 minutes). |
| `singlepage domain primary <domain>` | Make a domain the canonical host (`--none` clears it, stopping redirects). |
| `singlepage domain remove <domain>` | Detach a domain; it stops routing and its cert isn't renewed. |

`singlepage --help` lists the commands and `singlepage <command> --help`
describes one. Admin commands take the admin token from the credentials file,
else from `SINGLEPAGE_APP_TOKEN` in the environment, else ask for it (input
hidden) when run in a terminal; `watch` takes the deploy
key (as do `promote`, `rollback`, `releases`, `preview`, `access`, `migrations`, `migrate`, `stats`, `logs`, `eval` and `files`) from the
credentials file, else `SINGLEPAGE_DEPLOY_KEY`. Only `init` saves
the admin token; `rotate-key` and `delete` change nothing but the deploy key.
The CLI never reads its tokens from `.env` (that file holds the site's own
secrets). Errors go to stderr; the exit code is 0 on success, 1 when a command
fails and 2 for a usage error.

The CLI and server check they speak the same management API: the CLI sends
`Singlepage-Api: <n>` on every request (a request without it counts as 1) and
every `/api/` response carries the server's version in the same header. A
server refuses a CLI older than it supports (400 `this CLI is too old for this
server`); a CLI talking to an older server, e.g. after a server rollback, warns
once that some commands may fail. Bump `API_VERSION` in
`crates/server/src/api.rs` and `cli/singlepage/src/http.rs` together when a
change breaks the contract, and raise `MIN_CLIENT_API_VERSION` when older CLIs
would do the wrong thing rather than merely lack a feature.

## Architecture

### Subdomain routing

`siteFromHost` maps the request `Host` to a site; everything under
`sites/<site>/public/` is served statically. The bare `BASE_DOMAIN` (no
subdomain) serves an apex listing page. A handful of reserved per-site routes sit
in front of static files:

| Route | Purpose |
| --- | --- |
| `/__fn/<name>` | Invoke `server/<name>.js` (`server/index.js` for `/__fn`). A [route](#routes) can put a function at any other path. |
| `/__kv`, `/__kv/<key>` | Per-site key/value store (see below). |
| `/__events` | WebSocket: live reload + KV change stream. |
| `/__files/<key>` | `GET`/`HEAD` a public stored file ([`ctx.files`](#stored-files-ctxfiles)); a private one is a 404. |
| `/__inject.js` | Shared client, auto-injected into every served HTML page. |

A subdomain with no site behind it answers every path (reserved routes and
`/__events` included) with 404 `{"error":"unknown site"}`, before any visitor
identity work: no `sp_uid` cookie is minted for it and no WebSocket is opened.
On an existing site, a visitor without a valid `sp_uid` cookie gets one on
whatever the site answers, error responses included. Over HTTPS the cookie is
named `__Host-sp_uid`, which browsers won't let another site under the same
base domain set; a request carrying the cookie twice is treated as having none.

`/__events` accepts a WebSocket handshake only from a page of the site itself:
when the browser sends `Origin`, its host must be one of the site's hosts
(`<site>.<BASE_DOMAIN>` on any port, or one of its active custom domains), over
http or https; anything else (another site, the apex, `null`) is a 403
`{"error":"origin not allowed"}`. A handshake without `Origin` comes from a
non-browser client, which carries no cross-site risk, and is allowed. Each site
holds at most `SINGLEPAGE_EVENTS_MAX_PER_SITE` sockets (503 beyond) and each
client address at most `SINGLEPAGE_EVENTS_MAX_PER_IP` across all sites (429
beyond); a client message over 64 KiB closes the socket with 1009.

Static files are served for GET and HEAD only (anything else is a 405 with
`Allow: GET, HEAD`). `/dir/` serves `dir/index.html`, and `/dir` redirects to
`/dir/` when that index exists; otherwise `/name` serves `name.html`, so
`public/about.html` is the page at `/about`. The Content-Type comes from the extension
(`mime_guess`, with text types labelled `; charset=utf-8`; unknown extensions
are `application/octet-stream`); nothing is sent as an attachment. Every file
carries a strong `ETag` and `Last-Modified` with `Cache-Control: no-cache`, so
browsers keep a copy but revalidate it (`If-None-Match` / `If-Modified-Since`
answer 304), and a deploy is visible on the next load. Single-range `Range`
requests (with `If-Range`) are honoured on GET. HTML pages (`.html` / `.htm`,
any case) get the client's `<script>` tag inserted before the first `</body>`
(matched case-insensitively) or appended; their length, ETag and ranges are
those of the page as served.

#### Routes

A path that no file in `public/` answers goes to the site's `routes`, a map in
`singlepage.json` from paths to what answers them:

```json
{
  "routes": {
    "/posts/*": "public/posts/index.html",
    "/feed.xml": "server/feed.ts",
    "/latest": { "redirect": "/posts/", "status": 302 }
  }
}
```

- **Paths.** `/latest` matches that path, with or without a trailing slash.
  `/posts/*` matches `/posts` and everything below it, and `/*` every path. An
  exact path wins over a prefix, and a longer prefix over a shorter one. `*`
  is only allowed as a final `/*`. A file in `public/` always wins over a
  route.
- **`"public/<file>"`** serves that file (GET and HEAD) as if it had been asked
  for: `"/*": "public/index.html"` makes every unknown path load the app,
  which reads `location.pathname`. Stats count it as a load of the file.
- **`"server/<name>"`** runs that server function for every method, with the
  request as it came (`req.path` is `/posts/hello`, not `/__fn/...`). The name
  may carry its source extension (`server/feed.ts`). The call is rate-limited
  and counted like a `/__fn` call. When the function answers with an HTML
  document (`text/html` with a `</body>`), the client's `<script>` tag is
  inserted as for a static page, so a server-rendered page live-reloads and
  can use the client; a fragment, or a page that already loads
  `/__inject.js`, is sent as it is. (Through `/__fn` nothing is inserted.)
- **`{ "redirect": "<path or http(s) URL>", "status": 301 }`** answers every
  method with that status (301, 302, 303, 307 or 308; 302 when left out) and
  `Location`, exactly as written.

Paths the server answers itself can't be routed: `/__...`, `/api`, `/up` and
`/internal/allow_domain` (the management API answers `/api/` on every host).
An invalid `routes` map is refused when `singlepage.json` is uploaded, with a
400 that says which route and why. At most 200 routes. A preview uses its own
`singlepage.json`, so routes are tried there before `promote` puts them live.

When nothing answers a GET or HEAD and the site has a `public/404.html`, that
page is sent with status 404 (with the client's tag); otherwise the answer is
the JSON `{"error":"not found"}`.

### Custom domains

A site can also be served on real domains (`shop.example.com`, `example.com`)
alongside its subdomain. Implemented in `domains.rs`; managed with
`singlepage domain …` (admin token — attaching a domain gets a TLS cert issued
for it, so it's an operator decision, not a deploy-key one).

- **DNS-only activation.** A newly attached domain is `pending`. The server
  resolves it (A + AAAA, following CNAMEs) and flips it to `active` once **every**
  address is one of this server's IPs — a stray record at another host would make
  Let's Encrypt validation fail. Checked on `add`, on `verify`, and by a
  background sweep every 10 minutes. An active domain is never demoted by a
  later failed check (a DNS blip shouldn't take a site down); remove it instead.
- **Server IPs** come from resolving `BASE_DOMAIN` (it must point here anyway),
  or from `SINGLEPAGE_PUBLIC_IPS` when set.
- **TLS needs no Caddy changes.** Only active domains route and pass
  `/internal/allow_domain`, so Caddy's on-demand `ask` gate issues a cert on the
  first HTTPS visit and never attempts ACME for a domain that isn't pointed here.
- **Primary domain.** The first domain added becomes the site's primary
  (canonical) host. Once active, page loads (`GET`/`HEAD`) on any other host —
  the subdomain, a `www` alias — 301 to it, so visitors get one URL and one
  `sp_uid` identity. Reserved `/__*` routes answer on every host, so live
  sockets, fn calls, and KV writes keep working mid-migration.
- **DNS records:** a subdomain should `CNAME` to `<site>.<BASE_DOMAIN>` (survives a
  server IP change); a bare domain can't hold a CNAME, so it needs `A`/`AAAA`
  records at the server IP. Cloudflare-proxied ("orange cloud") records resolve
  to Cloudflare, not here, and won't verify — use "DNS only".
- **Storage:** each site's domains live in its backend-only meta table (never in
  the synced `singlepage.json`), indexed in memory for routing.

### Server functions & cron (sandbox)

Files in `server/` and `cron/` run in a **QuickJS sandbox** (one isolate per
`(site, file)`, with per-call deadlines), so site code can't touch the host
filesystem or process. A server function default-exports a handler:

```js
// server/hello.js
export default (req, ctx) => ctx.json({ hello: req.query.name ?? "world" });
```

#### npm packages, shared code and TypeScript (CLI bundling)

`singlepage watch` bundles every `server/` and `cron/` entry file (`.js`, `.mjs`,
`.ts`, `.tsx`, …) before uploading it, with [Rolldown](https://rolldown.rs)
embedded in the CLI (`cli/bundler`). The bundle
is a single self-contained ES module uploaded at the entry's path with a `.js`
extension (`server/hello.ts` → `server/hello.js`), so on the server nothing
changes: the sandbox's module loader just never has an import to follow. That
means server code can:

- `import { z } from "zod"` — packages come from the project's own
  `node_modules` (`bun add` / `npm install` as usual), resolved with browser
  conditions so packages pick their portable builds;
- import shared code from anywhere in the project (`../shared/format.ts`);
- be written in TypeScript;
- import a `.wasm` file (`import wasm from "pkg/file.wasm"`): it is inlined
  into the bundle and the import is its bytes, a `Uint8Array`, ready for
  `WebAssembly.instantiate(wasm, imports)` or a wasm-bindgen package's
  `initWasm(wasm)` (base64 in the bundle, so a 2.4 MB module adds 3.3 MB).

Pure-JS Node built-ins with browser polyfills (`buffer`, `path`, `events`, `util`,
`url`, …) work, and the global `Buffer` is provided when the code uses it.
`node:crypto` is replaced with a small host-backed shim (`cli/bundler/shims/node-crypto.js`):
`createHash`, `createHmac`, `randomBytes`, `randomUUID`, `randomInt`,
`timingSafeEqual`, `KeyObject` (`createSecretKey`, `createPublicKey`,
`createPrivateKey`), and RSA (PKCS#1 v1.5) and ECDSA (P-256, P-384) signatures
through `createSign`/`createVerify`/`sign`/`verify`. So `jsonwebtoken` and
`jose` work for HS*, RS*, ES256 and ES384. Ciphers, key generation,
RSA-PSS, Ed25519 and `pbkdf2`/`scrypt` throw (`docs/host-calls.md`). Site code that
imports the filesystem, processes or sockets (`fs`, `child_process`, `net`,
`http`, `bun:*`, …) fails the build with a reason. A failed build is reported in
the `watch` output and the last good bundle stays live. An entry is rebuilt only
when one of the files it was built from changes, and re-uploaded only when the
bundle's bytes change.

Uploading unbundled files through the API still works: the sandbox follows
relative imports that stay inside the site, and rejects bare, URL, absolute and
outside-the-site imports.

#### Web APIs in the sandbox

QuickJS is a bare engine, so `crates/sandbox/runtime/` adds the web APIs
packages expect. It's bundled ahead of time into a checked-in script
(`crates/sandbox/src/js/sandbox-runtime.js`; see [Development](#development)),
embedded in the server binary and evaluated into every context. All of it is
written for the runtime (no npm polyfills); design and measurements are in
`docs/sandbox-web-apis.md`:

- `DOMException` is the engine's own (quickjs-ng).
- `URL` and `URLSearchParams` are small classes over the `url` crate's WHATWG
  parser (`url.js`, `src/web_url.rs`).
- `Event`, `CustomEvent`, `EventTarget`, `AbortController` and `AbortSignal` are written in
  the runtime (`events.js`, `abort.js`).
- `fetch`, `Headers`, `Request`, `Response`, `structuredClone`,
  `crypto.subtle`, `WebAssembly` and `Intl` are compiled the first time site code
  touches them (`*.lazy.js`), so a context that never uses them doesn't pay
  for them.
- `WebAssembly` runs modules on the `wasmi` interpreter (`src/wasm/`).
- `Intl.Segmenter` uses the `unicode-segmentation` crate (`src/segment.rs`).
- Timers, randomness, hashing, signatures, the network, UTF-8 and base64 are
  host calls (`docs/host-calls.md`). Hashing is host-backed because pure-JS
  hashing in QuickJS is ~250× slower than native (SHA-256 of 1 MB: ~500 ms vs
  2 ms; PBKDF2 at 100k iterations: ~10 s).

The runtime is ~56 KB (minified; 14 KB of it is the WebAssembly API's source,
compiled only when used). A new context builds in ~1.7 ms and idles at
~460 KB; warm calls reuse pooled contexts.

Available, following the web standards:

- `fetch`, `Request`, `Response`, `Headers`: `res.headers.get()`,
  `res.json()` / `text()` / `arrayBuffer()` / `bytes()`, `clone()`,
  `Response.json()` / `redirect()` / `error()`, binary request and response
  bodies, `redirect: "follow" | "manual" | "error"`, `getSetCookie()`, abort
  via `signal`. Headers iterate sorted by name, with repeated values joined by
  `", "` except `Set-Cookie`. Invalid header names or values, a body on GET or
  HEAD, a relative URL or a status outside 200-599 throw. `data:` URLs are
  answered in the sandbox; other schemes than `http` and `https` are refused.
  `ctx.fetch` is the same function.
- `URL` (with `URL.parse` and `URL.canParse`), `URLSearchParams`.
- `TextEncoder`, `TextDecoder` (UTF-8, streaming), `atob`, `btoa`.
- `crypto.getRandomValues`, `crypto.randomUUID`, `crypto.subtle`: `digest`;
  HMAC `importKey`/`exportKey`/`generateKey`/`sign`/`verify`; RSASSA-PKCS1-v1_5
  and ECDSA (P-256, P-384) `importKey` (spki, pkcs8, jwk)/`exportKey`
  (spki, pkcs8)/`sign`/`verify`.
- `setTimeout`/`setInterval` and their `clear*`, `queueMicrotask`,
  `AbortController`/`AbortSignal` (incl. `abort()`, `timeout()` and `any()`),
  `EventTarget`, `Event`, `CustomEvent`, `DOMException`, `structuredClone` (with
  `transfer`), `performance.now`, `FormData` (string fields only).
- `Intl.Segmenter` (`grapheme`, `word`, `sentence`; the default Unicode
  rules for every locale, no dictionary for Chinese, Japanese or Thai words).
  Nothing else on `Intl`.
- `WebAssembly`: `validate`, `compile`, `instantiate`, `compileStreaming` and
  `instantiateStreaming` (from a `Response`), `Module` (`imports`, `exports`,
  `customSections`), `Instance`, `Memory`, `Table`, `Global` and the three
  error classes. Imported JS functions can call back into wasm; i64 is a
  BigInt; traps are `RuntimeError`s. `memory.buffer` shares the wasm memory's
  bytes and is detached when it grows. wasm-bindgen and emscripten output work
  as is: `@resvg/resvg-wasm` renders a 1200×630 SVG to PNG in ~190 ms (Node:
  ~40 ms). Wasm counts against the call's deadline like JS (an infinite wasm
  loop is a timeout), and all memories and tables in a context share a
  128 MiB budget, separate from the JS heap (`SandboxConfig::wasm_memory_limit`):
  past it `memory.grow` returns -1. No threads, SIMD or memory64
  (`docs/sandbox-web-apis.md`).

Not provided: streams (`Response.body` is `null`), `Blob`/`File`, `FormData` as a
request body, and the rest of `crypto.subtle` (ciphers, key derivation,
RSA-PSS, Ed25519, P-521, asymmetric `generateKey`); these throw a clear error. Timers
are capped at the call's deadline: a `setInterval` left running is stopped then,
so a pooled context doesn't stay busy.

- **`req`** — `{ method, path, query, headers, body, bytes }`: the still-encoded
  path, an object of decoded query parameters (last value wins for a repeated
  name), an object of headers (lower-cased names, repeated headers joined with
  `", "`, cookies with `"; "`, values read as UTF-8), the body as text
  (`body`: UTF-8, invalid sequences replaced; empty for GET and HEAD) and the
  exact body bytes (`bytes`, a `Uint8Array`).
- **`ctx`** — `{ kv, sql, console, fetch, json, text, html, redirect, user, env }`. `ctx.fetch`
  (the same function as the global `fetch`) is guarded against SSRF
  (loopback/private/link-local hosts blocked, every redirect re-checked, 5 MB
  response cap); `console` output is captured as logs. `ctx.sql` is the
  site's own SQLite database (below). `ctx.env` exposes the site's secrets
  (below).

What a handler returns becomes the response:

- A `Response`, or a `{ status?, headers?, body }` object (what `ctx.json`,
  `ctx.text`, `ctx.html` and `ctx.redirect` build), is sent as that response.
  So is an object with `status` and `headers` and nothing else, as a response
  without a body. `ctx.redirect(location, status = 302)` sends the visitor to
  a path or URL (301, 302, 303, 307 or 308). `status` must be
  an integer from 200 to 599 (default 200). `headers` is an object
  (`{ "x-a": "1" }`, or `{ "set-cookie": ["a=1", "b=2"] }` for a header sent
  more than once), a list of `[name, value]` pairs, or a `Headers`; values are
  strings or numbers, and names are case-insensitive, so a given
  `Content-Type` replaces the default. A string `body` is sent as is
  (default `text/plain; charset=utf-8`); an `ArrayBuffer` or typed array is
  sent byte for byte (default `application/octet-stream`), as is a
  `Response`'s body; any other value is sent as JSON (default
  `application/json`); `null` or `undefined` is an empty body. Each
  `Set-Cookie` is sent as its own header. 204, 205 and 304 never carry a body.
- Any other value (any other object without `body`, an array, a string, a
  number, `null`) is sent as JSON with `application/json`.
- An invalid status or header is a 500 whose `{"error": ...}` says what was
  wrong; the same message is written to the site's logs.

Cron jobs are `cron/<name>.js`, scheduled from the `cron` map in
`singlepage.json` (`{ "<name>": "<cron expression>" }`) and run with the same
`ctx` and an event `{ job, scheduledAt }`. Schedules are evaluated in **UTC**,
whatever the server's time zone. Expressions have 5 fields (minute, hour,
day of month, month, day of week), or 6 with leading seconds, or 7 with a
trailing year, and support `*`, ranges, lists, steps, month and weekday names,
`L`, `#` and `W`; `?` means `*`; when both day fields are restricted either
may match. Nicknames: `@yearly`/`@annually`, `@monthly`, `@weekly`,
`@daily`/`@midnight`, `@hourly`. An ISO 8601 date-time
(`2030-01-23T09:00:00`, UTC unless it has an offset) runs once. `@reboot` and
lists containing `*` or `?` (`1,*`) are not supported. An invalid or
non-string expression is written to the site's logs and that job is skipped;
a tick is skipped while the job's previous run is still going.

### KV store & visibility classes

One SQLite-backed key/value store per site, reachable two ways:

- **Browser:** `/__kv` (and `ctx`-free client helpers, below).
- **Backend:** `ctx.kv.get/set/remove/keys` inside server/cron code, which always
  has full access.

Each key carries a **visibility class** that gates client (`/__kv`) access and the
event broadcast, while the backend ignores it:

| Class | Client read | Client write | Broadcast to clients |
| --- | --- | --- | --- |
| `private` | ✗ (looks absent — 404) | ✗ (404) | never |
| `readonly` | ✓ | ✗ (403) | ✓ |
| `readwrite` (default) | ✓ | ✓ | ✓ |

The class is **backend-owned** — only server/cron code sets it:

```js
ctx.kv.set("apiKey", secret, { class: "private" });   // backend-only secret
ctx.kv.set("config", data,  { class: "readonly" });   // clients read, backend writes
ctx.kv.set("count", 0);                               // default read-write
ctx.kv.setClass("count", "private");                  // reclassify in place
```

A plain `set` with no class preserves an existing key's class; new keys default
to `readwrite`. Client writes over `/__kv` never set a class. (Implemented in
`crates/server/src/storage/kv_db.rs`; the store is `data/kv.sqlite`, see
`docs/storage.md`.)

Values are JSON. The body of a `PUT /__kv/<key>` (or `/__me/kv/<key>`) must
be a JSON text, else it is a 400 `{"error":"value must be JSON"}`; values over
256 KB are a 413 and writes over a site quota a 507. The text is stored as
sent and returned unchanged, both by `GET` and in the `value` of `kv` event
frames. Deleting a key that doesn't exist succeeds but announces nothing.

### SQL database (`ctx.sql`)

Server and cron code also get a SQLite database of the site's own,
`data/app.sqlite`, created on first use. Browsers can't reach it, and writes
to it are not broadcast: use KV for state pages read or subscribe to, and SQL
for records to query, sort, join and count.

```js
ctx.sql.exec(`CREATE TABLE IF NOT EXISTS notes (
  id INTEGER PRIMARY KEY, body TEXT NOT NULL, at INTEGER NOT NULL)`);
ctx.sql.run("INSERT INTO notes (body, at) VALUES (?, ?)", req.body, Date.now());
ctx.sql.all("SELECT * FROM notes ORDER BY at DESC LIMIT ?", 20); // [{ id, body, at }, ...]
ctx.sql.get("SELECT * FROM notes WHERE id = :id", { id: 1 });   // a row or null
ctx.sql.batch([                                                  // one transaction
  ["UPDATE acct SET bal = bal - ? WHERE id = ?", 5, "a"],
  ["UPDATE acct SET bal = bal + ? WHERE id = ?", 5, "b"],
]);
```

| Call | Returns |
| --- | --- |
| `all(sql, ...params)` | Every row, as objects keyed by column name. |
| `get(sql, ...params)` | The first row, or `null`. |
| `run(sql, ...params)` | `{ changes, lastInsertRowid }`. |
| `exec(script)` | Nothing. Several statements, no parameters, one transaction. |
| `batch([[sql, ...params], ...])` | `[{ rows, changes, lastInsertRowid }]`, all in one transaction. |

- **Parameters:** values after the SQL for `?`, one array of them, or one
  plain object for `:name`/`@name`/`$name`. Every parameter needs a value.
- **Values in:** `null`/`undefined`, booleans (stored as 0/1), numbers,
  BigInts, strings and `Uint8Array`s. Anything else is a `TypeError`:
  `JSON.stringify` objects yourself.
- **Values out:** integers outside JavaScript's safe range come back as
  BigInts, never rounded; blobs come back as `Uint8Array`s.
- **One statement per call** except `exec` and `batch`. `BEGIN`/`COMMIT`
  are refused; `batch` and `exec` are the transactions.
- The schema is the site's: `PRAGMA user_version` is free for its
  migrations. `ATTACH`, `VACUUM`, temporary tables, extensions and other
  pragmas are refused, and foreign keys are enforced.
- **Limits:** the file is capped by `SINGLEPAGE_MAX_SITE_SQL_BYTES` (default
  100 MB). Going over throws `site sql storage limit exceeded`, a 500 from a
  function, like a KV quota. A statement stops at the call's deadline. A
  call returns at most 8 MiB of rows.
- SQL errors are thrown as `Error`s with SQLite's message (`UNIQUE constraint
  failed: users.email`).

The preview has its own database; `preview reset --from-live` copies live's.

#### Migrations

Tables are set up by migrations: SQL files in `migrations/`, named
`<number>_<name>.sql` (`0001_create_notes.sql`), which are part of the
site's code.

```sql
-- migrations/0001_create_notes.sql
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL, at INTEGER NOT NULL);
CREATE INDEX notes_at ON notes (at);
```

- **When they run:** `watch` uploads them and then has the server run the
  pending ones on the preview's database, in number order, printing
  `✓ ran migrations/…` or the SQL error. `promote` runs the preview's pending
  migrations on live's database before it puts the code live. It is refused
  while any migration hasn't run on the preview, and a migration that fails
  on live aborts it with live's code unchanged. `watch --live` runs them on
  live.
- **Once each, in order, all or nothing:** each file runs in its own
  transaction under the same guards as `ctx.sql`. The server records what
  has run, with each file's SHA-256, in the table `_singlepage_migrations`
  inside `app.sqlite`. Site SQL can read that table but not change it.
- **A migration that has run can't change:** an upload that changes one is
  a 409. Add a new migration instead. In the preview, `singlepage preview
  reset --from-live` starts the database again from live's. A new file
  must also be numbered after every migration that has run. A pending
  file, including one that failed, can still be edited.
- **Forward only:** rollback restores code, not schema (like KV data). So
  write migrations the previous release's code still works with: add
  tables and columns first, and remove old ones in a later release.

`singlepage migrations` shows where each one stands; the API is
`GET|POST /api/sites/<name>/migrations?slot=live|preview`.
Design and guards: `docs/sql.md`.

### Stored files (`ctx.files`)

Each site (and its preview) has a file store for data that isn't code:
uploads, generated reports, media. Objects have keys (any string of 1 to
1024 bytes without control characters, `/` included), are private unless
marked public, and live under `data/` next to the databases
(`data/files.sqlite` for the index, `data/objects/` for the bytes).

```js
const info = ctx.files.put("avatars/u1.png", req.bytes, { contentType: "image/png" });
ctx.files.get("avatars/u1.png");                 // { ...info, bytes } or null
ctx.files.list({ prefix: "avatars/", delimiter: "/" }); // { objects, prefixes, next }
ctx.files.setPublic("avatars/u1.png", true);     // now served at ctx.files.url(key)
return ctx.files.response("reports/q3.pdf", { download: "q3.pdf" }); // streams it
```

| Call | Returns |
| --- | --- |
| `put(key, data, { contentType?, public?, ifMatch?, ifNoneMatch? })` | The info `{ key, size, sha256, contentType, public, modified }`. `data` is a `Uint8Array`, an `ArrayBuffer` or a string (UTF-8, `text/plain`); otherwise the type is guessed from the key. `ifNoneMatch: "*"` writes only a new key. Without `contentType`, an overwrite keeps the stored type. |
| `get(key, { offset?, length? })` | `{ ...info, bytes }`, or `null`. |
| `head(key)` / `delete(key)` | The info or `null` / whether it existed. |
| `list({ prefix?, delimiter?, after?, limit? })` | Key order, at most `limit` (default and maximum 1000) entries; pass `next` as `after` for the next page. |
| `copy(from, to, { contentType?, public? })` | The new object's info. A hard link: any size, no new disk. |
| `setPublic(key, public)` | Nothing; throws if there is no such key. |
| `url(key)` | `/__files/<key>`, each segment percent-encoded. |
| `response(key, { status?, headers?, download? })` | Return it from a handler: the server streams the object (Range, ETag), private or not; 404 if missing. |

- **Sizes:** `put` and `get` move at most 16 MiB per call (a `RangeError`
  above it). Bigger objects arrive with `singlepage files put` and leave
  through `response`, `copy` or a ranged `get`.
- **Limits:** per slot `SINGLEPAGE_MAX_SITE_FILES_BYTES` (1 GiB) and
  `SINGLEPAGE_MAX_SITE_FILES_OBJECTS` (100 000); per object
  `SINGLEPAGE_MAX_FILE_OBJECT_BYTES` (256 MiB). Going over throws `site file
  storage limit exceeded (<n> bytes)` (507 from the API). Replaced and
  deleted versions stay on disk for 15 minutes (so reads in progress and
  backups stay consistent); up to the byte quota's worth of them may wait,
  and a write past that is refused (507, `old versions … are still being
  cleaned up; retry in a few minutes`) until the sweep, which runs every
  minute, has removed enough. Writes stop while
  the disk has less than `SINGLEPAGE_MIN_FREE_DISK_BYTES` free (2 GiB).
- **Serving:** `GET`/`HEAD /__files/<key>` serves public objects only (a
  private one is a 404), after the preview and access gates. Every object
  is served as if it might be hostile: the stored `Content-Type` with
  `nosniff`, `Content-Security-Policy: sandbox; default-src 'none'`, and
  `Content-Disposition: attachment` unless it is a raster image, audio,
  video, PDF or plain text. HTML and SVG never render there; put pages in
  `public/`. Keys with `.` or `..` segments can't be reached through
  `/__files` (URLs are normalised); `response` serves them.
- Stored files are data, like KV and SQL: releases, `promote` and
  `rollback` don't touch them. The preview has its own store;
  `preview reset --from-live` links live's objects into it (no extra disk).

`singlepage files` manages them from the command line (below). Design:
`docs/file-storage.md`.

### Secrets (`.env` → `ctx.env`)

API keys and other secrets live in a `.env` file at the project root, created
(and gitignored) by `singlepage init`. It's a standard dotenv file:

```
OPENAI_API_KEY=sk-...
```

`watch` syncs it to the server — stored at the site root, **outside `public/`**,
so it is never served or broadcast — and it's exposed to `server/` and `cron/`
code as a read-only object `ctx.env` (`ctx.env.OPENAI_API_KEY`). The site's
preview reads the same file, with `SINGLEPAGE_PREVIEW=1` added. Values are
re-read per run, so an edited/re-synced `.env` takes effect on the next call
without a restart. Keep only **site** secrets here; `SINGLEPAGE_*` operator
tokens must not go in `.env` (the CLI refuses to sync a `.env` containing them,
since it would leak them into site-readable `ctx.env`, and also one that isn't
valid dotenv syntax). Implemented in `env.rs`.

The syntax is dotenv's as the `dotenvy` crate reads it: `NAME=value` lines,
optional `export`, `#` comments, `'single'` quotes (literal) and `"double"`
quotes (`\n`, `\"`, `\\` escapes; may span lines). There is **no `$VAR`
expansion**: the server takes every `$` literally, so a value can never pull
in the server's own environment. Since dotenv tools usually expand `$` outside
single quotes, the CLI refuses to sync a `.env` where that would make a
difference; single-quote such values (`PASSWORD='pa$$word'`). A file the
server can't parse gives the site an empty `ctx.env`.

### Browser code (`client/`)

A project may have a `client/` directory of browser code. `singlepage watch`
bundles each source file directly in it (`.js`, `.mjs`, `.jsx`, `.ts`, `.mts`,
`.tsx`) with the same embedded Rolldown and uploads the result under
`public/`: `client/app.tsx` becomes `public/app.js`, which a page loads with
`<script type="module" src="/app.js"></script>`. So browser code can be
written in TypeScript and JSX, import npm packages from the project's
`node_modules` and shared code from anywhere in the project, and the server
still only serves static files.

- **Entries.** Only the files directly in `client/` are entries; files in its
  subdirectories (`client/parts/button.tsx`) are what the entries import.
  Each entry is one self-contained ES module (no code splitting), so two
  entries that import the same package each carry a copy. Nothing in
  `client/` is uploaded as it is.
- **JSX** follows the project's `tsconfig.json` or `jsconfig.json` (`jsx`,
  `jsxImportSource`, `jsxFactory`), so Preact or Solid work by configuration.
  Without one it compiles to React's automatic runtime (`react/jsx-runtime`).
- **URL imports stay.** An import of an absolute path or an `http(s)` URL is
  left for the browser, so `import { kv } from "/__inject.js"` works.
- **Node built-ins.** Those with a browser polyfill (`buffer`, `path`,
  `events`, `util`, …) work. A package importing another one gets an empty
  module; the site's own code importing one fails the build with a reason.
  `process.env.NODE_ENV` is `"production"`.
- **Types.** `client/inject.d.ts` types the `/__inject.js` import, and the
  bundler treats an import of the types-only module `singlepage` as empty.
- **Not done:** minification, source maps (the bundle is readable as it is),
  stylesheet imports (a build error: keep CSS in `public/`), type checking
  and component hot reload (a change reloads the page, like any `public/`
  file).

Builds behave as for server code: a failed build is reported by `watch` and
the last good bundle stays on the server, and an entry is rebuilt only when a
file it was built from changes. An entry whose bundle would land on a file
that exists in `public/` (`client/app.ts` and `public/app.js`) is reported
and not built. Deleting an entry deletes its bundle. `client/` is optional.

### Client (`/__inject.js`)

Every served HTML page gets a `<script type="module">` for the shared client,
which connects the event stream and exposes:

```js
import { kv, fn } from "/__inject.js";

await kv.set("count", 1);
await kv.get("count");
kv.on("count", ({ value }) => render(value));   // server-filtered subscription
kv.subscribe("room:*", handler);                // prefix; "*" = everything

await fn.get("hello", { name: "ada" });         // GET  /__fn/hello?name=ada
await fn.post("users", { email });              // POST /__fn/users
```

KV subscriptions are filtered **server-side**: the page sends the union of its
patterns over the WebSocket and only matching changes are delivered (private keys
never are).

### Previews and releases

Each site has one **preview**: `preview--<name>.<BASE_DOMAIN>`, served from
`sites/<name>/preview/`. Uploads with `slot=preview` go there; `watch` uses it
by default.

- **Private.** A preview is served only to holders of its link
  (`POST /api/sites/<name>/preview/link`). The link's `?__preview=<token>` is
  swapped for an HttpOnly cookie (`sp_preview`, `__Host-sp_preview` on HTTPS)
  by a redirect to the same URL without it; any other request gets a 401. The
  token is an HMAC of the site name and a rotation counter, so nothing secret
  is stored and rotating invalidates every earlier link and cookie. Every
  preview response is `X-Robots-Tag: noindex`.
- **Separate runtime.** The preview has its own KV, SQL database and logs (in
  `preview/data/`), event sockets, sandbox contexts and visitor identities.
  Cron never runs there (jobs would run twice), and custom domains never
  serve it.
- **Shared secrets.** The preview reads the site's `.env`, plus
  `SINGLEPAGE_PREVIEW=1`, which live never sees. `.env` can't be uploaded to
  the preview, so promoting can never copy preview secrets over live's.

**Releases** are numbered versions of a site's code: `public/`, `server/`,
`cron/` and `singlepage.json`. KV data and `.env` are never versioned.
`promote` records the preview as a release and swaps it into live;
`rollback` restores a kept release as a new one (history is append-only, so
rolling back twice undoes the first). The first promote on a site first
records live as a `baseline`. Releases are stored in `sites/<name>/.releases/`
as content-addressed files (hard links where the filesystem allows) and one
JSON manifest each; the newest 10 are kept, and the archive is capped by
`SINGLEPAGE_RELEASE_STORAGE_BYTES`. Uploads straight to live (`watch --live`)
don't create releases; the release list reports them as `liveDirty`, and
`POST /api/sites/<name>/releases` records live as it is. Implemented in
`preview.rs` and `releases.rs`; the design is in `docs/preview-slots.md`.

### Private sites

`"access": "link"` in live's `singlepage.json` puts the live site behind a
link, the way a preview is. `"public"`, or no `access`, is the default.

- **The gate.** A link from `POST /api/sites/<name>/access/link` (or
  `singlepage access`) carries `?__access=<token>`, which a redirect swaps for
  an HttpOnly cookie (`sp_access`, `__Host-sp_access` on HTTPS).
  `Authorization: Bearer <token>` gets in too, for scripts. Anything else gets
  a 401: a short page for browsers that says nothing about the site, the JSON
  error otherwise. The gate covers every path, `/__fn`, `/__kv`, `/__me` and
  the `/__events` handshake included, so a private site can't receive
  webhooks.
- **Shipped with the code.** The setting is part of each release, so
  `promote`, `rollback` and `watch --live` change it (the CLI shows the change,
  and asks even with `-y` before making a site public). A preview's own
  `access` never affects live. `init --private` creates the site with the
  setting already on live, so it is never public, even briefly.
- **Links.** The token is an HMAC of the site name and a rotation counter kept
  in the site's meta, not in the file, so a rollback never brings back a link
  that was rotated away. Going from public to private also rotates it. With
  an active primary custom domain the link is on that domain; on the
  subdomain, the canonical redirect keeps the token, so the cookie is set on
  the host the visitor stays on.
- **Fails closed.** Uploading an unknown `access` value is a 400. A live
  `singlepage.json` that isn't a JSON object makes the site private.
- **Unlisted and uncached.** Private sites are left off the apex page. Every
  response is `X-Robots-Tag: noindex`, and its `Cache-Control` gets `private`
  (`public` is dropped).

Implemented in `access.rs` and `link_gate.rs` (the gate shared with
previews); the design is in `docs/private-sites.md`.

### Stats

The server counts, per site and per hour (UTC):

- **page loads**: GETs of an HTML page under `public/` answered 200 or 304
  (a revalidated page was still shown), named by the file
  (`index.html`, `about/index.html`). HEAD, redirects, 404s and other files
  (CSS, images, scripts) aren't counted.
- **function calls**: requests to `/__fn/...` whose module exists, named by
  its path (`server/api/checkout.js`), with how many failed (answered 5xx: a
  throw, a timeout, an invalid response, or a 5xx the handler returned) and
  their total wall time (waiting for a sandbox, the run and its outbound
  fetches). A 404 for a missing module and a rate-limited 429 aren't calls.

Page loads mean **pages served, bots and crawlers included**: counting
happens on the server, which can't tell a person from a crawler, and nothing
about the visitor (no cookie, IP or user agent) is recorded. The preview's
traffic isn't counted. Names that don't exist are never counted, and an hour
keeps at most 500 names per kind (more go to one `(other)` row). Rows are kept
for 90 days.

Counts are kept in memory and written to the site's `site.sqlite` every 10
seconds, on shutdown, and before the stats API answers; a crash loses at most
the last 10 seconds. Read them with `singlepage stats` or
`GET /api/sites/<name>/stats`. Implemented in `stats.rs`; the design is in
`docs/analytics.md`.

### Deploy keys & isolation

Two secret types, strictly scoped:

- **Admin token** (`SINGLEPAGE_APP_TOKEN`) — site creation (`POST /api/sites`),
  site deletion, and deploy-key rotation only. It **cannot** write files.
- **Per-site deploy key** — file uploads/deletes for one site
  (`PUT/DELETE /api/sites/<name>/files`), its preview, promote, rollback,
  releases and stats. Site A's key can't touch site B. Only
  the SHA-256 hash is stored server-side; the raw key is shown once on issue.

## API & configuration reference

### Management API (`/api/*`, host-agnostic)

| Method & path | Auth | Purpose |
| --- | --- | --- |
| `POST /api/sites` | admin token | Create a site `{ name, access? }` (`access`: `"public"` or `"link"`, written to live's `singlepage.json` before the site is reachable); returns `{ name, url, deployKey }` (key shown once; `url` is `<scheme>://<name>.<BASE_DOMAIN>[:port]/`, with the port the request came in on). |
| `POST /api/sites/<name>/deploy-key` | admin token | Rotate (or first-issue) the site's deploy key. |
| `DELETE /api/sites/<name>` | admin token | Delete the site: stops cron, closes live sockets, releases its custom domains, removes all files + KV + logs + stored files. Irreversible. |
| `GET /api/sites/<name>/domains` | admin token | List the site's custom domains. |
| `POST /api/sites/<name>/domains` | admin token | Attach `{ domain, primary? }` and check its DNS once; returns `{ domain, check }`. 409 if another site has it. |
| `POST /api/sites/<name>/domains/<domain>/verify` | admin token | Re-check DNS; activates the domain when it points here. |
| `PATCH /api/sites/<name>/domains/<domain>` | admin token | `{ primary: true }` makes it the canonical host; `{ primary: false }` on the primary clears it. |
| `DELETE /api/sites/<name>/domains/<domain>` | admin token | Detach the domain. |
| `PUT /api/sites/<name>/files?path=<rel>[&slot=preview]` | deploy key | Upload a file under `public/`, `server/`, `cron/`, `migrations/` (`<number>_<name>.sql`, UTF-8, one level; 409 if it changes a migration that has run), `singlepage.json`, or `.env` (live only). `slot=preview` writes to the preview, creating it. |
| `DELETE /api/sites/<name>/files?path=<rel>[&slot=preview]` | deploy key | Delete a file. |
| `POST /api/sites/<name>/preview/link` | deploy key | `{ rotate? }` → `{ url }`: the preview's private link. |
| `POST /api/sites/<name>/preview/reset` | deploy key | `{ fromLive? }`: empty the preview, or make it a copy of live's code, KV, SQL database and stored files. |
| `DELETE /api/sites/<name>/preview` | deploy key | Remove the preview. |
| `POST /api/sites/<name>/promote` | deploy key | `{ message?, git?: { commit, dirty }, dryRun? }` → `{ release, changes, access: { before, after }, migrations }` (`migrations`: the files run, or with `dryRun` to be run, on live first). 409 without a preview or while the preview has migrations that haven't run on it, 400 when a migration fails on live (nothing is promoted), 507 over the release storage cap. |
| `GET /api/sites/<name>/migrations[?slot=live\|preview]` | deploy key | `{ migrations: [{ name, state, appliedAt? }] }`; `state` is `applied`, `pending`, `changed` or `missing`. Default slot: live. |
| `POST /api/sites/<name>/migrations[?slot=live\|preview]` | deploy key | Run the slot's pending migrations in order: `{ applied, migrations }`. 400 `{ error, applied }` when one fails (`applied` ran before it), 409 when a file that ran has changed or a new one is numbered before one that ran. |
| `POST /api/sites/<name>/rollback` | deploy key | `{ to?, dryRun? }` → `{ release, target, changes, access: { before, after } }`. 409 with no earlier release, 404 for an unknown one. |
| `GET /api/sites/<name>/access` | deploy key | `{ mode }`: `public` or `link`, as live is serving it. |
| `POST /api/sites/<name>/access/link` | deploy key | `{ rotate? }` → `{ url }`: the private site's link (on the primary custom domain if there is one). 409 when live is public. |
| `GET /api/sites/<name>/releases` | deploy key | `{ current, liveDirty, releases }`, newest first. |
| `POST /api/sites/<name>/releases` | deploy key | `{ message?, git? }`: record live as it is (201). |
| `GET /api/sites/<name>/releases/<id>` | deploy key | One release's manifest (`files`: path → `{ sha256, size }`). |
| `GET /api/sites/<name>/logs[?slot=live\|preview&after=<id>&limit=100]` | deploy key | `{ logs: [{ id, ts, source, level, message }] }`, oldest first (`ts`: epoch ms). Without `after`, the newest `limit` lines (1–1000, default 100); with it, the first `limit` lines whose `id` is greater, for polling. An `after` past the newest line (the logs were emptied since, e.g. by a preview reset) counts as none. Default slot: live; 409 for `slot=preview` without a preview. |
| `POST /api/sites/<name>/eval[?slot=live\|preview]` | deploy key | `{ code, timeoutMs? }` → `{ result, logs: [{ level, message }], ms }`, or `{ error, timeout, logs, ms }` when the code throws or runs out of time (still a 200). `code` (at most 1 MiB) is the body of an async function with `ctx` in scope (`ctx.user` is `null`); `result` is the JSON of what it returns. It runs in a sandbox context of its own, with a server function's limits, for `timeoutMs` (1–60000, default 30000). Console lines come back in `logs`, not the site's logs, which get one `eval` line per run. A deploy key can already deploy and call code, so this grants nothing new. Default slot: live; 409 for `slot=preview` without a preview. |
| `GET /api/sites/<name>/objects[?slot=&prefix=&delimiter=&after=&limit=]` | deploy key | Stored files: `{ objects: [{ key, size, sha256, contentType, public, modified }], prefixes, next }` in key order, at most `limit` (1–1000, default 1000) entries counting both lists. With a `delimiter`, keys continuing past it after `prefix` roll up into `prefixes`; pass `next` as `after`. Default slot: live (as for all `objects` routes). |
| `GET /api/sites/<name>/objects/usage[?slot=]` | deploy key | `{ bytes, objects, garbageBytes, maxBytes, maxObjects, maxObjectBytes, maxGarbageBytes }`; `garbageBytes` is replaced and deleted versions still on disk. |
| `PUT /api/sites/<name>/objects/object?key=<key>[&public=true\|false&slot=]` | deploy key | Store the body (not subject to `SINGLEPAGE_MAX_BODY_BYTES`; the per-object cap applies). `Content-Length` required (411); `Content-Type` stored (without one, an overwrite keeps the stored type and a new key's is guessed from the key); `Content-Digest: sha-256=:<base64>:`, `If-Match` and `If-None-Match: *` honoured. Answers the info. 412 for a failed precondition, 413 over the per-object cap, 507 over a quota or the disk floor, 503 (with `Retry-After`) when too many uploads are running, 408 for a stalled body. Every objects route answers 409 for `slot=preview` on a site without a preview: they never create one. |
| `GET\|HEAD /api/sites/<name>/objects/object?key=` | deploy key | The bytes, private or public, with `ETag`, `Last-Modified`, `Singlepage-Public` and the `/__files` serving headers; one `Range`, and conditional requests. 404 `no such object`. |
| `PATCH /api/sites/<name>/objects/object?key=` | deploy key | `{ public?, contentType? }` → the info. |
| `DELETE /api/sites/<name>/objects/object?key=` | deploy key | `{ ok, deleted }`. |
| `GET /api/sites/<name>/stats[?days=30&by=day]` | deploy key | Page loads and function calls ([Stats](#stats)) for the last `days` UTC days, today included (1–90, default 30): `{ from, to, rows }`, `from`/`to` being the window's first and last day. Each row is `{ day, kind, name, calls, errors, total_ms }` (`kind` is `page` or `fn`; pages have `errors` and `total_ms` 0), summed per UTC day; with `by=hour`, one row per hour as stored, with `hour` (`2026-11-26T14:00Z`) in place of `day`. Average time is `total_ms / calls`. |

All auth is `Authorization: Bearer <token>` (the scheme is case-insensitive).
Upload paths are allow-listed and guarded against traversal.

Every error the server produces, on the API and on site hosts alike, is
`application/json` with the body `{"error":"<message>"}` (for example
`{"error":"not found"}`, `{"error":"unknown site"}`). Malformed requests (no or
an invalid `Host`, bad percent-encoding, a NUL byte in a path) are 400s; an
unexpected failure inside the server is a 500 `{"error":"internal error"}` with
the details in the server log. `/up` (GET or HEAD) and
`/internal/allow_domain` answer a plain-text `ok`.

### Environment variables

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_APP_TOKEN` | — (required) | Admin token (server; the CLI's fallback when the credentials file has none). |
| `SINGLEPAGE_DEPLOY_KEY` | — | Fallback deploy key for the CLI (the credentials file wins). |
| `PORT` | `3000` | Listen port. |
| `BASE_DOMAIN` | `localhost` | Apex domain; sites are `<site>.<BASE_DOMAIN>`. |
| `SINGLEPAGE_PUBLIC_IPS` | resolved from `BASE_DOMAIN` | Comma-separated public IPs custom domains must resolve to before activating. Compared as parsed addresses (any IPv6 spelling, IPv4-mapped as IPv4); an entry that isn't an IP stops the server. |

All of the following are **optional** — sensible defaults ship in the code, and
these only need setting to tune the shared-host limits.

**Body-size cap** (host-memory backstop)

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_MAX_BODY_BYTES` | `26214400` (25 MB) | Max request body for any route; must clear your largest deploy asset. |

**Per-site storage quota** (enforced on every KV write). A site's own keys and
its visitors' keys (`user:*`) are separate pools, so visitors' saved data
can't crowd out the site's shared data. Browsers can still create shared keys
through `/__kv`, so the split doesn't stop someone filling the site pool.
Sizes are UTF-8 bytes of keys plus values.

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_MAX_SITE_KV_BYTES` | `104857600` (100 MB) | Max bytes of the site's own keys (everything outside `user:*`). |
| `SINGLEPAGE_MAX_SITE_KV_ROWS` | `100000` | Max number of the site's own keys. |
| `SINGLEPAGE_MAX_USER_POOL_KV_BYTES` | `104857600` (100 MB) | Max bytes of all visitors' keys together. |
| `SINGLEPAGE_MAX_USER_POOL_KV_ROWS` | `100000` | Max number of all visitors' keys together. |
| `SINGLEPAGE_RELEASE_STORAGE_BYTES` | `209715200` (200 MB) | Max bytes of a site's release archive (`.releases/objects/`); a promote or snapshot past it is a 507. |
| `SINGLEPAGE_MAX_USER_KV_KEYS` | `100` | Max keys per anonymous user (`user:<id>:*`). |
| `SINGLEPAGE_MAX_USER_KV_BYTES` | `1048576` (1 MB) | Max bytes per anonymous user. |
| `SINGLEPAGE_MAX_SITE_SQL_BYTES` | `104857600` (100 MB) | Max size of a site's `ctx.sql` database file (`data/app.sqlite`), indexes and free pages included. |
| `SINGLEPAGE_MAX_SITE_FILES_BYTES` | `1073741824` (1 GiB) | Max bytes of stored files (`ctx.files`) per slot (live and preview each). |
| `SINGLEPAGE_MAX_SITE_FILES_OBJECTS` | `100000` | Max stored files per slot. |
| `SINGLEPAGE_MAX_FILE_OBJECT_BYTES` | `268435456` (256 MiB) | Max size of one stored file. Object uploads are exempt from `SINGLEPAGE_MAX_BODY_BYTES`; this caps them instead. |
| `SINGLEPAGE_MIN_FREE_DISK_BYTES` | `2147483648` (2 GiB) | Stored-file writes are refused (507 `server disk full`) when the sites volume would have less than this free. `0` turns the check off. |

**Per-client rate limits** (token bucket on the expensive/writable routes)

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_RL_FN_RPS` | `20` | Sustained requests/sec per client for `/__fn/*`. |
| `SINGLEPAGE_RL_FN_BURST` | `100` | Burst allowance for `/__fn/*`. |
| `SINGLEPAGE_RL_WRITE_RPS` | `20` | Sustained requests/sec per client for `/__kv` + `/__me/kv` writes. |
| `SINGLEPAGE_RL_WRITE_BURST` | `60` | Burst allowance for those writes. |

**Event stream** (`/__events` WebSockets)

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_EVENTS_MAX_PER_SITE` | `1000` | Open sockets per site; further handshakes get 503. |
| `SINGLEPAGE_EVENTS_MAX_PER_IP` | `256` | Open sockets per client address, across all sites; further handshakes get 429. |

**Reverse proxies** (who the client is)

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_TRUSTED_PROXIES` | `127.0.0.0/8,::1/128,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7` | Comma-separated IPs or CIDR ranges whose `X-Forwarded-For` / `X-Forwarded-Proto` are believed. Empty trusts nobody. |

A request's client address (the rate-limit key) is the TCP peer, unless the
peer is a trusted proxy: then `X-Forwarded-For` is read from the right, past
every trusted hop, and the first untrusted address is the client (the leftmost
if all are trusted; an entry that isn't an address stops the walk). Addresses
are compared parsed, so `2001:DB8::1` and `2001:db8:0::1` are one client and an
IPv4-mapped address is its IPv4 form. `X-Forwarded-Proto: https` (which sets
the cookie's `Secure` flag and the scheme of URLs the server builds) is
likewise only believed from a trusted peer. The default covers the Kamal
deployment (Caddy → kamal-proxy → app over loopback and the Docker network) and
is safe without a proxy: a client on the public internet is never in those
ranges, so it can't pick its own address. If the server is reachable directly
from a private network you don't control, narrow the list to the proxy's
address.

**Sandbox capacity**

| Var | Default | Purpose |
| --- | --- | --- |
| `SINGLEPAGE_MAX_CONTEXTS` | sized from memory (8–256) | Max sandbox contexts (one thread each) across all sites; a positive integer, may exceed 256. By default half the memory detected at startup (cgroup limit or RAM, Linux only) is divided by 16 MiB per context, clamped to 8–256; 256 when memory is unknown. |

The per-value KV cap (256 KB) is a fixed constant (`MAX_KV_VALUE_BYTES`), not
env-tunable.

Values are validated at startup: byte counts, key counts, bursts and the port
are plain decimal integers, the `_RPS` rates are positive numbers (`0.5` is
fine), and a value that doesn't parse or is out of range stops the server with
a message naming the variable (for example
`SINGLEPAGE_RL_FN_RPS="abc" is invalid: expected a positive number of requests per second`).

The server reads these from its process environment only (it doesn't load a
`.env` file of its own).

## Development

The repo holds two Cargo workspaces: the server (`Cargo.toml`: `crates/server`,
`crates/sandbox`) and the CLI (`cli/Cargo.toml`: `cli/singlepage`,
`cli/bundler`). They are separate because the CLI's Rolldown changes how
`serde_json` handles numbers when compiled into the same build as the server.
Building either needs only Cargo: every JavaScript file they embed is checked
in. Layout and background: `docs/rust-rewrite.md`.

| Command | What it does |
| --- | --- |
| `cargo test --workspace` | Server and sandbox tests. |
| `cargo build --release -p singlepage-server` | Build the server (`target/release/singlepage-server`). |
| `cargo build --release --manifest-path cli/Cargo.toml` | Build the CLI (`cli/target/release/singlepage`); also `bun run build:cli`. |
| `cargo test --manifest-path cli/Cargo.toml --workspace` | CLI and bundler tests; the end-to-end ones use the release server above (`bun run test:cli` builds it first). |
| `bun run test:conformance` | Build the release server and run the black-box HTTP suite in `conformance/` against it (`bun install` once first). |

[Bun](https://bun.com) is a development tool only: it runs the conformance
suite and installs the bundler's package corpus
(`cli/bundler/README.md`). Nothing built or shipped needs it.

**Embedded JavaScript.** The sandbox runtime
(`crates/sandbox/src/js/sandbox-runtime.js`, from the hand-written sources in
`crates/sandbox/runtime/`, no npm packages) and the bundler's Node polyfills
(`cli/bundler/generated/`, from pinned npm packages, with their
`THIRD_PARTY_NOTICES`) are built with the CLI's embedded Rolldown and checked
in. After changing `crates/sandbox/runtime/`, regenerate the runtime (needs
nothing installed):

```sh
cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate -- --runtime
```

After changing a polyfill pin, regenerate everything (needs `npm` and the npm
registry):

```sh
npm ci --prefix cli/bundler/polyfills
cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example regenerate
```

A test fails if the runtime's sources change without regenerating it.

The runtime's web APIs are also checked against vendored web-platform-tests
(`crates/sandbox/tests/wpt/`), with pass counts and known failures in
`docs/sandbox-web-apis.md`.

### Deploying (self-hosting)

Deploys use [Kamal](https://kamal-deploy.org), building the image from
`Dockerfile` (a Rust build stage and a slim Debian runtime running as UID 1000;
no Bun or npm). `config/deploy.yml` is fully
env-driven — nothing about the host, registry, or domain is hardcoded — so a
fresh checkout only needs your own values. Any Docker host + OCI registry works
(DigitalOcean, Docker Hub, GHCR, ECR, …).

First time:

```sh
cp .kamal/secrets.sample .kamal/secrets   # gitignored; fill in your values
set -a; source .kamal/secrets; set +a     # load config into your shell env
kamal setup                               # provisions + first deploy
```

Every deploy after that (the `source` step is needed once per new shell):

```sh
set -a; source .kamal/secrets; set +a
kamal release      # deploy the image CI built for HEAD (seconds)
```

CI (`.github/workflows/image.yml`) builds the image on every push to `main`
and pushes it tagged with the commit SHA; it needs the
`KAMAL_REGISTRY_USERNAME`, `KAMAL_REGISTRY_PASSWORD`,
`SINGLEPAGE_REGISTRY_SERVER` and `SINGLEPAGE_IMAGE` repository secrets. Push,
wait for the workflow, then `kamal release` (`kamal deploy --skip-push`), with
a clean working tree at the pushed commit. Without CI, `kamal deploy` builds
on the server instead: about 12 minutes on one core, and the release build
needs 2 GB of RAM.

`.kamal/secrets` holds two kinds of keys: registry/app secrets that Kamal
resolves itself, and deployment config that `deploy.yml` reads via ERB from the
shell env (hence the `source` step). Required: `SINGLEPAGE_REGISTRY_SERVER`,
`SINGLEPAGE_IMAGE`, `SINGLEPAGE_SERVER_IP`, `BASE_DOMAIN`, `ACME_EMAIL`,
`KAMAL_REGISTRY_USERNAME`/`PASSWORD`, `SINGLEPAGE_APP_TOKEN`. Optional:
`SINGLEPAGE_SERVER_USER` (default `root`), `SINGLEPAGE_SERVER_ARCH` (default
`amd64`). See `.kamal/secrets.sample` for the annotated list.

DNS: point both `BASE_DOMAIN` and the wildcard `*.BASE_DOMAIN` at the server
(`A`, plus `AAAA` if it has IPv6). The wildcard is what lets new sites work with
no per-site DNS; the apex record is also how the server learns its own IPs for
custom-domain activation (unless `SINGLEPAGE_PUBLIC_IPS` is set). Keep them
unproxied ("DNS only") if you use Cloudflare. Caddy changes (`config/Caddyfile`)
ship with `kamal accessory reboot caddy`, not `kamal deploy`.

Data: everything a site has lives under `sites/<site>/` on the
`single_page_sites` volume, its state in two SQLite files in WAL mode,
`data/site.sqlite` (deploy-key hash, custom domains, logs, stats) and
`data/kv.sqlite` (KV). Back them up with `sqlite3 <file> ".backup <copy>"` (or
`VACUUM INTO`) while the server runs, not with a plain file copy. A file at an
earlier schema version is upgraded in place the first time the server opens it
(each step in one transaction); one whose version it doesn't know is refused
rather than read. An image from before an upgrade refuses the upgraded files,
so a schema change ships after a server that already accepts the new version,
and a rollback must not go further back than that (`docs/storage.md`).
`docs/storage.md` has the layout, pragmas and transaction rules.

---

See `IDEAS.md` for the roadmap and design notes.
```
