# 05: Shared read-only SQLite allowlist & query framing notice

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 2.3)

**What to build:** Replace the read-only SQLite authorizer check in `src/db/readonly.rs` with one shared fail-closed allowlist across MCP, `citadel query`, and the Web UI SQL Explorer, enforce `check_schema_version` before installing the authorizer, and add optional `untrusted_data_notice` support on `QueryOptions`/`QueryResult` with exact serialized byte accounting against the 100 KiB (`DEFAULT_MAX_PAYLOAD_BYTES`) cap while keeping `fit_row_to_budget` unchanged.

**Blocked by:** 04 (Schema, migration `0 → 1` & vault read models).

**Status:** done

- [x] Red tests first in `src/db/readonly.rs` covering allowed/denied tables, `COUNT(*)`/`EXISTS`/CTEs, `ATTACH`/non-`main` DB denial, `sync_claims` denial, FTS5 `bm25`/`snippet`, `json_each`, schema parity, pre-authorizer `check_schema_version`, and exact 100 KiB payload cap with `untrusted_data_notice`.
- [x] `authorize_action` checks `matches!(ctx.database_name, None | Some("main"))` and allows only `sources`, `v_sources`, `pages`, `sections`, `pages_fts`, `pages_fts_data`, `pages_fts_idx`, `pages_fts_docsize`, `pages_fts_config`, `sections_fts`, `sections_fts_data`, `sections_fts_idx`, `sections_fts_docsize`, `sections_fts_config`, `page_revisions`, `v_recent_changes`, `sync_runs`, `json_each`, `json_tree`, `sqlite_master`, `sqlite_schema`.
- [x] Every other table (including `sync_claims` and `""` column reads from `COUNT(*)`/`EXISTS`) is denied with `"Query denied: table '{table}' is not accessible in read-only queries"`.
- [x] `check_schema_version(&conn)` runs before `conn.authorizer(...)` is installed so outdated/newer vaults return actionable `VaultError::Config` instead of a cryptic authorizer or missing-column error.
- [x] `QueryResult` gains `#[serde(skip_serializing_if = "Option::is_none")] pub untrusted_data_notice: Option<String>` populated from `QueryOptions::untrusted_data_notice`, and `compute_envelope_bytes` deducts its exact serialized byte length from `DEFAULT_MAX_PAYLOAD_BYTES` (keeping `fit_row_to_budget` untouched).
- [x] Checks gate passes (including `AGENTS.md` SQLite read-only safety tests): `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test db::readonly`, `cargo test --no-default-features db::`.
