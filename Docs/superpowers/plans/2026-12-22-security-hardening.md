# Security Hardening Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the four audit findings: open `serve`, Host check that skips reads, Private-origin rule that DNS bypasses, symlinks that leave a local Source root.

**Architecture:** `serve` defaults to loopback and the existing Host/Origin guard runs on every request. The Private-origin rule gains a DNS-aware gate (`OriginGate` in `src/sources/origin.rs`) that returns an `OriginRoute`; the web crawl enforces that route on both HTTP clients (filtering resolver, redirect policy, explicit proxy handling) and pins Citadel's own Chrome. The local walk refuses links that resolve outside the root and purges pages stored through them.

**Tech Stack:** Rust 2021, axum 0.8, reqwest 0.12 (Citadel) and reqwest 0.13 via `spider::client` (spider 2.54.2), chromey `BrowserConfig`, rusqlite, tokio.

**Spec:** `Docs/superpowers/specs/2026-12-22-security-hardening-design.md`. Read it before any task. This plan's tasks are the atomic tasks for this work.

## Global Constraints

- Red test first in every task; one Conventional Commit per task; never commit on `main` (branch `mb/security-hardening`, kept local: do not push).
- Gate before every commit: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`. Tasks 5 to 7 also run `cargo test --no-default-features` (lite build).
- `unwrap()`/`expect()` only under `#[cfg(test)]`; library errors through `VaultError`.
- The private-address decision lives only in `src/sources/origin.rs` (`is_private_ip`, `is_private_host`). Other modules call it, never copy the ranges.
- Sources change only through `SourceLifecycle`. After any `src/sources/`, `src/mcp/` or `src/ingest/` change run `cargo test sources`.
- No new crate dependency. DNS through `tokio::net::lookup_host`.
- Loopback fixture servers keep working: every existing web test passes `WebAccess::private()` (Task 5).
- Redirect behaviour is tested on policies or hand-made values, not through the loopback fixture (AGENTS.md Lessons).
- A proxy URL can hold credentials: never log or return it.
- Never log the content of a link target or of a refused page.
- Chrome tests hold `chrome_slots(1)` (`src/ingest/web.rs` tests) and are `#[cfg(feature = "chrome")]`.
- `CITADEL_ALLOW_PRIVATE_ORIGINS=1` keeps allowing private Origins end to end.

## Review Focus

Inputs the spec implies but its test list does not name; each has a test in the owning task.

1. **An existing Source whose public-looking name resolves to an intranet address, after the upgrade.** Its Sync must fail with a message that names `CITADEL_ALLOW_PRIVATE_ORIGINS=1`, not a generic network error. (Task 5, test `sync_error_for_an_intranet_name_names_the_env_var`.)
2. **A local Source whose root path is itself a symlink** (`/tmp` on macOS, a `~/notes` link into a synced folder). Files inside must still be indexed and nothing flagged. (Task 1, `symlinked_root_still_indexes_its_files`.)
3. **A link to an ancestor of the root** (`up -> ..`). It is outside the root: skipped, no endless walk. (Task 1, `link_to_an_ancestor_is_skipped`.)
4. **An IPv4-mapped IPv6 answer** (`::ffff:10.0.0.1`) from the resolver. Refused like the IPv4 address. (Task 5, case in `gate_refuses_names_resolving_private`.)
5. **Proxy variables as people really write them:** no scheme (`proxy.corp:8080`), credentials in the URL, lowercase names, `NO_PROXY` with spaces, a leading dot, `*` or a CIDR. (Task 4 tests; Task 6 `proxied_warning_never_shows_the_proxy_url`.)

---

### Task 1: Symlink containment for local Sources

**Files:**
- Modify: `src/ingest/persist.rs` (`PageIngestOutcome`, `write_pages`)
- Modify: `src/ingest/local.rs` (`collect_local_outcomes`, `collect_markdown_files`, `walk_dir`)
- Test: `src/ingest/local.rs` tests module (reuse the fixture struct used by `marks_deleted_file_stale_and_prunes_only_with_flag`)

**Interfaces:**
- Produces: `PageIngestOutcome::Escaped { uri: String }`: stored pages of the Source with exactly this URI, or under `uri/`, are deleted whatever the missing-page policy; no row is inserted.

- [ ] **Step 1: Write the failing tests** (all `#[cfg(unix)]`, links made with `std::os::unix::fs::symlink`; `outside` is a sibling temp dir of the Source root)

| Test | Setup | Assert |
|---|---|---|
| `escaping_file_link_is_not_stored` | `root/leak.md -> ../outside/credentials` (content `OUTSIDE-ROOT-456`), `root/ok.md` | after sync: `SELECT uri FROM pages` is `["ok.md"]`; no `sections.content_md` contains `OUTSIDE-ROOT-456` |
| `escaping_dir_link_is_not_walked` | `root/ext -> ../outside`, `outside/a.md` | no page with uri `ext/a.md` |
| `inside_root_links_still_index` | `root/real/a.md`, `root/alias.md -> real/a.md`, `root/dirlink -> real` | page `alias.md` exists; `real/a.md` exists once (the `visited_dirs` rule is unchanged) |
| `stored_escaped_pages_are_purged_without_prune` | sync real `root/leak.md` and `root/sub/a.md`; replace `leak.md` with a link to `../outside/credentials` and `sub` with a link to `../outside`; `sync(false)` | zero rows for `leak.md` and `sub/a.md` (deleted, not `stale`); `summary.pruned == 2` |
| `broken_link_pointing_outside_is_purged` | sync real `root/gone.md`; replace with a link to `../outside/missing.md` (target absent); `sync(false)` | zero rows for `gone.md` |
| `broken_link_pointing_inside_stays_a_failed_page` | `root/dead.md -> ./nowhere.md` | page `dead.md` has `status = 'error'` (today's behaviour) |
| `link_to_an_ancestor_is_skipped` | `root/up -> ..`, `root/ok.md` | sync returns; pages are `["ok.md"]` |
| `symlinked_root_still_indexes_its_files` | `real_root/a.md`; Source added at `link_root -> real_root` | page `a.md` stored; `summary.pruned == 0` |
| `escaping_link_is_logged_without_its_content` | as test 1, capture `tracing` output | a WARN line contains the Source name and `leak.md`; no line contains `OUTSIDE-ROOT-456` |

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --lib ingest::local`
Expected: the new tests FAIL (escaping content is stored; `Escaped` does not exist).

- [ ] **Step 3: Add `PageIngestOutcome::Escaped { uri: String }` and handle it in `write_pages`**

Before `retire_visited_pages` and the missing-page reconciliation, for each `Escaped`: delete the Source's pages where `uri = ?2 OR substr(uri, 1, length(?2) + 1) = ?2 || '/'`, add the deleted count to `summary.pruned`, and do not add the URI to `seen_uris`. Deleting `pages` rows is the deletion `--prune` already uses (`retire_page`); triggers and cascades clean sections, FTS and history.

- [ ] **Step 4: Change the walk in `src/ingest/local.rs`**

- `fn link_leaves_root(link: &Path, canon_root: &Path) -> bool`: `fs::canonicalize(link)` succeeds: `!target.starts_with(canon_root)`. It fails (broken link): take `fs::read_link(link)`, make it absolute against the link's parent, canonicalize its longest existing ancestor, apply the remaining components lexically (`..` pops), then the same `starts_with` test. An unreadable link counts as leaving the root.
- `collect_markdown_files(root, matcher) -> Result<LocalWalk>` with `struct LocalWalk { files: Vec<(String, PathBuf)>, escaped: Vec<String> }`. For a symlink entry (after `should_skip_entry`): when `link_leaves_root`, push its relative URI to `escaped` if it is a directory link, a Markdown-named file link, or a broken Markdown-named link; log `tracing::warn!(source, link = uri, "symlink leaves the Source root; skipped")`; never descend or read. Patterns do not filter `escaped`.
- For a symlinked file that stays inside, the `PathBuf` is the canonical path that was checked. The fallback title comes from the URI's file stem, not from the read path.
- `collect_local_outcomes` emits one `PageIngestOutcome::Escaped` per `escaped` entry.

- [ ] **Step 5: Run the tests**

Run: `cargo test --lib ingest::local && cargo test sources`
Expected: PASS.

- [ ] **Step 6: Gate and commit**

```bash
git add src/ingest/local.rs src/ingest/persist.rs
git commit -m "fix(ingest): keep local Sources inside their root and purge escaped pages"
```

---

### Task 2: `serve` binds loopback by default

**Files:**
- Modify: `src/serve.rs` (`DEFAULT_SERVE_BIND`, `run_serve`)
- Modify: `src/cli/mod.rs:217` (clap default)
- Test: `src/serve.rs` tests, `src/cli/mod.rs` tests

**Interfaces:**
- Produces: `pub const DEFAULT_SERVE_BIND: &str = "127.0.0.1:4317"`; `pub(crate) fn exposure_warning(addr: &SocketAddr, in_container: bool) -> Option<&'static str>`.

- [ ] **Step 1: Write the failing tests**

```rust
// src/cli/mod.rs tests
#[test]
fn serve_binds_loopback_by_default() {
    // parse ["citadel", "serve"] with the top-level clap parser, as the existing parse tests
    // in this module do, match Commands::Serve { bind, .. } and:
    assert_eq!(bind, "127.0.0.1:4317");
    assert_eq!(crate::serve::DEFAULT_SERVE_BIND, "127.0.0.1:4317");
}

// src/serve.rs tests
#[test]
fn exposure_warning_only_for_a_non_loopback_bind_outside_a_container() {
    let w = |a: &str, c| exposure_warning(&a.parse().expect("addr"), c);
    for exposed in ["0.0.0.0:4317", "192.168.1.5:4317", "[::]:4317"] {
        assert!(w(exposed, false).is_some(), "{exposed}");
    }
    for safe in ["127.0.0.1:4317", "[::1]:4317"] {
        assert!(w(safe, false).is_none(), "{safe}");
    }
    assert!(w("0.0.0.0:4317", true).is_none());
    assert!(w("0.0.0.0:4317", false).expect("msg").contains("no authentication"));
}
```

The CLI test must not read `CITADEL_BIND` from the environment: remove it for the test the way other env-reading tests in `src/cli/mod.rs` do, or skip the assertion when it is set.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --lib serve:: cli::`
Expected: FAIL (`0.0.0.0:4317`; `exposure_warning` not found).

- [ ] **Step 3: Implement**

- `DEFAULT_SERVE_BIND = "127.0.0.1:4317"`; the clap attribute uses `default_value = crate::serve::DEFAULT_SERVE_BIND` so the two cannot drift.
- `exposure_warning` returns `Some` when `!addr.ip().is_loopback() && !in_container`, with the text: `citadel serve is reachable from the network and has no authentication: anyone who can connect can read and change the vault. Bind 127.0.0.1 (the default) or put it behind an authenticating proxy.`
- `run_serve` logs it once with `tracing::warn!` after binding, using `crate::update::is_running_in_container()`.

- [ ] **Step 4: Run the tests**

Run: `cargo test --lib serve:: cli:: && cargo test --test container_packaging`
Expected: PASS (the Dockerfile test still expects `--bind 0.0.0.0:4317`; the Dockerfile is unchanged).

- [ ] **Step 5: Gate and commit**

```bash
git add src/serve.rs src/cli/mod.rs
git commit -m "fix(serve)!: bind 127.0.0.1 by default and warn on an exposed bind"
```

---

### Task 3: Host guard on every request

**Files:**
- Modify: `src/ui/mod.rs:232-274` (`origin_host_guard`, `validate_mutating_headers`)
- Test: `src/ui/mod.rs` tests

**Interfaces:**
- Produces: `fn validate_request_headers(headers: &HeaderMap) -> Result<(), &'static str>` (rename), called for every method.

- [ ] **Step 1: Write the failing tests** (each runs against both `build_router` and `build_serve_router`, with one stored page so `/api/pages/1` exists; `/mcp` only on the serve router)

```rust
#[tokio::test]
async fn refuses_reads_under_a_foreign_host() {
    for uri in ["/", "/app.js", "/api/health", "/api/sources", "/api/pages/1", "/mcp"] {
        // GET with Host: evil.example:4317
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(resp.headers()["content-security-policy"], CONTENT_SECURITY_POLICY);
    }
    // HEAD and OPTIONS on /api/sources with the same Host: also 403.
}

#[tokio::test]
async fn allows_reads_under_a_loopback_or_absent_host() {
    for host in [Some("127.0.0.1:4317"), Some("127.0.0.1"), Some("localhost:4317"),
                 Some("LOCALHOST:4317"), Some("[::1]:4317"), None] {
        // GET /api/sources
        assert_eq!(resp.status(), StatusCode::OK, "{host:?}");
    }
}

#[tokio::test]
async fn refuses_reads_with_a_foreign_origin() {
    // GET /api/sources with Origin: https://evil.example and Host: 127.0.0.1:4317
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --lib ui::`
Expected: the two `refuses_*` tests FAIL with 200.

- [ ] **Step 3: Implement**

`origin_host_guard` validates every request, whatever its method. Rename `validate_mutating_headers` to `validate_request_headers`; the rules do not change (present `Host` must be loopback, present `Origin` must be `http(s)` and loopback, absent passes). New refusal texts: `cross-origin requests are forbidden` and `non-loopback Host header is forbidden`; update the doc comments and any existing assertion on the old texts.

- [ ] **Step 4: Run the tests**

Run: `cargo test --lib ui:: mcp:: serve::`
Expected: PASS, the existing write-guard tests included.

- [ ] **Step 5: Gate and commit**

```bash
git add src/ui/mod.rs
git commit -m "fix(ui)!: require a loopback Host on every request, reads included"
```

---

### Task 4: Proxy settings

**Files:**
- Create: `src/sources/proxy.rs`
- Modify: `src/sources/mod.rs` (`mod proxy;`)
- Test: `src/sources/proxy.rs` tests

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Clone, Default)]
pub(crate) struct ProxySettings { /* private fields */ }
impl ProxySettings {
    /// HTTP_PROXY, HTTPS_PROXY, ALL_PROXY, NO_PROXY; the upper-case name wins over the lower-case one.
    pub(crate) fn from_env() -> Self;
    pub(crate) fn from_values(http: Option<&str>, https: Option<&str>, all: Option<&str>, no_proxy: Option<&str>) -> Self;
    /// The proxy a request to `url` goes through, `None` when it connects directly.
    pub(crate) fn proxy_for(&self, url: &Url) -> Option<Url>;
}
```

- [ ] **Step 1: Write the failing tests**

```rust
fn p(http: Option<&str>, https: Option<&str>, all: Option<&str>, no: Option<&str>) -> ProxySettings {
    ProxySettings::from_values(http, https, all, no)
}
fn via(s: &ProxySettings, url: &str) -> Option<String> {
    s.proxy_for(&Url::parse(url).expect("url")).map(|u| u.to_string())
}

#[test]
fn no_proxy_set_means_direct() {
    assert_eq!(via(&ProxySettings::default(), "https://docs.example.com/"), None);
    assert_eq!(via(&p(Some("  "), None, None, None), "http://docs.example.com/"), None);
}

#[test]
fn picks_the_proxy_by_scheme_and_falls_back_to_all() {
    let s = p(Some("http://p1:3128"), Some("http://p2:3128"), Some("http://p3:3128"), None);
    assert_eq!(via(&s, "http://a.example/").as_deref(), Some("http://p1:3128/"));
    assert_eq!(via(&s, "https://a.example/").as_deref(), Some("http://p2:3128/"));
    let s = p(None, None, Some("http://p3:3128"), None);
    assert_eq!(via(&s, "https://a.example/").as_deref(), Some("http://p3:3128/"));
}

#[test]
fn accepts_a_proxy_without_a_scheme_and_with_credentials() {
    let s = p(Some("proxy.corp:8080"), None, None, None);
    assert_eq!(via(&s, "http://a.example/").as_deref(), Some("http://proxy.corp:8080/"));
    let s = p(None, Some("http://user:pw@proxy.corp:8080"), None, None);
    assert_eq!(via(&s, "https://a.example/").as_deref(), Some("http://user:pw@proxy.corp:8080/"));
}

#[test]
fn an_unparsable_proxy_value_counts_as_unset() {
    assert_eq!(via(&p(Some("http://[bad"), None, None, None), "http://a.example/"), None);
}

#[test]
fn no_proxy_entries_make_a_host_direct() {
    let s = p(Some("http://p:1"), Some("http://p:1"), None,
              Some(" .corp.example , intra.test,10.0.0.0/8, 192.168.1.7 ,fd00::/8"));
    for direct in ["http://wiki.corp.example/", "http://corp.example/", "https://INTRA.TEST/",
                   "http://10.2.3.4/", "http://192.168.1.7:8080/", "http://[fd00::1]/"] {
        assert_eq!(via(&s, direct), None, "{direct}");
    }
    for proxied in ["http://notcorp.example/", "http://xintra.test/", "http://11.0.0.1/",
                    "http://192.168.1.8/"] {
        assert!(via(&s, proxied).is_some(), "{proxied}");
    }
    assert_eq!(via(&p(Some("http://p:1"), None, None, Some("*")), "http://a.example/"), None);
}
```

`from_env` gets one test through an injected reader (`fn from_reader(read: impl Fn(&str) -> Option<String>) -> Self`, which `from_env` calls with `std::env::var`): upper-case beats lower-case, and lower-case alone is used. Tests never change the process environment.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --lib sources::proxy`
Expected: FAIL to compile (`ProxySettings` not found).

- [ ] **Step 3: Implement `src/sources/proxy.rs`**

Rules the tests pin: blank is unset; a value without `://` gets `http://`; `NO_PROXY` is comma-separated, trimmed, case-insensitive, a leading `.` is ignored, a name entry matches the host itself and any sub-domain on a label boundary, an IP entry matches that IP, a CIDR entry matches IP-literal hosts inside it, `*` makes everything direct. The URL's port is ignored.

- [ ] **Step 4: Run the tests**

Run: `cargo test --lib sources::proxy`
Expected: PASS.

- [ ] **Step 5: Gate and commit**

```bash
git add src/sources/proxy.rs src/sources/mod.rs
git commit -m "feat(sources): read proxy settings to decide how an Origin is reached"
```

---

### Task 5: DNS-aware Private-origin gate

**Files:**
- Modify: `src/sources/origin.rs` (gate, lookup, route)
- Modify: `src/sources/mod.rs` (`SourceLifecycle::new`, `add`, test hook)
- Modify: `src/sources/driver.rs` (`OriginDriver`)
- Modify: `src/ingest/web.rs` (`WebAccess`, `collect` and the functions it threads through, `allow_local`)
- Test: `src/sources/origin.rs` tests, `src/sources/tests.rs`

**Interfaces:**
- Consumes: `ProxySettings::proxy_for` (Task 4).
- Produces:

```rust
// src/sources/origin.rs
pub(crate) fn is_private_ip(ip: IpAddr) -> bool;              // rename of is_blocked_ip
pub(crate) type LookupFuture<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send + 'a>>;
pub(crate) trait HostLookup: std::fmt::Debug + Send + Sync {
    fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a>;
}
#[derive(Debug)] pub(crate) struct SystemLookup;              // tokio::net::lookup_host((host, 0))
pub(crate) const ORIGIN_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OriginRoute {
    /// A Private origin the vault allows: no connect-time protection.
    Private,
    /// A proxy resolves the name: text check only.
    Proxied { proxy: Url },
    /// Citadel connects itself to these checked public addresses: full protection.
    Direct { addresses: Vec<IpAddr> },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateMoment { Add, Sync }

#[derive(Debug, Clone)]
pub(crate) struct OriginGate {
    pub allow_private_origins: bool,
    pub lookup: Arc<dyn HostLookup>,
    pub proxy: ProxySettings,
}
impl OriginGate {
    pub(crate) fn from_config(config: &VaultConfig) -> Self;  // SystemLookup, ProxySettings::from_env()
    pub(crate) async fn check(&self, origin: &str, moment: GateMoment) -> Result<OriginRoute>;
    /// `add`'s entry: does nothing for a local folder path.
    pub(crate) async fn check_new(&self, raw_origin: &str) -> Result<()>;
}
#[cfg(test)] pub(crate) struct MapLookup;  // new(&[("host", &["ip", ..])]), calls() -> Vec<String>; unknown host -> io NotFound

// src/ingest/web.rs
pub(crate) struct WebAccess { pub route: OriginRoute, pub lookup: Arc<dyn HostLookup> }
impl WebAccess { #[cfg(test)] pub(crate) fn private() -> Self; }   // OriginRoute::Private + SystemLookup
pub(crate) async fn collect(source: &SourceRecord, prune: bool, access: &WebAccess) -> Result<SyncPages>;
```

- [ ] **Step 1: Write the failing gate tests** (`src/sources/origin.rs`; `gate(allow, lookup, proxy)` builds an `OriginGate`)

```rust
#[tokio::test]
async fn gate_refuses_names_resolving_private() {
    for ip in ["127.0.0.1", "10.0.0.5", "192.168.1.9", "169.254.169.254", "100.64.0.1",
               "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"] {
        let g = gate(false, MapLookup::new(&[("docs.test", &[ip])]), ProxySettings::default());
        let err = g.check("http://docs.test/", GateMoment::Sync).await.unwrap_err().to_string();
        assert!(err.contains("resolves to a private address"), "{ip}: {err}");
        assert!(err.contains(ip) && err.contains("CITADEL_ALLOW_PRIVATE_ORIGINS=1"), "{ip}: {err}");
    }
}

#[tokio::test]
async fn gate_refuses_a_mixed_public_and_private_answer() {
    let g = gate(false, MapLookup::new(&[("docs.test", &["93.184.216.34", "10.0.0.5"])]), ProxySettings::default());
    assert!(g.check("https://docs.test/", GateMoment::Add).await.is_err());
}

#[tokio::test]
async fn gate_routes() {
    let look = || MapLookup::new(&[("pub.test", &["93.184.216.34"]), ("intra.test", &["10.0.0.5"])]);
    let direct = gate(false, look(), ProxySettings::default());
    assert_eq!(direct.check("https://pub.test/", GateMoment::Sync).await.unwrap(),
               OriginRoute::Direct { addresses: vec!["93.184.216.34".parse().unwrap()] });
    assert_eq!(direct.check("https://93.184.216.34/", GateMoment::Sync).await.unwrap(),
               OriginRoute::Direct { addresses: vec!["93.184.216.34".parse().unwrap()] });
    let allow = gate(true, look(), ProxySettings::default());
    assert_eq!(allow.check("http://intra.test/", GateMoment::Sync).await.unwrap(), OriginRoute::Private);
    assert_eq!(allow.check("http://127.0.0.1:8080/", GateMoment::Sync).await.unwrap(), OriginRoute::Private);
    assert!(matches!(allow.check("https://pub.test/", GateMoment::Sync).await.unwrap(), OriginRoute::Direct { .. }));
}

#[tokio::test]
async fn gate_stands_down_behind_a_proxy_but_keeps_the_text_check() {
    let proxy = ProxySettings::from_values(Some("http://p:3128"), Some("http://p:3128"), None, Some("intra.test"));
    let lookup = MapLookup::new(&[("intra.test", &["10.0.0.5"])]);
    let g = gate(false, lookup, proxy);
    assert!(matches!(g.check("https://pub.test/", GateMoment::Sync).await.unwrap(), OriginRoute::Proxied { .. }));
    // no lookup was made for the proxied name: keep an Arc<MapLookup> and assert calls() is empty here
    assert!(g.check("http://127.0.0.1/", GateMoment::Sync).await.is_err());      // literal still refused
    assert!(g.check("http://intra.test/", GateMoment::Sync).await.is_err());     // NO_PROXY name is direct, so checked
}

#[tokio::test]
async fn gate_resolution_failure_registers_on_add_and_fails_a_sync() {
    let g = gate(false, MapLookup::new(&[]), ProxySettings::default());
    assert_eq!(g.check("https://nowhere.test/", GateMoment::Add).await.unwrap(),
               OriginRoute::Direct { addresses: vec![] });
    let err = g.check("https://nowhere.test/", GateMoment::Sync).await.unwrap_err().to_string();
    assert!(err.contains("could not resolve origin host 'nowhere.test'"), "{err}");
}
```

Add `gate_times_out_a_lookup_that_never_answers` with a lookup that never completes and `tokio::time::pause()`: on `Sync` the error contains `timed out after 5 s`.

- [ ] **Step 2: Write the failing lifecycle tests** (`src/sources/tests.rs`, a `SourceLifecycle` built with `with_gate`)

| Test | Setup | Assert |
|---|---|---|
| `add_refuses_a_name_that_resolves_private` | lookup `intra.test -> 10.0.0.5`, `add("http://intra.test/", sync_now = false)` | `Err` of kind `Validation`; no row in `sources` |
| `add_registers_a_name_that_does_not_resolve` | empty lookup, `sync_now = false` | `Ok`; one row |
| `sync_error_for_an_intranet_name_names_the_env_var` | insert the web Source row directly (as an old vault would hold it), lookup `intra.test -> 10.0.0.5`, run a Sync through the real `OriginDriver` | the Sync fails; the error and the Source's `last_error` contain `CITADEL_ALLOW_PRIVATE_ORIGINS=1` (the gate refuses before any crawl, so the test needs no server) |
| `add_of_a_local_folder_skips_the_gate` | a lookup that panics when called, `add(<temp dir>)` | `Ok` |

- [ ] **Step 3: Run to verify they fail**

Run: `cargo test --lib sources::`
Expected: FAIL to compile (`OriginGate` not found).

- [ ] **Step 4: Implement the gate in `src/sources/origin.rs`**

`check` order: parse and normalize as today; literal private host: refuse unless allowed, else `Private`; `proxy.proxy_for(url)` is `Some`: `Proxied`; public IP literal: `Direct` with that address, no lookup; otherwise look the host up under `ORIGIN_LOOKUP_TIMEOUT`. A failed, timed-out or empty lookup gives `Direct { addresses: vec![] }` on `Add` and `VaultError::Other("could not resolve origin host '<host>': <cause>")` on `Sync`. Any private address: `Private` when allowed, else `VaultError::Validation("origin URL '<origin>' resolves to a private address (<ip>) and is a private origin; set CITADEL_ALLOW_PRIVATE_ORIGINS=1 to allow it")`. Keep `check_private_origin` as the literal step it is today.

- [ ] **Step 5: Wire it**

- `SourceLifecycle` holds `gate: Arc<OriginGate>` (`OriginGate::from_config` in `new`), plus `#[cfg(test)] pub(crate) fn with_gate(self, gate: OriginGate) -> Self` which also rebuilds the `OriginDriver` with it. `add` awaits `self.gate.check_new(&params.origin)` before `register_source_row`; `register_source_row` keeps its literal check.
- `OriginDriver { gate: Arc<OriginGate> }` replaces `allow_private_origins`. Web arm: `let route = gate.check(&source.origin, GateMoment::Sync).await?;` then `web::collect(&source, prune, &WebAccess { route, lookup: gate.lookup.clone() })`.
- `src/ingest/web.rs`: thread `&WebAccess` from `collect` to `configure_website`, `run_website_crawl`, `confirm_render_failures`, `discover_seed_urls` and `build_seed_http_client`. In this task it has one use: `allow_local` in `build_seed_http_client` and the `Strict`/`Loose` choice in `configure_website` become `access.route == OriginRoute::Private` instead of `is_private_host(..)` on the URL text. Existing tests pass `&WebAccess::private()`.

- [ ] **Step 6: Run the tests**

Run: `cargo test sources && cargo test --lib ingest:: && cargo test --no-default-features --lib sources:: ingest::`
Expected: PASS.

- [ ] **Step 7: Gate and commit**

```bash
git add src/sources/origin.rs src/sources/mod.rs src/sources/driver.rs src/sources/tests.rs src/ingest/web.rs
git commit -m "fix(sources)!: apply the Private-origin rule to what a name resolves to"
```

---

### Task 6: Connect-time protection on both HTTP clients

**Files:**
- Create: `src/ingest/web/connect.rs`
- Modify: `src/ingest/web.rs` (`mod connect;`, `build_seed_http_client`, `run_website_crawl`, `collect`)
- Test: `src/ingest/web/connect.rs` tests, `src/ingest/web.rs` tests

**Interfaces:**
- Consumes: `WebAccess`, `OriginRoute`, `HostLookup`, `MapLookup`, `is_private_ip`, `is_private_host` (Task 5).
- Produces:

```rust
// src/ingest/web/connect.rs
/// Addresses of `host` when all are public; `PermissionDenied` naming the host and the address otherwise.
pub(crate) async fn resolve_public(lookup: &dyn HostLookup, host: &str) -> std::io::Result<Vec<IpAddr>>;
#[derive(Debug, Clone)]
pub(crate) struct PublicOnlyResolver { /* Arc<dyn HostLookup> */ }
impl reqwest::dns::Resolve for PublicOnlyResolver { .. }          // reqwest 0.12
impl spider::client::dns::Resolve for PublicOnlyResolver { .. }   // reqwest 0.13
/// Citadel's own client (llms.txt, sitemaps, rendered-failure confirmation) for this route.
pub(crate) fn seed_client(access: &WebAccess) -> std::result::Result<reqwest::Client, reqwest::Error>;
/// The crawler's client for this route; `None` for `OriginRoute::Private` (spider builds its own).
pub(crate) fn crawler_client(website: &Website, access: &WebAccess) -> Result<Option<spider::Client>>;
pub(crate) const PROXIED_WARNING: &str = "origin is reached through an HTTP proxy, which resolves names itself: Citadel cannot check them against the Private-origin rule";
```

Per route:

| Route | Proxy on both clients | Resolver | Redirect policy |
|---|---|---|---|
| `Private` | as today (reqwest's own environment handling) | none | as today (`allow_local = true`; spider `Strict`) |
| `Proxied { proxy }` | `.no_proxy()` then `.proxy(Proxy::all(proxy))` | none | refuse a hop whose URL `is_private_host`; hop limit |
| `Direct { .. }` | `.no_proxy()` | `PublicOnlyResolver` | refuse a hop whose URL `is_private_host`; hop limit |

Hop limits: Citadel's client keeps its 5; the crawler client uses spider's configured redirect limit (`website.configuration.redirect_limit`; check the field or its accessor in spider 2.54.2).

- [ ] **Step 1: Write the failing tests**

```rust
// connect.rs
#[tokio::test]
async fn resolve_public_refuses_any_private_address() {
    let l = MapLookup::new(&[("pub.test", &["93.184.216.34"]), ("mix.test", &["93.184.216.34", "10.0.0.5"]),
                             ("cg.test", &["100.64.0.1"])]);
    assert_eq!(resolve_public(&l, "pub.test").await.unwrap(), vec!["93.184.216.34".parse::<IpAddr>().unwrap()]);
    for host in ["mix.test", "cg.test"] {
        let err = resolve_public(&l, host).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains(host), "{err}");
    }
    assert!(resolve_public(&l, "nowhere.test").await.is_err());
}

#[test]
fn redirect_rule_refuses_private_literals_spider_misses() {
    // the shared predicate both redirect policies call
    for url in ["http://100.64.0.1/", "http://224.0.0.1/", "http://127.0.0.1/", "http://[::1]/", "http://localhost/"] {
        assert!(refuses_redirect_to(&Url::parse(url).unwrap()), "{url}");
    }
    assert!(!refuses_redirect_to(&Url::parse("https://docs.example.com/").unwrap()));
}
```

```rust
// web.rs tests, against a loopback fixture from spawn_fixture_server serving /robots.txt and /docs/
#[tokio::test]
async fn direct_route_seed_client_never_connects_to_a_private_resolution() {
    // lookup: docs.test -> 127.0.0.1; access = Direct { addresses: vec![] }
    // GET http://docs.test:<port>/llms.txt with connect::seed_client(&access)
    assert!(result.is_err());
    assert_eq!(fixture_hits, 0);
    assert_eq!(lookup.calls(), vec!["docs.test"]);
}

#[tokio::test]
async fn direct_route_crawler_never_connects_to_a_private_resolution() {
    // same lookup and access; configure_website for http://docs.test:<port>/docs/, then run_website_crawl
    assert_eq!(fixture_hits, 0);
    assert!(lookup.calls().iter().any(|h| h == "docs.test"));  // spider used the client it was handed
    // no page with a 2xx status is returned
}

#[tokio::test]
async fn proxied_route_sends_requests_to_the_proxy_only() {
    // the fixture server plays the proxy: access = Proxied { proxy: http://127.0.0.1:<port> }
    // GET http://pub.test/llms.txt with connect::seed_client(&access)
    // the fixture received exactly that request: path /llms.txt with `Host: pub.test`
    assert_eq!(fixture_hits, 1);
    assert!(lookup.calls().is_empty());
}

#[tokio::test]
async fn proxied_warning_never_shows_the_proxy_url() {
    // collect() with Proxied { proxy: http://user:pw@127.0.0.1:<port> }, tracing captured
    assert!(sync_pages.warnings.iter().any(|w| w == connect::PROXIED_WARNING));
    assert!(!log.contains("user:pw") && !sync_pages.warnings.iter().any(|w| w.contains("user:pw")));
}
```

The existing fixture tests (route `Private`) are the positive control: they must stay green unchanged.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --lib ingest::web`
Expected: FAIL to compile (`connect` not found).

- [ ] **Step 3: Implement `src/ingest/web/connect.rs`**

Both `Resolve` impls call `resolve_public` and map the addresses to socket addresses with port 0. `crawler_client` starts from `website.configure_http_client_builder()` so spider's own settings (user agent, timeouts, headers) are kept, then applies the route's row from the table. `refuses_redirect_to(url)` is `is_private_host(url)`; both redirect policies call it.

- [ ] **Step 4: Use it in `src/ingest/web.rs`**

- `build_seed_http_client` becomes a call to `connect::seed_client(access)` (keep `SEED_FETCH_TIMEOUT_SECS` and `USER_AGENT`).
- `run_website_crawl`: after `prepare_render_browser` and immediately before `website.crawl()` / `crawl_raw()`, `if let Some(client) = connect::crawler_client(website, access)? { website.set_http_client(client); }`. spider takes the client at the start of each crawl, so this runs for every crawl call.
- `collect`: for `OriginRoute::Proxied`, `tracing::warn!(source = %source.name, "{}", connect::PROXIED_WARNING)` and push `PROXIED_WARNING` to the Sync's `warnings`, once per Sync.

- [ ] **Step 5: Run the tests**

Run: `cargo test --lib ingest:: && cargo test sources && cargo test --no-default-features`
Expected: PASS.

- [ ] **Step 6: Gate and commit**

```bash
git add src/ingest/web.rs src/ingest/web/connect.rs
git commit -m "fix(ingest): refuse private addresses when the crawler connects"
```

---

### Task 7: Pin Citadel's own Chrome to the checked address

**Files:**
- Modify: `src/ingest/browser.rs` (`RenderBrowser::launch`, `HostPin`)
- Modify: `src/ingest/web.rs` (`prepare_render_browser`)
- Test: `src/ingest/browser.rs` tests, `src/ingest/web.rs` Chrome tests

**Interfaces:**
- Consumes: `WebAccess`, `OriginRoute::Direct { addresses }` (Task 5).
- Produces:

```rust
// src/ingest/browser.rs
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostPin { pub host: String, pub address: IpAddr }
impl HostPin { pub(crate) fn chrome_args(&self) -> [String; 2]; }
impl RenderBrowser { pub(crate) async fn launch(pin: Option<&HostPin>) -> Result<Self>; }
pub(crate) const CHROME_URL_UNPINNED_WARNING: &str = "render_js uses the browser at CHROME_URL: only the pre-Sync check protects it against private addresses";
```

- [ ] **Step 1: Spike (throwaway, not committed)**

Write a scratch Chrome test that launches Chrome through chromey's `BrowserConfig::builder().arg(..)` with `--host-resolver-rules=MAP pinned.test 127.0.0.1` and `--no-proxy-server`, hands it to spider with `with_chrome_connection`, and crawls `http://pinned.test:<fixture port>/docs/` with `render_js`. The HTTP side cannot resolve `pinned.test` (robots, sitemaps): confirm the rendered page still arrives.

Expected: the fixture's page text comes back. **If it does not, stop:** report the result to the owner; the spec's fallback is option B (no pin, gap documented), and that is the owner's call to confirm. Delete the scratch test either way.

- [ ] **Step 2: Write the failing tests**

```rust
// browser.rs
#[test]
fn host_pin_chrome_args() {
    let v4 = HostPin { host: "docs.example.com".into(), address: "93.184.216.34".parse().unwrap() };
    assert_eq!(v4.chrome_args(), ["--host-resolver-rules=MAP docs.example.com 93.184.216.34".to_string(),
                                  "--no-proxy-server".to_string()]);
    let v6 = HostPin { host: "docs.example.com".into(), address: "2001:db8::1".parse().unwrap() };
    assert_eq!(v6.chrome_args()[0], "--host-resolver-rules=MAP docs.example.com [2001:db8::1]");
}

// web.rs
#[test]
fn only_a_direct_named_origin_is_pinned() {
    // host_pin(origin: &Url, access: &WebAccess) -> Option<HostPin>
    // Direct { [93.184.216.34] } + https://docs.example.com/  -> Some(pin to 93.184.216.34)
    // Direct { [93.184.216.34] } + https://93.184.216.34/     -> None (IP literal)
    // Direct { [] }, Private, Proxied                          -> None
}

#[cfg(feature = "chrome")]
#[tokio::test(flavor = "multi_thread")]
async fn render_js_crawls_through_the_pinned_address() {
    let _chrome = chrome_slots(1).await;
    // fixture page /docs/ containing "pinnedtoken"; origin http://pinned.test:<port>/docs/
    // access = Direct { addresses: vec![127.0.0.1] }, lookup = MapLookup::new(&[])
    // run the web crawl (execute_web_crawl) with render_js = true
    assert!(stored_markdown.contains("pinnedtoken"));
}
```

- [ ] **Step 3: Run to verify they fail**

Run: `cargo test --lib ingest::browser ingest::web`
Expected: FAIL to compile (`HostPin` not found).

- [ ] **Step 4: Implement**

- `launch(pin)` adds `pin.chrome_args()` to the `BrowserConfig` builder when `Some`.
- `prepare_render_browser(website, origin, access)`: with `CHROME_URL` set it behaves as today; otherwise `RenderBrowser::launch(host_pin(origin, access).as_ref())`.
- `collect`: when the Source has `render_js`, `CHROME_URL` is set and the route is not `Private`, log `CHROME_URL_UNPINNED_WARNING` with `tracing::warn!` and push it to the Sync's `warnings`, once per Sync. Add the test `chrome_url_sync_carries_the_unpinned_warning` next to the pin tests: it calls the small pure helper that makes this decision, `fn unpinned_warning(render_js: bool, chrome_url_set: bool, route: &OriginRoute) -> Option<&'static str>`, and asserts `Some` only for `(true, true, Direct | Proxied)`.
- `fn host_pin(origin: &Url, access: &WebAccess) -> Option<HostPin>`: `Direct` with a first address and a domain host only.

- [ ] **Step 5: Run the tests**

Run: `cargo test --lib ingest:: && cargo test --no-default-features`
Expected: PASS (the lite build compiles without the pin code path).

- [ ] **Step 6: Gate and commit**

```bash
git add src/ingest/browser.rs src/ingest/web.rs
git commit -m "fix(ingest): pin the render_js browser to the checked Origin address"
```

---

### Task 8: Documentation, lessons, version 0.10.0, evidence

**Files:**
- Modify: `Docs/SPEC.md` (4.1 web ingestion, 4.2 local folders, 5 Transports read-only note, 6 CLI `serve` line, 7 Server & Security, 8.1 container)
- Modify: `README.md` (feature bullet on `manage`, `serve` row in the command table, MCP paragraph on Private origins)
- Modify: `CONTEXT.md` (**Private origin**), `AGENTS.md` Lessons (and `CLAUDE.md` if it is a separate file, kept identical)
- Modify: `Cargo.toml`, `Cargo.lock` (version `0.10.0`)

- [ ] **Step 1: Update the docs to the new behaviour**

Exact facts to state: `serve` default bind `127.0.0.1:4317`, the warning for an exposed bind; every request needs a loopback Host; a Private origin also covers a name that resolves to a private address, checked on `add`, before each Sync and at connect time; the two documented gaps (`CHROME_URL`, an Origin reached through a proxy); local folders never follow a link out of their root, and such pages are removed on the next Sync. Add one Lesson per finding, in AGENTS.md's positive-rule style.

- [ ] **Step 2: Bump the version**

`Cargo.toml` `version = "0.10.0"`, then `cargo build` to refresh `Cargo.lock`. Run `cargo audit`: expected, no vulnerability beyond the exemption in `.cargo/audit.toml`.

- [ ] **Step 3: Full gate**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo test --no-default-features`
Expected: PASS.

- [ ] **Step 4: Repeat the four audit probes against the built binary (HumanAudit evidence)**

`touch src/main.rs && cargo build --release` first (shared target directory), then with a throwaway `CITADEL_HOME`:

| Probe | Expected |
|---|---|
| `citadel serve` with no flag, then `lsof -nP -iTCP:4317 -sTCP:LISTEN` | listens on `127.0.0.1:4317` only |
| `curl -s -o /dev/null -w '%{http_code}' -H 'Host: evil.example:4317' http://127.0.0.1:4317/api/sources` | `403` |
| `citadel add http://localtest.me:<port>/` against a local `python3 -m http.server` | refused: `resolves to a private address (127.0.0.1)` and the server log shows no request |
| a folder with `leak.md -> ../outside/credentials`, `citadel add <folder>` | page `leak.md` absent; WARN line names the link |

Stop both test processes by PID and delete the throwaway vault.

- [ ] **Step 5: Commit**

```bash
git add Docs/SPEC.md README.md CONTEXT.md AGENTS.md CLAUDE.md Cargo.toml Cargo.lock
git commit -m "chore(release): 0.10.0 with the security hardening documented"
```

- [ ] **Step 6: Hand off**

Summarize changed files, the gate output and the probe results for HumanAudit. Draft the PR body with the five behaviour changes the release notes must name: the `serve` default bind; reads refused under a non-loopback Host; Sources whose name resolves to a private address need `CITADEL_ALLOW_PRIVATE_ORIGINS=1`; out-of-root symlinked content is no longer indexed and is removed on the next Sync; behind an HTTP proxy only the text check applies. Do not push: the owner decides when the branch goes public, then pushes the `v0.10.0` tag as `mberetvas` after the merge.
