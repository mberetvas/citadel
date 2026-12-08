# Feature brief: storage size per Source

> **Status:** Agreed (grilling session, 2026-12-08); input for SPEC and AtomicTasks
> **Date:** 2026-12-08
> **Stage:** `Idea -> [PRD] -> TechSpec -> AtomicTasks -> ...`

## 1. Goal
Show how much storage each Source takes, and how much the vault takes in total.

## 2. Why
- The vault holds Sources from one page up to more than 1,000 pages (`dlthub`). Nothing shows which ones are large.
- Before you remove or prune a Source, you want to know how much space that frees.

## 3. User stories
- As a user, `citadel list` shows a size per Source and a total line under the table.
- As a user, the Web UI Source table shows the same column and total.
- As a user, the detail view of one Source splits its size into page text, sections, search index and last changes.
- As a user, the total shows both the Sources' sum and the database file size, so I can see unused space.

## 4. Decisions

| # | Decision | Choice |
|---|---|---|
| 1 | Where it shows | CLI `list` and the Web UI Source table, each with a total line. MCP and `v_sources` stay unchanged. |
| 2 | What one Source's size counts | Page text, sections, page revisions, and an estimated share of the two FTS5 indexes. It counts every Page the Source keeps (active, stale and error). It is close to what removing the Source would free. |
| 3 | What the total shows | Both numbers: `Sources: 412 MB · database file: 530 MB`. |
| 4 | Units | The fitting unit per value (B, KB, MB, GB). `--json` and the UI API return exact bytes. |
| 5 | Single-Source view | `citadel show <name>` and the UI detail show the four parts: page text, sections, search index, last changes. |
| 6 | Out of scope | No compact/`VACUUM` command. A later feature can add it once the totals show it is worth doing. |

## 5. Approach (to be settled in SPEC)
The bundled SQLite build has no `dbstat` table, so exact per-table disk use is not available. Sizes are estimates from stored bytes:

- **Page text:** `SUM(length(CAST(content_md AS BLOB)) + length(title) + length(uri))` over `pages`.
- **Sections:** the same over `sections` (`content_md`, `heading_path`, `heading`).
- **Last changes:** `SUM(length(unified_diff))` over `page_revisions` joined to the Source's pages.
- **Search index share:** the total FTS5 index size (`SUM(length(block))` from `pages_fts_data` and `sections_fts_data`), split across Sources by their share of indexed text bytes.
- **Database file:** the size of `vault.db` on disk plus the `-wal` file size, if present (`page_count * page_size` would count WAL-only pages twice).

Keep this read-only and in the read path (`src/ingest/read.rs`), not in the `v_sources` view, so the MCP `query` contract stays the same.

## 6. Acceptance criteria
- `citadel list` has a `SIZE` column and a total line with the Sources' sum and the database file size.
- `citadel list --json` includes exact byte counts per Source; `citadel show <name> --json` per part.
- The Web UI Source table has a size column and a total.
- The detail view of one Source shows the four parts, and they add up to its size.
- Removing a Source lowers the Sources' sum by about that Source's size.
- The `--no-default-features` (lite) build compiles and passes.
- The binary changes, so the version is bumped and tagged on merge.
