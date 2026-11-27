# Plan: private sites

Status: done. README.md ("Private sites") describes what shipped. Scope is the server
(`crates/server`) and the `singlepage` CLI (`cli/singlepage`).

## Problem

Every live site is public. Anyone who learns `<name>.<BASE_DOMAIN>` (and it
is listed on the apex page) can load it, call its server functions and read
whatever its KV classes allow. That rules out sites you only want to share
with a few people, such as a family planner, a client demo or an internal
tool, unless the site does its own auth in server code.

The preview slot already has a gate that does what these sites need:
a token link sets a cookie, and requests without the cookie get a 401
(`crates/server/src/preview.rs`, `docs/preview-slots.md`). This plan reuses it
for the live site.

## Goal

```jsonc
// singlepage.json
{ "access": "link" }             // default (or absent): "public"
```

```sh
singlepage init --private        # a new site that is private from the start
singlepage promote               # or: live is now private (the setting ships like any code)
singlepage access                # mode on live, and the link if private
singlepage access link --rotate  # new link; every earlier link and cookie stops working
```

A private site behaves like a public one for anyone holding the cookie, and
looks like a 401 to everyone else.

Out of scope for v1: individual accounts, per-person revocation and passwords.
They are listed under "Later" below.

## Decisions

| Question | Decision | Why |
| --- | --- | --- |
| Where the setting lives | **`"access"` in `singlepage.json`.** Only live's file counts; a preview is always gated by its own link whatever its file says. The token generation stays in the site's meta (`access_generation`). | The setting sits with the rest of the site's config, under version control, where an agent or reviewer sees it, and it ships the way cron does: through `promote`, `rollback` or `watch --live`. The generation is revocation state, not code: rolling back must never bring back a link that was rotated away. |
| Rollback and promote change it | **Yes, deliberately, and the CLI calls it out.** The dry run that `promote` and `rollback` already show flags an access change on its own line. One that would make live public asks for confirmation even with `-y`. | This is the cost of keeping it in a versioned file: rolling back to a release from before the site went private makes it public. Making that change loud is cheaper than keeping access outside releases. |
| Modes | **`public`** (default, also when the key or the file is absent) and **`link`**. A string now; an object (`{ "mode": "link", … }`) later if modes need options. | The smallest version that is useful. |
| Bad values | Uploading a `singlepage.json` with an unknown `access` value is a 400. If live's file can't be parsed at read time, the site is treated as **private** (fail closed). | A typo shouldn't publish a site. |
| Who can change it | **The deploy key**, by uploading `singlepage.json`. | It can already publish anything, so it is trusted with what is public anyway. |
| Token | `base64url(HMAC-SHA256(auth_secret, "access\0" + name + "\0" + generation))`. Same construction as the preview token, with its own domain tag and counter. | Nothing secret is stored, and rotating is just bumping the counter. The preview and live links stay independent: rotating one doesn't revoke the other, and a preview link never opens live. |
| Cookie | `__Host-sp_access` on HTTPS, `sp_access` over plain HTTP. HttpOnly, `SameSite=Lax`, path `/`, 30 days, host-only. | Same as `sp_preview`, for the same reasons: no sibling site can set it. |
| What is gated | **Every request on the site's hosts:** static files, `/__fn`, `/__kv`, `/__me`, and the `/__events` handshake. | Any exception is a hole. The webhook question is below. |
| Order in `app.rs` | `site_exists` → **canonical redirect** → **access gate** → events / identity / routes. In practice this splits `serve_site` so that the redirect runs before the gate. | `canonical_redirect` keeps the query string, so a link opened on the subdomain arrives at the primary domain with its token still on it and the cookie is set on the host that will be used. The redirect skips `/__*`, and the gate still covers those. |
| Link host | `POST …/access/link` returns a URL on the **primary custom domain** if one is active, otherwise on the subdomain. | Cookies are host-only, so the link should land where the visitor will stay. |
| Custom domains | Each host gets its own cookie, and all hosts accept the same token. | Falls out of the gate being keyed by site, not host. |
| The 401 | A small HTML page ("This site is private. Ask its owner for a link.") for `Accept: text/html`, JSON `{"error": …}` for everything else. `Cache-Control: no-store`. It doesn't reveal the site's title. | A visitor who opens a stale link should see a human message. |
| Indexing | `X-Robots-Tag: noindex` on every response of a private site. | As for previews. |
| Apex listing | **Private sites are left out** of the apex page. | Otherwise the listing would advertise them, along with the `<title>` read from `index.html`. |
| Caching | Add `Cache-Control: private` to gated responses that don't already set `no-store`. | Nothing shares a cache today (Caddy doesn't cache), but a CDN added later must not serve a private page to someone else. |
| Stats | No change. The gate runs before `static_files`, so 401s aren't counted as page loads. | — |
| Identity | No change. `sp_uid` is minted after the gate, so only admitted visitors get one. | — |
| Cron | No change. Cron doesn't go through HTTP. | — |
| Preview of a private site | No change. Previews already have their own gate. | — |
| TLS | No change. `is_known_host` doesn't look at access. | Certificates are issued as before, and the gate decides who gets in. |

## Questions settled at build time

1. **Webhooks.** Settled: (a). No exceptions in v1. A private site whose server function receives a webhook
   (Stripe, GitHub) breaks, because the caller has no cookie. Options:
   - (a) No exceptions in v1. Documented: keep such sites public and check
     the webhook's signature in the function.
   - (b) `"access": { "mode": "link", "publicPaths": ["/__fn/stripe"] }`:
     a short list of `/__fn/<name>` paths the gate lets through.

   (b) can come later if someone needs it.
2. **Token in `Authorization`.** Settled: yes. Should `Authorization: Bearer <token>` also
   pass the gate, so that scripts and `curl` can call a private site's
   functions? It's cheap and has no cookie to manage. The catch is that the
   long-lived link then works as an API key.
3. **Rotating on `public → link`.** Settled: yes. Should the server bump the generation
   whenever live's mode changes from public to private, so a link shared
   during an earlier private period can't come back to life? It
   costs nothing, and `promote` can print the new link. The cost is that a
   rollback round trip (private → public → private) also changes the link.

## Server changes

1. **`access.rs`** (new): parsing `access` out of `singlepage.json`, the
   generation in meta, `token`, `gate`. The cookie, token and redirect parts
   of `preview.rs` move here and are parameterised by tag (`"preview"` /
   `"access"`), parameter name and cookie name, so the two gates share one
   implementation.
2. **An in-memory mode per live site**, loaded at boot and reloaded wherever
   cron is rescheduled today: `after_change` for `singlepage.json`, and
   step 5 of promote and rollback. The gate never reads the file on the
   request path.
3. **`app.rs`**: the order above.
4. **`apex.rs`**: skip sites whose mode isn't `public`.
5. **Upload validation** (`api.rs`): reject an unknown `access` value.
6. **API** (`api.rs`, deploy key):

| Method & path | Purpose |
| --- | --- |
| `POST /api/sites` `{ name, access? }` (admin token, existing) | New optional `access`. When given, the server writes live's `singlepage.json` as `{ "access": … }` before it returns, so the site is never public, even for a moment, and never appears on the apex page. |
| `GET /api/sites/<name>/access` | `{ mode }`, as live is serving it. |
| `POST /api/sites/<name>/access/link` `{ rotate? }` | `{ url }`. A 409 when live is public. |

7. **Releases** (`releases.rs`): the promote / rollback dry run reports the
   access mode before and after, so the CLI can flag the change.
8. **Site deletion**: nothing new.

## CLI changes

| Command | Behaviour |
| --- | --- |
| `singlepage init --private` | Create the site with `access: "link"` (see `POST /api/sites`), write `"access": "link"` into the local `singlepage.json`, and print the link along with the rest of `init`'s summary. A hand-written `singlepage.json` that already has `access` (which `init` keeps, as it keeps `cron`) works the same without the flag. In a project that is already initialised, `--private` is an error that says to edit `singlepage.json` and promote. |
| `singlepage access` | Print live's mode (and the link if private). Says when the local `singlepage.json` differs from live's. |
| `singlepage access link [--rotate]` | Print the link, or issue a new one. |
| `singlepage promote` / `rollback` | Show an access change as its own line in the summary. A change to public asks even with `-y`. After a change to private, print the link. |

There are no `access private` / `access public` commands: you edit
`singlepage.json`. The agent guide gets one paragraph: never change `access`
without asking, and never promote or roll back a change to it without saying so.

## Tests

- Conformance: a private site returns 401 for a page, `/__fn`, `/__kv` and
  the `/__events` handshake without the cookie. The link sets the cookie and
  redirects without the token. The cookie works. `rotate` kills old cookies.
  A preview link doesn't open live and the access link doesn't open the
  preview. The apex page doesn't list the site. Promoting and rolling back
  change the mode, and rolling back doesn't bring back a rotated link. An
  unknown `access` value is a 400.
- Creation: `POST /api/sites` with `access: "link"` gives a site whose first
  request without the cookie is already a 401, and which the apex page
  doesn't list. The first promote's baseline release (`v1`) holds that
  `singlepage.json`, so rolling all the way back keeps the site private.
- Custom domain: a link on the subdomain → 301 to the primary domain with
  the token → 303 with the cookie set on the primary domain.

## Later

- **Named links.** One token per person (`access link --name ana`), each with
  its own generation in meta, so one person can be revoked without telling
  everyone else. This only changes the token input, `"access\0name\0link-id\0gen"`.
- **Password mode.** A server-rendered form on the 401 page. An argon2 hash
  goes in meta. The form is rate-limited per IP and site (the `Write` bucket).
  The same cookie is set on success. It is easier to share than a link, but it
  brings brute-force and reuse problems.
- **Accounts.** Email magic links for a list of addresses. This needs outbound
  email, which the server doesn't have. Its natural home is a `ctx.auth`
  capability (IDEAS.md) that sites opt into, not the host gate.
