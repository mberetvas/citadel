# 03: Breakdown for one Source

**Spec:** [source-storage-size-spec.md](../../NewFeatures/source-storage-size-spec.md)

**What to build:** the single-Source view, `citadel list <name>` and the Web UI Source detail, splits the Source's size into four parts: page text, sections, search index and last changes. The parts add up to the size shown in the list. `citadel list <name> --json` and the UI detail response carry each part in exact bytes.

**Blocked by:** 01 (Size per Source in the list).

**Status:** ready-for-agent

- [ ] Red tests first, at the vault read layer: the Source detail carries the four parts in bytes.
- [ ] The four parts add up to the Source's size from ticket 01.
- [ ] A Source with Pages but no stored changes shows 0 for last changes.
- [ ] `citadel list <name>` prints the four parts in fitting units.
- [ ] `citadel list <name> --json` carries the four parts as exact bytes.
- [ ] The Web UI Source detail shows the four parts.
- [ ] Checks gate passes, including the `--no-default-features` build.
