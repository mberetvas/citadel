# Security hardening: serve exposure, Host guard, DNS-aware Private-origin rule, symlink containment

Date: 2026-12-22. Status: design, awaiting approval. Base: `main` at `e806570`, version 0.9.1.

## Intent and why

A security audit on 2026-12-22 reproduced four weaknesses against a throwaway vault. The
goal is that a default install cannot leak the vault or local files to the network, to a
website the user visits, or to a prompt-injected agent.

| # | Weakness | Reproduced as |
|---|---|---|
| 1 | `citadel serve` has no authentication and binds `0.0.0.0:4317` by default | A POST with `Host: localhost` and no credentials added a local folder through `/mcp` and read it back |
| 2 | The Host check covers only POST/PUT/PATCH/DELETE | `GET /api/pages/1` with `Host: evil.example` returned 200 and the page body (DNS rebinding) |
| 3 | The Private-origin rule reads the URL's text, never what the name resolves to | `http://127.0.0.1:43918/` refused; `http://localtest.me:43918/` (resolves to `127.0.0.1`) crawled and indexed |
| 4 | A local Source follows symlinks out of its root | `leak.md -> ../outside/credentials` was indexed with the target's content |

## Goals

1. Native `citadel serve` listens on loopback unless told otherwise.
2. Every request to `citadel ui` and `citadel serve`, reads included, is refused unless its
   Host is loopback.
3. A web Origin whose name resolves to a private address is refused like a literal private
   address: on `add`, before every Sync, when the crawler connects, and in the Chrome that
   Citadel launches.
4. A local Source never stores content from outside its root, and content already stored
   that way is removed.

## Non-goals

- Token authentication, an allowed-hosts setting, or any remote-access feature. Decided:
  loopback only; remote use goes through an SSH tunnel or a reverse proxy.
- The audit's lower-priority items: update attestation check, error bodies, file modes,
  image digest pins, yanked or unmaintained crates.
- Limiting which local folders `manage` may add.

## Anti-goals

- Breaking the container flow (`make run`, `http://127.0.0.1:4317`).
- Breaking `CITADEL_ALLOW_PRIVATE_ORIGINS=1` for intranet and `localhost` docs.
- A second copy of the private-address decision outside `src/sources/origin.rs`.
- Dropping a link, a page or a request silently: every refusal is logged or returned.
- A lite build (`--no-default-features`) that no longer compiles or passes.

## Constraints

- `AGENTS.md`: red test first, one atomic task per commit, the checks gate, Sources change
  only through `SourceLifecycle`, the Private-origin rule lives only in
  `src/sources/origin.rs`, `cargo test sources` after `src/sources/`, `src/mcp/` or
  `src/ingest/` changes, `Docs/SPEC.md` kept in sync.
- No new DNS dependency: resolve with the system resolver (`tokio::net::lookup_host`).
- Citadel uses reqwest 0.12; spider 2.54.2 uses its own reqwest 0.13 (`spider::client`).
- Existing tests crawl loopback fixture servers; they must keep working.
- `axum::serve` accepts HTTP/1.x and also HTTP/2 cleartext: hyper-util is built with
  `http2` through feature unification, although axum's own `http2` feature is off.
  Browsers speak only HTTP/1.x to it and always send `Host`. An HTTP/2 request carries its
  host as the request-URI authority (`:authority`), not as a `Host` header.

## Approaches

Findings 1, 2 and 4 have one sensible way each (see Design). Token or allowlist
alternatives for 1 and 2 were ruled out with the loopback-only decision.

For finding 3, three were considered:

| | What it does | What it leaves open |
|---|---|---|
| A. Check at the gate | Resolve on `add` and before each Sync; refuse a private address | A name that answers public at the check and private when the crawler connects |
| B. A plus a filtering resolver | Both HTTP clients refuse private addresses at connect time, redirects included | `render_js`: Chrome resolves names itself |
| C. B plus a Chrome pin | Citadel's own Chrome is launched with the Origin host pinned to the checked address | An external browser from `CHROME_URL` |

**Picked: C** (owner's decision). An agent using `manage` may turn `render_js` on, so B
alone leaves a path the attacker can choose. C costs two resolver adapters and depends on
spider keeping a client handed to it and on Chrome honouring the pin; the pin is proven by
a spike first, and if it fails the work falls back to B with the gap documented and the
owner told.

## Design

### 1. `serve` binds loopback by default

- `DEFAULT_SERVE_BIND` (`src/serve.rs`) and the clap default (`src/cli/mod.rs`) become
  `127.0.0.1:4317`. `--bind` and `CITADEL_BIND` keep working. The `Dockerfile` already
  passes `--bind 0.0.0.0:4317` and does not change.
- When the bound address is not loopback and Citadel is not in a container
  (`is_running_in_container()`), `serve` logs one warning at startup: it is reachable from
  the network and has no authentication. In a container the published port is the control,
  so no warning.

### 2. Host guard on every request

- The guard in `src/ui/mod.rs` runs on every method and every route of both routers
  (UI assets, `/api/*`, `/mcp`), not only on mutating methods.
- Rules stay as they are: a present `Host` must be loopback (`localhost`, `127.0.0.0/8`,
  `::1`, any port); a present `Origin` must be `http(s)` and loopback; an absent header
  passes. Refusal stays `403` with the JSON error body and the security headers.
- The same loopback rule applies to the request-URI authority when there is one (HTTP/2,
  or an absolute-form HTTP/1.1 request line), and to every `Host` header when a request
  carries more than one (corrected after the Task 3 review found the HTTP/2 path).

### 3. DNS-aware Private-origin rule

**Gate (`src/sources/origin.rs`).** The check that runs on `add` and before every web Sync
also resolves the Origin's host. It yields the checked addresses and whether the Origin is
private (literal private host, or any resolved address private by the existing
`is_blocked_ip` ranges).

- Private and the vault does not allow private origins: the existing validation error,
  naming the address the name resolved to.
- Resolution fails or times out (5 s): on `add` this is not a refusal, the Source is
  registered; before a Sync it fails the Sync with a resolution error.
- This replaces the text-only check at both call sites (`register_source_row` in
  `src/sources/mod.rs`, the web arm in `src/sources/driver.rs`).

**When the connect-time protection is on.** It is off only when the Origin is private,
which the gate allows only with `CITADEL_ALLOW_PRIVATE_ORIGINS=1`. For every other Origin
it is on, also when the env var is set. This is the same condition the redirect policies
use today (`allow_local`), now fed by the gate's answer instead of the URL text.

**Filtering resolver.** A resolver that looks a name up with the system resolver and fails
the lookup when any returned address is private (decision delegated to `origin.rs`). Two
thin adapters:

- reqwest 0.12, on Citadel's own client (`build_seed_http_client` in `src/ingest/web.rs`,
  used for `llms.txt`, sitemaps and the rendered-failure confirmation);
- spider's reqwest 0.13, on the crawler (pages and `robots.txt`): build from
  `website.configure_http_client_builder()`, add the resolver, hand it over with
  `set_http_client`. spider takes the client at the start of a crawl
  (`self.client.take()`), so it is set last, immediately before each crawl call.

**Redirects to IP literals.** An IP-literal host never reaches a resolver, so redirect
guards cover those. Citadel's own client already uses `is_private_host`. spider's guard
(`is_ssrf_redirect`) misses CGNAT `100.64.0.0/10` and multicast, which Citadel treats as
private. Because Citadel now builds the crawler client itself, with the protection on it
replaces that client's redirect policy with one that calls `is_private_host` and keeps
spider's hop limit (builder's call, from the reviewer's finding). With the protection off
spider's policy stays as it is.

**Chrome pin.** For a `render_js` crawl with the protection on, the Chrome that
`RenderBrowser::launch` starts gets `--host-resolver-rules=MAP <origin host> <checked
address>` (IPv6 in brackets), using the first address the gate returned. With `CHROME_URL`
set Citadel cannot pin; it logs a warning per Sync that only the pre-Sync check applies.

**IPv6 answers that embed an IPv4 address are judged by that address** (added after the
whole-branch review): IPv4-mapped (`::ffff:a.b.c.d`), NAT64 (`64:ff9b::/96`) and 6to4
(`2002::/16`). The prefixes themselves stay allowed, because DNS64 networks use them for
public sites.

**A rendered page is stored only when the document that was read belongs to the page's own
origin** (added after the Task 7 review; this replaces the earlier premise that pinning the
Origin host covers stored content). A page script can send the tab to another address, a
private one included, after the crawler has settled the page's final URL and before it
reads the DOM, and that address's content would then be stored under the Origin's URL. So
the script Citadel runs in every rendered page stamps the document with a random value
made for that crawl and the document's own `location.origin`, and a rendered page is
refused when the stamp is missing or names another origin than the page's URL. The rule
applies on every route and to `CHROME_URL` browsers too. A refused page is marked failed
with that reason, never stored, and the refusal is logged and reported on the Sync.

**Behind an HTTP proxy (owner's decision: detect and stand down).** Both clients pick up
`HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` today through reqwest's default, and a proxy
resolves names itself, so Citadel cannot check them. The proxy variables are set by the
user, not by a page or an agent, so standing down does not reopen the hole.

- Citadel decides per Origin whether its requests go through a proxy (the proxy variables
  and `NO_PROXY`) and then enforces that decision on the clients, so the protection state
  always matches the real connection.
- Proxied Origin: the text-only check still runs on `add` and before each Sync; the DNS
  lookup, the filtering resolver and the Chrome pin are skipped; one warning per Sync says
  the proxy resolves names, so Citadel cannot check them.
- Proxied Origin with `render_js`: the Chrome that Citadel launches is started with
  `--proxy-server=<scheme>://<host>[:<port>]` for that same proxy, so the browser reaches
  the Origin the way the gate assumed (corrected after the whole-branch review: Chrome on
  macOS ignores the proxy variables, connected directly and resolved the name itself,
  unpinned and unchecked). The proxy's credentials never go on the command line, which
  other local processes can read: a `render_js` Sync through a proxy URL that carries
  credentials fails before Chrome starts, with an error that says so. With `CHROME_URL`
  Citadel cannot set the browser's proxy; the Sync carries the `CHROME_URL` warning and
  only the text check applies.
- Direct Origin (no proxy set, or the Origin matches `NO_PROXY`): the clients are built
  with proxies disabled and the full protection applies. A proxy given by IP can therefore
  never bypass the check silently, and an intranet name listed in `NO_PROXY` is still
  refused without `CITADEL_ALLOW_PRIVATE_ORIGINS=1`.
- The proxy variables are the only proxy source Citadel reads. reqwest also reads the
  macOS and Windows system proxy by default; because the clients are built with proxies
  disabled for a direct Origin, a proxy set only in the OS is no longer used. A user who
  relies on one sets `HTTPS_PROXY` / `HTTP_PROXY` to keep crawling (author's call, added
  after Task 4 found the system-proxy path; the release notes say so).

### 4. Symlink containment for local Sources

- In `walk_dir` (`src/ingest/local.rs`) every symlink, file or directory, is resolved; a
  target outside the canonical root is skipped with a warning naming the Source and the
  link (never the target's content). Links that stay inside the root behave as today.
  Files are read through the resolved path that was checked.
- A broken link counts as escaping when its target path, resolved as far as it exists,
  lies outside the root. Otherwise an unmounted or moved target would leave earlier
  outside content in the vault as an `error` page. A broken link whose target path is
  inside the root stays a failed page, as today.
- Pages already stored through an escaping link (the link's own URI, or every URI under an
  escaping directory link) are deleted on the next Sync whatever the `--prune` setting:
  page, sections, FTS rows and diff history, through the same deletion `--prune` uses.
  Pages of files that simply vanished keep today's stale-or-prune behaviour.

## Tests (each written red first)

1. `serve` default resolves to `127.0.0.1:4317`; the warning fires for a non-loopback
   bind outside a container only.
2. GET `/`, `/api/sources`, `/api/pages/{id}` and `/mcp` with `Host: evil.example` give
   403; with `127.0.0.1`, `localhost`, `[::1]` or no Host they pass. Existing write tests
   stay green.
3. Gate: a name resolving to loopback, RFC1918, link-local, CGNAT or `::1` is refused; a
   mixed public and private answer is refused; allowed with the vault flag; resolution
   failure registers on `add` and fails a Sync. Lookups are injected, so no test needs the
   network.
4. Resolver: with an injected lookup mapping a test name to a loopback fixture, neither
   client opens a connection to the fixture (the fixture sees zero requests) and the Sync
   reports the private-origin refusal; with the protection off the same crawl succeeds.
   This also proves spider uses the client handed to it.
5. Chrome pin (Chrome tests): a name that exists only in the pin is crawled with
   `render_js` from a loopback fixture.
6. Symlinks: an escaping file link and an escaping directory link are not stored and are
   logged; an inside-root link still is; a vault that already holds such pages loses them
   on the next Sync without `--prune`, also when the outside target no longer exists; a
   broken link pointing inside the root stays a failed page.
7. Redirects: with the protection on, the crawler client's redirect policy refuses a hop
   to `100.64.0.1` and to a multicast literal (tested on the policy with hand-made
   attempts or URLs, not through the loopback fixture).
8. Proxy: with a proxy set for the Origin, the gate skips the lookup, the clients keep the
   proxy and no resolver, and the Sync logs the warning; with the Origin in `NO_PROXY`, or
   no proxy set, the clients have proxies disabled and the resolver installed. The proxy
   settings are injected, so tests do not change the process environment.

## Documentation

`Docs/SPEC.md` (sections 4.1, 4.2, 5 transports, 6 CLI, 7 Server & Security, 8.1),
`README.md` (`serve` row, `manage` paragraph, a short security note), `CONTEXT.md`
(Private origin now includes names that resolve to private addresses), `AGENTS.md`
Lessons (one rule per finding).

## Delivery

- One branch, `mb/security-hardening`, one commit per atomic task, one PR. Suggested
  order: symlinks; bind default and Host guard; gate; resolver and redirect policy; proxy
  stand-down; pin spike and pin; docs and version bump. The atomic tasks are the tasks of
  `Docs/superpowers/plans/2026-12-22-security-hardening.md`.
- Version **0.10.0**: the bind default and the stricter refusals are breaking changes.
  After the merge the owner pushes the tag as `mberetvas`.
- Release notes name four behaviour changes: the `serve` default bind; reads refused under
  a non-loopback Host; Sources whose name resolves to a private address now need
  `CITADEL_ALLOW_PRIVATE_ORIGINS=1`; out-of-root symlinked content is no longer indexed
  and is removed on the next Sync.
- The branch describes unfixed weaknesses, so it is not pushed until the fix is complete.
  `HumanAudit` evidence repeats the four audit probes against the fixed binary.

## Left to the builder

- How the gate's async lookup fits the currently synchronous `register_source_row`.
- The shape of the lookup injection and whether the two adapters share one generic core.
- How escaping links reach the persistence step (extra field on `SyncPages`, a new
  outcome, or another way).
- How the per-Origin proxy decision is computed (`NO_PROXY` matching) without a heavy new
  dependency, and whether Citadel's own Chrome also needs `--no-proxy-server` for a
  direct Origin (settle in the pin spike).
- Exact log and error wording.

## Calls made by the author (for the owner to check)

- An explicit non-loopback bind still works and only warns outside a container.
- An absent `Host` header passes; `Origin` is checked on every method when present.
- A resolution failure registers the Source on `add` but fails a Sync.
- The connect-time protection stays on for a public Origin even when the vault allows
  private origins (today's redirect behaviour, kept).
- One name with mixed public and private answers is refused whole.
- Out-of-root content already in the vault is deleted, not kept as stale; a broken link
  pointing outside the root counts as escaping.
- The crawler client gets Citadel's redirect policy in place of spider's.
- Version 0.10.0, one PR, branch kept local until the fix is complete.
- A proxy configured only in the operating system is not used any more; the proxy
  variables are the one supported way. Reading the OS setting would need platform code
  through a new direct dependency, which tests cannot cover, and the failure is a
  visible crawl error with a one-line remedy.

## Residual risk (documented, accepted)

- `render_js` through `CHROME_URL` has only the pre-Sync check, and behind a proxy that
  check is the text check alone.
- A redirect of a rendered page to a private address is followed by Chrome (a blind
  request); the page is dropped as out of scope and nothing of the target is stored.
- An Origin reached through an HTTP proxy has only the text check; the proxy resolves.
- A script on a rendered page can read a private service that itself allows cross-origin
  reads (for example `Access-Control-Allow-Origin: *`) and write what it read into its own
  page, wherever Chrome's own local-network protection does not stop it. Any website the
  user opens in a normal browser can do the same, so this is the browser's threat model,
  not a hole Citadel adds; the document stamp cannot see it.
- When a rendered first page of a crawl is swapped for another document and that document is
  a Next.js app, the crawler requests that app's `/_next/static/<build id>/_ssgManifest.js`
  path at the Origin before any Citadel check runs (spider does this on the first page of
  each crawl). A hostile Origin can so learn a private Next.js build id; the path holds no
  query string, and no content, link or page address leaks. Stopping it means halting every
  top-level document of another origin, which also hits legitimate redirects, so it is left
  for a task of its own (author's call).
- In Citadel's own Chrome, page scripts can still send blind requests to other hosts. A
  slow DNS rebind of a second host inside a frame could in theory pass data back to the
  pinned page; the 10 s per-page cap and Chrome's own host cache make this impractical.
- A local attacker who can swap a link between the check and the read is out of scope.
