# 02: Vault total line

**Spec:** [source-storage-size-spec.md](../../NewFeatures/source-storage-size-spec.md)

**What to build:** under the Source list, in the terminal and in the Web UI, a total line shows two numbers: the sum of all Source sizes and the database file size, for example `Sources: 412.0 MB · database file: 530.4 MB`. The database file size is page count times page size, plus the write-ahead log file when it is not empty. Scripts get the totals from `citadel list --totals --json` (exact bytes); `citadel list --json` keeps returning a plain array. The Web UI gets the totals from a new read-only endpoint.

**Blocked by:** 01 (Size per Source in the list).

**Status:** done

- [x] Red tests first, at the vault read layer: a new read call returns both totals in bytes.
- [x] The Sources' total equals the sum of the per-Source sizes from ticket 01.
- [x] The database file size is at least the Sources' total.
- [x] An empty or missing vault returns zero totals without error; the terminal keeps saying there are no Sources, with no misleading total line.
- [x] `citadel list` prints the total line under the table.
- [x] `citadel list --totals --json` prints only the totals, as exact bytes; `citadel list --json` is unchanged.
- [x] One UI API test: the totals endpoint returns both numbers.
- [x] The Web UI shows the total line under the Source table.
- [x] Checks gate passes, including the `--no-default-features` build.
