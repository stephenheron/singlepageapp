# Working on single-page

The server is Rust (`crates/server`, `crates/sandbox`); the CLI is a separate
Cargo workspace (`cli/`). Production runs the Rust server since 2026-11-26.
README.md is the user-facing reference; `docs/` holds design notes.

## Before committing

```sh
cargo test --workspace                 # server + sandbox
bun run test:conformance               # black-box HTTP suite against the release binary
bun run test:cli                       # CLI workspace (when cli/ changed)
```

## Commits

- Work on `main`; push to `origin main` only when the user asks. Pushing
  `main` builds a production image (below), so don't push half-done work.
- Subject: one imperative sentence saying what changed and, if it isn't
  obvious, why, e.g. "Stop other sites planting a visitor's identity cookie".
  No prefixes (`feat:`), no trailing period.
- Body: wrapped prose on why and on anything a reader of the diff would miss.
- Never commit `.kamal/secrets`, `.env`, `.singlepage.credentials.json` or
  anything under `sites/`.

## Deploying the server

Deploying changes production: only when the user asks, and confirm first.

1. Commit and push to `main`. `.github/workflows/image.yml` builds the image
   on every push and pushes it tagged with the full commit SHA (~3 min).
2. Wait for it: `gh run watch $(gh run list --workflow image.yml --limit 1 --json databaseId -q '.[0].databaseId') --exit-status`
3. With a clean working tree at that pushed commit:
   ```sh
   set -a; source .kamal/secrets; set +a
   kamal release            # = kamal deploy --skip-push: pull the image for HEAD, health-check /up, swap
   ```
   Kamal picks the image by HEAD's SHA; a dirty tree adds an `_uncommitted`
   suffix and the image isn't found. To deploy another commit's image:
   `kamal deploy --skip-push --version <full sha>`.
4. Verify: `https://$BASE_DOMAIN/` returns 200, and `kamal app logs` shows
   `Listening on`. For anything beyond a trivial change, open the selftest
   site (`examples/selftest`, README there): every check should pass.

Other operations:

- Rollback: `kamal rollback <full sha>` (the registry keeps the last 10 images).
- Caddy (`config/Caddyfile`): `kamal accessory reboot caddy`, not a deploy.
- Fallback without CI: `kamal deploy` builds on the droplet, ~12 min on one
  core; the release build needs the droplet's 2 GB of RAM.
- Sites are not part of a server deploy; their owners deploy them with the
  `singlepage` CLI (`init`, `watch`).

## Infrastructure facts

- One DigitalOcean droplet (2 GB, 1 CPU); `.kamal/secrets` (gitignored) holds
  its address, the domain, and all credentials. Source it before `kamal`.
- Image registry: DigitalOcean Starter tier, 500 MiB. A full registry refuses
  pushes. `.github/workflows/registry-cleanup.yml` prunes it weekly (Mondays).
  Garbage collection makes it read-only for a while (it can wait tens of
  minutes for write tokens to expire); image pushes fail meanwhile.
- The GitHub repo is public. CI reads the registry credentials, server and
  image path from repository secrets so logs mask them; keep it that way.
- Site data lives on the `single_page_sites` volume (`/app/sites`). Back up
  databases with `sqlite3 ".backup"` (docs/storage.md), never a file copy.
- The Bun-era sites (pre-cutover) are backed up locally in
  `~/singlepage-backups/2026-11-26-bun-cutover/` and on the droplet in
  `/root/single-page-bun-sites-2026-11-26`.
