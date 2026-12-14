# 13: Web UI security headers, `PATCH /api/sources/{id}` & safety controls

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 5.4)

**What to build:** Harden and extend the Web UI backend and embedded assets in `src/ui/mod.rs`, `src/ui/api.rs`, and `src/ui/assets/{index.html,app.js,style.css}`. Apply CSP (`default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'`), `X-Content-Type-Options: nosniff`, and `Referrer-Policy: no-referrer` on both `build_router` and `build_serve_router`, wire `CancellationToken` + `spawn_background_replay` into `run_ui_server`, add `PATCH /api/sources/{id}` and optional `safety_level` on `POST /api/sources`, expose safety fields on `PageDetailResponse`, fix NUL-byte placeholder forgery and protocol-relative `//` URLs in `app.js`, and add CSS-class-only Add/Edit controls, Source safety/pending badges, and the Knowledge Browser rule-count panel.

**Blocked by:** 09 (SourceLifecycle posture floor, async update & Sync-claim handover).

**Status:** todo

- [ ] Red tests first in `src/ui/mod.rs` and `src/ui/api.rs` covering security headers on both `build_router` and `build_serve_router`, `POST /api/sources` with valid/invalid `safety_level`, `PATCH /api/sources/{id}` status codes (`200`, `202`, `400`, `404`, `409`), list clearing (`[]`), `refresh_interval_secs: 0`, `PolicyRejected → 403`, and `PageDetailResponse` safety fields.
- [ ] Both `build_router` and `build_serve_router` emit `Content-Security-Policy`, `X-Content-Type-Options: nosniff`, and `Referrer-Policy: no-referrer`; `PATCH /api/sources/{id}` is mounted under `origin_host_guard`.
- [ ] `run_ui_server` wires a `CancellationToken` so shutdown cancels `spawn_background_replay` and awaits it with a 2 s timeout.
- [ ] `ApiError` maps `VaultError::PolicyRejected` to HTTP `403 Forbidden`; `POST /api/sources` accepts optional `safety_level` (`400 Bad Request` on invalid values).
- [ ] `PATCH /api/sources/{id}` resolves `{id}` via `resolve_source_name`, accepts `UpdateSourceRequest` (`safety_level`, `tags`, `max_pages`, `max_depth`, `render_js`, `include_patterns`, `exclude_patterns`, `refresh_interval_secs: Option<i64>` with `0` disabling schedule, `sync_now`), awaits `SourceLifecycle::update(..., TrustedHuman)`, and returns `409` on `AlreadySyncing`, `400` on invalid input, `404` on unknown `{id}`, `200 OK` (`source`, `previous_level`, `replayed_pages`, `notice`) when `sync_now` is false, and `202 Accepted` (`status: "syncing"`, `source`, `previous_level`) spawning `running.finish().await` when `sync_now` is true.
- [ ] `PageDetailResponse` exposes `applied_md_level`, `applied_html_level`, `stripped_count`, and `safety_rule_counts`; `/api/query` stays unframed on the shared allowlist.
- [ ] `app.js` replaces NUL bytes with `U+FFFD` before `renderInlineMarkdown` stashes `\u0000TOK<n>\u0000` placeholders and rejects protocol-relative `//` URLs in `sanitizeHref`; all new UI markup (Add/Edit dialogs with `"Save"` / `"Save & Sync"`, Source safety/pending badges, Knowledge Browser rule-count panel via `textContent`) uses CSS classes only with zero inline `style="..."`.
- [ ] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test ui`, `cargo test --no-default-features ui`.
