# 10: MCP safety contract, read-only mode & stdio framing

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 5.1 config, Phase 5.2)

**What to build:** Add `mcp_read_only: bool` (`CITADEL_MCP_READ_ONLY=1`) to `VaultConfig` (`src/config.rs`) and update the MCP surface in `src/mcp/prompt.rs`, `src/mcp/mod.rs`, and `src/mcp/http.rs`. Add tool annotations, `manage` `safety_level` schema (omitting `manage` when read-only), concise untrusted-data prompt guidance (`<= 600` UTF-8 bytes delta), `QueryOptions::untrusted_data_notice`, read-only startup/query/reject behavior, `AlreadySyncing` update responses, `mcp_policy_rejected` structured warning logs with `transport`, buffered single-lock `write_json_frame`, background replay lifecycle in writable `stdio` mode, and `"read_only"` in `GET /mcp`.

**Blocked by:** 05 (Shared read-only SQLite allowlist & query framing notice), 09 (SourceLifecycle posture floor, async update & Sync-claim handover).

**Status:** done

- [x] Red tests first in `src/mcp/mod.rs`, `src/mcp/prompt.rs`, and `src/mcp/http.rs`.
- [x] `VaultConfig` adds `mcp_read_only: bool` loaded from `CITADEL_MCP_READ_ONLY=1`.
- [x] `src/mcp/prompt.rs` adds MCP tool `annotations` on `query` and `manage`, adds `safety_level` enum `["low", "medium", "high"]` to `manage`, omits `manage` when `mcp_read_only` is true, and adds untrusted-data guidance to `QUERY_DESCRIPTION` (`<= 600` UTF-8 bytes delta).
- [x] `src/mcp/mod.rs` sets `QueryOptions::untrusted_data_notice` on every `query` tool call and parses `ManageArgs.safety_level: Option<String>` via `SafetyLevel::from_str` (so `"none"` hits `PolicyRejected` and unknown values return invalid-arg error).
- [x] `call_manage_update` awaits `lifecycle.update(..., MutationPolicy::UntrustedAgent)` and returns `{"action": "update", "outcome": "already_syncing", "name": ..., "message": ...}` on `UpdateOutcome::AlreadySyncing`.
- [x] In read-only mode, `open_rw_db` is skipped at startup, `ensure_db_initialized` in `call_query_tool` is guarded by `if !config.mcp_read_only` (so a missing `vault.db` returns `NotFound` without creating the file), `manage` returns JSON-RPC `-32602` (`"Tool 'manage' is disabled in read-only MCP mode; available tools: query"`) and logs `mcp_policy_rejected`, and unknown-tool errors list only `query`.
- [x] In writable `stdio` mode, `open_rw_db` runs once at startup, `spawn_background_replay` starts after building the Tokio runtime and is cancelled/joined on stdin EOF before runtime teardown, and `ensure_db_initialized` opens RW only when `!db_path.exists()`.
- [x] Every `PolicyRejected` and read-only rejection emits `tracing::warn!(event = "mcp_policy_rejected", transport, tool, action, reason_code, url = scheme+host+path)` with `transport` (`"stdio"` or `"http"`) threaded from both transports.
- [x] `write_json_frame` serializes each JSON-RPC frame + `\n` into a `Vec<u8>` and writes under a single `stdout.lock()`, never holding `stdout.lock()` across `rt.block_on(...)`.
- [x] `GET /mcp` in `src/mcp/http.rs` includes `"read_only": config.mcp_read_only`.
- [x] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test mcp`, `cargo test --no-default-features mcp`.
