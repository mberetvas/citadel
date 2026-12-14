# 08: Origin coverage normalization & offline stored-page replay

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 4.1, 4.2)

**What to build:** Implement canonical origin coverage keys in `src/sources/origin.rs` and the offline stored-page re-sanitization engine in `src/sources/replay.rs` (exported from `src/sources/mod.rs`). In `origin.rs`, strip `#fragment` and trailing domain `.` (strictly on `url::Host::Domain`) in `parse_web_origin` while keeping `?query`, and add `origin_coverage_key(url) -> (String, Option<u16>, String, bool)`. In `replay.rs`, implement `resanitize_stored_with_claim`, `resanitize_stored`, and `spawn_background_replay` using keyset-paginated 200-row batches over non-empty pages (`active`, `stale`, `error`) filtered in Rust by `SafetyLevel` enum rank.

**Blocked by:** 07 (Local ingest, persistence safety tracking & diff suppression).

**Status:** done

- [x] Red tests first in `src/sources/origin.rs` and `src/sources/replay.rs`.
- [x] `parse_web_origin` strips `#fragment` and trailing domain `.` (`url::Host::Domain` only) while preserving `?query`.
- [x] `origin_coverage_key` ignores `http`/`https` scheme, default ports (`80`/`443`), trailing domain `.`, query, and fragment; percent-decodes unreserved ASCII (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`), folds path ASCII to lowercase, collapses consecutive `/` runs (`//docs/` → `/docs/`), applies trailing-`/` boundary normalization (`/doc` never matches `/docs`), and sets `has_residual_percent_escape = true` whenever any `%` remains in the path.
- [x] `resanitize_stored_with_claim` scans `WHERE source_id = ?1 AND content_md != '' AND id > ?2 ORDER BY id ASC LIMIT 200` (advancing `last_id` to max raw `id` per batch until an empty batch, checking `stop` between batches), filters in Rust by `applied_md_level < target || (target != None && sanitizer_version < SANITIZER_VERSION)`, and skips already-synced pages without writing.
- [x] Replay runs Stage B (`normalize_and_sanitize`, skipping `max_page_bytes`) on stored `content_md`/`title`, updates `pages.title`/`pages_fts` on title-only scrubs without re-splitting `sections`, re-splits `sections` in the same transaction when `content_md` changes, stamps `applied_md_level = max(old, target)`, `sanitizer_version = SANITIZER_VERSION`, `stripped_count`, and `safety_rule_counts`, leaves `applied_html_level` untouched, never inserts `page_revisions` rows or bumps `last_changed_at`, and scrubs existing `unified_diff` in place via `diff_contains_disallowed_content`.
- [x] Tests verify: Sync-claim skip (`Ok(None)` on `AlreadySyncing`), >200 already-synced pages ahead of an unsynced page never looping/skipping, web `medium → high` updating `applied_md_level = high` while keeping `applied_html_level = medium` without looping, oversized stored pages cleaned and stamped without looping, empty Error pages ignored, and clean resume after `CancellationToken` stop.
- [x] `spawn_background_replay` performs a single pass over all Sources ordered by `id`, acquiring each Source's `ClaimGuard` and skipping `AlreadySyncing`, stopping cleanly on `CancellationToken`.
- [x] Checks gate passes (including `AGENTS.md` Source lifecycle tests): `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test sources`, `cargo test --no-default-features sources`.
