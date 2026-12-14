# 04: Schema, migration `0 → 1` & vault read models

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 2.1, 2.2, 2.4)

**What to build:** Add the v1 safety columns and updated `v_sources` view to `src/db/schema.sql`, implement concurrency-safe `init_db(conn: &mut Connection)` migration `0 → 1` and `check_schema_version` in `src/db/mod.rs`, and expose the new safety fields on `SourceRecord`, `SourceSummary`, and `PageListItem` in `src/ingest/mod.rs` and `src/ingest/read.rs` (updating any struct literals in tests/callers so the crate compiles cleanly).

**Blocked by:** 01 (Safety policy core, covert-char cleaner & terminal escaper).

**Status:** todo

- [ ] Red tests first in `src/db/mod.rs` and `src/ingest/read.rs` covering v0→v1 migration, brand-new vault init, concurrent startup race, idempotency, lock-free fast path, forward-version error, `v_sources` literal parity with `SANITIZER_VERSION`, and `read_vault_within` version checking.
- [ ] `src/db/schema.sql` adds `sources.safety_level` (`NOT NULL DEFAULT 'low'` with `CHECK`) and five `pages` columns (`applied_md_level`, nullable `applied_html_level`, `sanitizer_version`, `stripped_count`, `safety_rule_counts`) directly in `CREATE TABLE`, with no `ALTER TABLE`, `BEGIN`/`COMMIT`, or `PRAGMA`.
- [ ] `v_sources` adds `s.safety_level`, `COALESCE(SUM(...), 0) AS pages_with_strips`, and `COALESCE(SUM(...), 0) AS pending_resync_pages` using literal `1` matching `SANITIZER_VERSION` (verified by a unit test parsing `SCHEMA_SQL`), counting `s.kind = 'web' AND p.applied_html_level IS NULL` as pending; `pages.status` and `sync_runs` are unchanged.
- [ ] `init_db(conn: &mut Connection)` reads `PRAGMA user_version` lock-free (`> CURRENT_SCHEMA_VERSION` → `VaultError::Config`; `==` → `Ok(())` without taking a write lock), opens one `BEGIN IMMEDIATE` transaction when `<`, re-reads `PRAGMA user_version` inside the transaction, and cleanly handles both brand-new vaults (no backfill) and v0 vaults (`PRAGMA table_info`-gated `ALTER TABLE`, web sources set to `'medium'`, web pages set `applied_html_level = 'none'`, local pages left `NULL`, `v_sources` recreated, `user_version = 1`).
- [ ] `check_schema_version(conn)` returns `VaultError::Config` naming `citadel sync --all` when `< CURRENT_SCHEMA_VERSION` and a distinct newer-vault `VaultError::Config` when `>`.
- [ ] `SourceRecord` gains `#[serde(default)] safety_level`, `SourceSummary` gains `safety_level`, `pending_resync_pages`, `pages_with_strips`, and `PageListItem` gains `#[serde(default)] stripped_count`; `SOURCE_COLUMNS`, `PAGE_LIST_SELECT`, `select_source_summaries`, `select_source_detail`, mappers, and `read_vault_within` (calling `check_schema_version`) are updated.
- [ ] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test db:: ingest::read`, `cargo test --no-default-features db::`.
