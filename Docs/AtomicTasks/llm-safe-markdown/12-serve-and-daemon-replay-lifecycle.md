# 12: Serve & daemon background replay and safety logging

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 5.1 serve, Phase 5.3 daemon)

**What to build:** Wire the startup single-pass offline replay (`spawn_background_replay`) with graceful `CancellationToken` shutdown into `src/serve.rs` and `src/daemon/mod.rs`, ensure the daemon opens/migrates `vault.db` before starting its scheduler and watcher, and include safety summary fields in daemon Sync logs.

**Blocked by:** 09 (SourceLifecycle posture floor, async update & Sync-claim handover), 10 (MCP safety contract, read-only mode & stdio framing).

**Status:** todo

- [ ] Red tests first in `src/daemon/mod.rs` (and `src/serve.rs` where unit-testable) verifying startup migration + replay sweep, graceful cancellation on shutdown, and safety log emission.
- [ ] `src/serve.rs` calls `spawn_background_replay(config.clone(), stop_token.clone())` after `open_rw_db` and awaits the handle with a 2 s timeout after cancelling `stop_token` on shutdown.
- [ ] `src/daemon/mod.rs` runs `open_rw_db` at startup *before* spawning `run_scheduler`/`run_watcher` and spawns `spawn_background_replay(config.clone(), cancel_token.clone())` wired into the daemon's existing `CancellationToken` (joined with a 2 s timeout on shutdown).
- [ ] Daemon Sync summary logs include `safety_level`, `pages_with_strips`, and `new_safety_signals` (`INFO`; `WARN` only when `new_safety_signals > 0`).
- [ ] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test daemon`, `cargo test --no-default-features daemon`.
