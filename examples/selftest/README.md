# selftest

A Single Page site that checks every platform feature end to end against a
real server: static files, the injected client, KV and its visibility
classes, live updates, per-visitor identity and storage, server functions
(request shape, every return form, errors, `.env`, outbound fetch and the
SSRF guard, the sandbox's web and node APIs, bundled TypeScript, shared code
and npm packages), that logs never reach pages, cron, `ctx.sql` with its migrations
(`migrations/`), stored files (`ctx.files`, `/__files`, `ctx.files.response`),
and rate limits.

## Set up

```sh
cd examples/selftest
cp .env.example .env          # the values server/env.js checks for
npm install                   # the npm package server/webapi.ts imports
singlepage init               # creates the site (needs the admin token)
singlepage watch              # deploys; leave it running for live reload
```

## Run

- **In the page:** open the site. It runs every check on load (about 30 s;
  the cron checks wait for a tick) and shows each result. **Run again** reruns
  them. Automation can read `window.selftest` (`{ done, passed, failed,
  results }`) once `done` is true.
- **Outside the page:** with `watch` stopped, `./cli-checks.sh` checks deploy
  keys (auth, rotation, upload, delete) and custom domains. It rotates the
  site's deploy key. Set `SINGLEPAGE=` to use a CLI that isn't on `PATH`.
- **Live reload** needs a deploy while the page is open, so check it by hand:
  with `watch` running, edit `public/style.css` (the stylesheet hot-swaps, no
  reload) and then `public/index.html` (the page reloads).

Each run writes keys under a random `t:<id>:` prefix and removes them at the
end; `cron:tick` is the cron job's own key. SQL rows are written under the
same prefix and removed with them; the `ticks` table is the cron job's.
Stored files go under the prefix too and are deleted at the end.

Use a CLI built from the current tree: server bundles embed the CLI's
`node:crypto` shim, so an older CLI deploys code the server can't run (the
"Sandbox APIs" checks catch this).
