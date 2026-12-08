# Spec: storage size per Source

> **Status:** Ready for agent
> **Date:** 2026-12-08
> **Brief:** [source-storage-size.md](./source-storage-size.md)
> **Stage:** `Idea -> PRD -> [TechSpec] -> AtomicTasks -> ...`
> **Tasks:** [Docs/AtomicTasks/source-storage-size/](../AtomicTasks/source-storage-size/)

## Problem Statement

My vault holds Sources that range from one Page to more than a thousand. Nothing tells me how much storage each Source takes, or how much the vault takes in total. Before I remove or prune a Source, I cannot tell what that would free. When the vault file grows, I cannot tell which Source caused it, or whether the file holds unused space.

## Solution

The Source list, in the terminal and in the Web UI, shows a size for each Source and a total line under the table. The total shows two numbers: the sum of the Sources' sizes and the size of the database file, so a gap shows up at once. The detail view of one Source splits its size into four parts: page text, sections, search index and last changes. Sizes appear in a fitting unit (B, KB, MB, GB). The machine-readable outputs carry exact byte counts.

A Source's size is an estimate of what removing it would free. It counts every Page the Source keeps: active, Stale and Error pages.

## User Stories

1. As a user, I want a size column in `citadel list`, so that I can see which Sources are large.
2. As a user, I want a total line under `citadel list`, so that I can see how much storage all Sources take together.
3. As a user, I want the total to show the database file size next to the Sources' sum, so that I can see storage the Sources do not explain.
4. As a user, I want each size in a fitting unit, so that a one-Page Source reads "12 KB" and not "0.0 MB".
5. As a user, I want large Sources shown in MB or GB, so that I can read them at a glance without counting digits.
6. As a user, I want the size to count Stale and Error pages too, so that the number matches the space the Source really holds.
7. As a user, I want the size of a Source to drop to about zero from the total when I remove it, so that the number predicts what removal frees.
8. As a user, I want `citadel show <name>` to show the four parts of a Source's size, so that I can see why it is large.
9. As a user, I want the four parts to add up to the Source's size, so that the breakdown is easy to trust.
10. As a user, I want to see the search index share as its own part, so that I understand the index is a large part of the cost.
11. As a user, I want to see the last-changes part, so that I can tell whether stored diffs take noticeable space.
12. As a user, I want the Web UI Source table to show a size column, so that I get the same view as in the terminal.
13. As a user, I want the Web UI to show the same total line with both numbers, so that the two screens agree.
14. As a user, I want the Web UI Source detail to show the four parts, so that I can investigate a Source without the terminal.
15. As a user, I want the terminal and the Web UI to show the same numbers for the same vault, so that I never wonder which is right.
16. As a script author, I want `citadel list --json` to include exact byte counts per Source, and `citadel show <name> --json` per part, so that I can compute my own reports.
17. As a script author, I want exact bytes, not rounded strings, in JSON, so that sums and comparisons are precise.
18. As a script author, I want the JSON vault totals as exact bytes too, so that I can track growth over time.
19. As a user with an empty vault, I want the list to keep saying there are no Sources, with no misleading total, so that an empty vault reads clearly.
20. As a user with a vault that does not exist yet, I want `citadel list` to work as it does today, so that the new column does not add an error.
21. As a user, I want a Source that never synced to show a size of 0 B, so that new Sources are not confused with broken ones.
22. As a user, I want the size to update after every Sync, so that the column reflects what is stored now.
23. As a user, I want `citadel list` to stay fast on a vault with thousands of Pages, so that the new column does not slow my daily command.
24. As a user, I want the size shown while a Source is syncing, so that I can watch it grow without errors.
25. As a user, I want the database file size to include the write-ahead log when it has content, so that the total matches what the folder holds.
26. As an agent, I want the MCP `query` view of Sources to stay unchanged, so that my existing queries keep working.
27. As an agent, I want the MCP prompt and skill documentation to stay accurate, so that I do not look for size columns that are not there.
28. As a user of the lite build, I want sizes to work without the browser feature, so that both builds behave the same.
29. As a maintainer, I want sizes computed only through read-only access, so that listing never changes the vault.
30. As a maintainer, I want the Web UI's existing Source list response to keep its shape, so that the UI and any other client do not break.

## Implementation Decisions

- **One shared read seam.** Sizes are computed in the vault read layer that already serves the Source list and the Source detail to both the CLI and the Web UI. No screen computes sizes on its own.
- **Source summary gains a size.** Each Source summary carries its total size in bytes. The Source detail carries a breakdown with four parts in bytes: page text, sections, search index share and last changes. The parts add up to the total.
- **Vault totals are a separate read call.** A new read function returns the vault storage totals: the sum of all Source sizes and the database file size, both in bytes. The existing list function keeps returning a plain list, so the Web UI's list response keeps its shape. The Web UI gets the totals from a new read-only endpoint. Scripts get them from `citadel list --totals --json`; `citadel list --json` keeps returning a plain array, so existing scripts do not break.
- **What each part counts.**
  - Page text: the byte length of each Page's Markdown body, title and URI.
  - Sections: the byte length of each Section's Markdown body, heading and heading path.
  - Last changes: the byte length of the stored diff for each of the Source's Pages.
  - Search index share: the total size of the two FTS5 indexes, measured from their stored index blocks, split across Sources by each Source's share of indexed text bytes.
  - Every Page counts, whatever its status (active, Stale, Error).
- **Why an estimate.** The bundled SQLite build has no table that reports exact per-table disk use. Stored bytes plus an index share come close to what removing a Source frees. SQLite's own page and B-tree overhead is not assigned to Sources. On the author's vault, the parts summed to about 265 MB against a 336 MB file.
- **Database file size.** What the vault takes on disk: the size of the database file plus the size of its write-ahead log file (0 when there is none). Page count times page size is not used: it already counts pages that live only in the write-ahead log, so adding the log would count them twice.
- **Display.** A shared formatter turns bytes into a fitting unit: B, KB, MB or GB, base 1024, one decimal above bytes. The terminal table gets a `SIZE` column. A total line under the table reads like `Sources: 412.0 MB · database file: 530.4 MB`. The single-Source text view lists the four parts. The Web UI shows the same column, total line and breakdown, using the same rules.
- **MCP contract unchanged.** The `v_sources` view, the MCP `query` and `manage` contracts, the MCP prompt and the bundled skill do not change.
- **Read-only boundary.** Size reads use the existing read path and need no writes. The MCP read-only allowlist is not involved.
- **Release.** The shipped binary changes, so the PR bumps the minor version, and the version tag is pushed after merge.

## Testing Decisions

- **Good tests check what a user or caller sees:** the bytes and totals the read layer returns, and the text the screens print. They do not check which SQL ran or how the index share is computed inside.
- **Main seam: the vault read layer.** Tests build a small temporary vault, add Sources and Pages through the normal paths, then check the returned sizes. Cases:
  - An empty or missing vault returns no Sources and zero totals, without error.
  - A Source with no Pages has size 0.
  - Adding Pages raises that Source's size and leaves other Sources unchanged.
  - The four parts add up to the Source's total.
  - Stale and Error pages count toward the size.
  - The sum of Source sizes equals the Sources' total in the vault totals.
  - The database file size is at least the Sources' sum.
  - Removing a Source lowers the Sources' sum by that Source's size.
- **Thin display tests.** The byte formatter (unit boundaries, rounding, zero). The terminal table includes the `SIZE` column and the total line. The single-Source text view shows the four parts. The JSON output carries exact byte fields.
- **Web UI.** One API test that the totals endpoint returns both numbers, and that the Source list keeps its shape with the new size field. A headless Chrome screenshot for HumanAudit, per the review guide.
- **Prior art.** The existing list and detail tests in the vault read layer, which build temporary vaults. The terminal table rendering tests in the CLI module. The UI module's API tests.
- **Gate.** Format check, Clippy with warnings denied, the full test suite, and the lite build.

## Out of Scope

- A command that compacts the database or reclaims unused space. The total line shows when that would help; it can be a later feature.
- Exact per-table disk use, which needs a different SQLite build.
- Size columns in the MCP `query` view or the MCP prompt.
- Sorting or filtering the Source list by size.
- Disk use of a local Markdown folder's original files. Only what Citadel stores counts.
- Size history or growth charts.

## Further Notes

- The grilling session on 2026-12-08 settled the six decisions recorded in the brief.
- The author's vault today has almost no unused space (12 free database pages), so a compact command would free little now.
- A later GitHub repository Source type gets sizes for free through the same read seam.
