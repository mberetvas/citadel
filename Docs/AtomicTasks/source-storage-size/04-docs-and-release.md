# 04: Docs and release

**Spec:** [source-storage-size-spec.md](../../NewFeatures/source-storage-size-spec.md)

**What to build:** the docs describe the new size column, total line, breakdown and `--totals` flag, and the shipped binary gets a new minor version, ready to tag after merge.

**Blocked by:** 02 (Vault total line), 03 (Breakdown for one Source).

**Status:** ready-for-agent

- [ ] `Docs/SPEC.md` describes the size reading, the estimate, the totals endpoint and the CLI output.
- [ ] The README mentions the size column and total line where it shows `citadel list`.
- [ ] The minor version is bumped, following the Release Process in `Docs/SPEC.md`.
- [ ] HumanAudit evidence per `REVIEW.md`: a headless Chrome screenshot of the Source table with sizes and the total line, and `citadel list` output from a real vault.
- [ ] Checks gate passes.
- [ ] After merge: the `vX.Y.0` tag is pushed.
