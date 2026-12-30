# AGENTS.md — Citadel

## Context Pointers
Read the authoritative doc before acting on its branch; never duplicate its details here:
- [Docs/PRD.md](./Docs/PRD.md) — product scope, user journeys, functional & non-functional requirements.
- [Docs/SPEC.md](./Docs/SPEC.md) — Rust crate stack, module layout, SQLite + FTS5 schema, MCP `query`/`manage` contracts, CLI, embedded UI, and container (Docker default, Apple `container` optional)/native deployment.
- [Docs/VERIFICATION.md](./Docs/VERIFICATION.md) — grounded verification & visual feedback loops (headless Chrome UI screenshots, MCP JSON-RPC probes, container smoke tests) and `HumanAudit` evidence format.
- [REVIEW.md](./REVIEW.md) — review rules for `/code-review` and Code Review: what is Important, what is a Nit at most, what to skip.
- `Docs/AtomicTasks/` *(created in AtomicTasks)* — ordered atomic task specs and acceptance criteria.
- [CONTEXT.md](./CONTEXT.md) — domain glossary (Source, Origin, Sync, Sync claim…); use these terms.
- [Docs/adr/](./Docs/adr/) — architecture decisions; settled unless explicitly reopened.

## Development Workflow
Typical development path used on this project *(reference guide, not a hard rule)*:

```mermaid
flowchart LR
    Idea --> PRD --> TechSpec --> AgentRules --> AtomicTasks --> Prototype --> LLMCode
    LLMCode --> Checks
    Checks -->|fail| LLMCode
    Checks -->|pass| HumanAudit
    HumanAudit -->|fix| LLMCode
    HumanAudit -->|merge| Prod --> Telemetry
    Telemetry -->|iterate| Idea
    Telemetry -->|learn| AgentRules
```

## Execution Loop
Follow `AtomicTasks -> LLMCode -> Checks -> HumanAudit` for every change:

1. **Red first (TDD):** Write a failing unit or integration test for the task or bug before writing production code.
2. **One atomic task:** Scope edits to a single task from `Docs/AtomicTasks/`; keep diffs tight and commit with one Conventional Commit once green.
3. **Checks gate (all must pass before `HumanAudit`):**
   ```bash
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```
   The gate also runs on Windows, from PowerShell.

   When `Dockerfile` or `Makefile` changes, also build the image with Docker (the default runtime; ADR-0003). Never run Apple `container` as a check: it is beta, and its build VM cache grew to 98 GB and filled the host disk.
   ```bash
   docker build -t citadel:check .
   ```
   If any check fails, fix the root cause and re-run the full gate.
4. **HumanAudit handoff:** Summarize changed files, exact command results, and any risks or assumptions; wait for human review before merging.
5. **Release every binary change:** a PR that changes the shipped `citadel` binary (code, dependencies, embedded assets) also bumps the version, and once it merges, ask the user to push its `vX.Y.Z` tag as `mberetvas`: only that admin account can push `v*` tags, so `MaximeBeretvas` is refused, and never borrow the `mberetvas` token for a tag or release without asking. Follow the Release Process in [Docs/SPEC.md](./Docs/SPEC.md): `citadel update` installs only tagged GitHub Releases, so an untagged change never reaches users. Docs- and CI-only PRs keep the version.

## Engineering Invariants
- **Error handling:** Propagate errors with `Result`, `thiserror` (library modules), and `anyhow` (CLI/top-level); reserve `unwrap()` and `expect()` strictly for `#[cfg(test)]`.
- **MCP `stdio` purity:** Send all `tracing` logs to `stderr` or `daemon.log`; keep `stdout` strictly reserved for JSON-RPC frames in `citadel mcp`.
- **SQLite read-only boundary:** Execute every MCP `query` through `src/db/readonly.rs` (`SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only = ON`, authorizer allowlist, 5s timeout, row/byte caps). Re-run the read-only safety tests after any `src/db/` change.
- **Source lifecycle validation:** Every entry point (CLI, UI, MCP, daemon) changes Sources only through `SourceLifecycle` in `src/sources/`, which enforces `http(s)://` URL checks, the Private-origin rule (loopback/RFC1918/link-local/CGNAT/local hostnames, and any host name that resolves to such an address, refused unless `CITADEL_ALLOW_PRIVATE_ORIGINS=1`), and directory canonicalization for local Markdown folders. `OriginGate` applies the rule on `add` and before every web Sync; the clients in `src/ingest/web/connect.rs` apply it again when they connect and on every redirect. That rule lives only in `src/sources/origin.rs`: call `is_private_host` / `is_private_ip`, never copy the ranges; re-run `cargo test sources` after any `src/sources/`, `src/mcp/` or `src/ingest/` change.
- **FTS5 consistency:** Maintain `pages_fts` and `sections_fts` via SQLite triggers inside the same transaction as `pages`/`sections` writes. Keep `src/db/schema.sql` and `Docs/SPEC.md` in sync.
- **Diff hygiene:** Normalize line endings and strip volatile frontmatter timestamps before SHA-256 hashing; mark missing/failing pages `stale`/`error` rather than silently deleting them (without `--prune`, only pages stored through a symlink that leaves a local Source's root are deleted).
- **Zero-runtime footprint:** Keep the binary self-contained (`rusqlite` bundled, `rust-embed` offline UI assets, zero external CDNs, minimal idle RAM in `serve`/`daemon`). Chrome is the only external runtime: launch it solely through `RenderBrowser` in `src/ingest/browser.rs`, one private instance per `render_js` crawl, closed when the crawl ends; keep `--no-default-features` (lite) compiling and passing.

## Lessons
*(Updated via `Telemetry -> learn -> AgentRules`: add one crisp, positive rule per real check failure, audit finding, or runtime bug; prune entries once obsolete.)*
- Exclude concurrent Syncs only through the Sync claim (`sync_claims`, ADR-0001): call `SourceLifecycle::sync` (or `start_sync(..).claimed()` when the caller must answer before the Sync ends) and handle `AlreadySyncing`, never filter on `status = 'syncing'` or keep an in-memory set. Preserve unvisited pages (`MissingPagePolicy::Preserve`) when a web crawl reaches `max_pages` without `--prune`.
- Test redirect handling with hand-made `Page`s (`final_redirect_destination`), not the loopback fixture server: spider's SSRF guard refuses every redirect to a loopback or private address and records the page as status 599.
- Keep spider's own sitemap pass off on every crawl (`with_ignore_sitemap(true)` in `configure_website`); Citadel seeds from sitemaps itself. spider's pass reads the site root after a `sitemap.xml` 404 and spins forever when that body stalls (#23, spider-rs/spider#493).
- Start a launchd job whose binary changed by reloading it (`launchctl bootout`, then `bootstrap` retried until the teardown ends), as `Launchd::reload` in `src/daemon/service.rs` does (`Supervision` in `src/daemon/supervision.rs` decides when): launchd can refuse to spawn the swapped binary (`EX_CONFIG`, "needs LWCR update") while `kickstart` exits 0.
- Bind every server to loopback by default (`DEFAULT_SERVE_BIND` in `src/serve.rs`, which clap reads too): `serve` has no authentication. Keep `exposure_warning` on any other bind outside a container.
- Guard reads like writes: mount every UI, API and `/mcp` route behind `origin_host_guard` in `src/ui/mod.rs`, whatever its method. A `GET` under a foreign `Host` is how DNS rebinding reads the vault.
- Apply a host rule to the request-URI authority and to every `Host` header, through `require_loopback_authority` in `src/ui/mod.rs`: `axum::serve` also accepts HTTP/2 cleartext, where the host arrives as the authority.
- Judge a web Origin by the addresses its name resolves to, through `OriginGate::check` in `src/sources/origin.rs`, and check again at connect time (`PublicOnlyResolver` in `src/ingest/web/connect.rs`): the URL's text says nothing about where a name leads, and the answer can change after the check.
- Build both HTTP clients of a Sync (`seed_client`, `crawler_client` in `src/ingest/web/connect.rs`) for the `OriginRoute` the gate decided, with `.no_proxy()` and an explicit proxy only on `Proxied`; `Private` keeps reqwest's default proxy handling. reqwest otherwise reads proxy settings from the environment and the OS on its own, and a proxy resolves names unchecked.
- Put the `OriginRoute` the gate decided on the browser's command line too, through `route_args` in `src/ingest/browser.rs`: Chrome has its own network stack, ignores the proxy variables on macOS and resolves names itself, so a check that stands down for a proxy protects nothing when Chrome connects directly. Never put a proxy's credentials there: other local processes can read a command line.
- Trust a rendered page only through its `DocumentStamp` (`src/ingest/web.rs`), for storage (`check_rendered_documents`) and for links (`allows_links_of`): spider reads the DOM after Citadel's script and extracts links before Citadel sees the page, so the page's URL does not prove which document was read.
- Resolve every symlink of a local Source with `target_inside_root` in `src/ingest/local.rs` and read through the path it returns; report one that leaves the root as `PageIngestOutcome::Escaped`, so pages stored through it are deleted.
- Open every transaction that reads before it writes with `TransactionBehavior::Immediate` (as `write` in `src/sources/sync.rs` does): SQLite refuses to upgrade a deferred one while another Sync writes, at once and without `busy_timeout`, so parallel Syncs failed with "database is locked".
- Assert on returned values (a `warnings` list) rather than on captured `tracing` output; where only a log line exists, warm its callsite up first, as `Folders::new()` does in the `src/ingest/local.rs` tests. `tracing` caches callsite interest process-wide, so a per-thread subscriber alone can capture nothing.
- Write tests for every system with `testing::LiveProcess` and `testing::link_dir`; keep `cfg(unix)` only for modes, links to files, sockets, FIFOs, devices, launchd and systemd.
- Put the Windows calls std has no function for (the `unsafe` ones) in `src/windows.rs`, the only place for `unsafe` outside `tests/shutdown.rs`.
- Look up programs through `programs::candidates`, which knows the `PATHEXT` extensions of Windows.
- Compare folder Origins through `comparable_folder` in `src/sources/origin.rs`: an older version stored them as `\\?\C:\…`.
- Prove speed with `assert_time_ratio`, not with a number of seconds.
