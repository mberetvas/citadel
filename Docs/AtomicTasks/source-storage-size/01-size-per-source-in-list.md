# 01: Size per Source in the list

**Spec:** [source-storage-size-spec.md](../../NewFeatures/source-storage-size-spec.md)

**What to build:** `citadel list` and the Web UI Source table each show a size per Source, in a fitting unit (B, KB, MB, GB). `citadel list --json` and the UI's Source list response carry the exact size in bytes per Source. The size counts every Page the Source keeps (active, Stale, Error): page text, sections, last changes, and an estimated share of the two FTS5 search indexes. This ticket adds the size reading once, in the vault read layer, and the shared byte formatter; both screens use them.

**Blocked by:** None (can start immediately).

**Status:** ready-for-agent

- [ ] Red tests first, at the vault read layer, on a temporary vault.
- [ ] A Source with no Pages has size 0; an empty or missing vault lists no Sources without error.
- [ ] Adding Pages to one Source raises its size and leaves other Sources unchanged.
- [ ] Stale and Error pages count toward the size.
- [ ] Removing a Source lowers the sum of the remaining sizes by that Source's size.
- [ ] Byte formatter tests: zero, unit boundaries (base 1024), one decimal above bytes.
- [ ] `citadel list` shows a `SIZE` column; `citadel list --json` stays a plain array and gains an exact byte field per Source.
- [ ] The Web UI Source table shows the size; the Source list response keeps its shape plus the new field.
- [ ] `v_sources`, the MCP contracts, the MCP prompt and the bundled skill are unchanged.
- [ ] `citadel list` stays fast on the real vault (thousands of Pages).
- [ ] Checks gate passes, including the `--no-default-features` build.
