# 11: CLI safety flags, `citadel edit`, `citadel inspect` & terminal escaping

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 5.3 CLI & updater)

**What to build:** Update `src/cli/mod.rs` and `src/update/mod.rs` to add human-facing safety controls and terminal output escaping. Dispatch `Commands::Mcp { read_only }` before locking `std::io::stdout()`, add `--safety-level` on `add`, `--read-only` on `mcp`, `--mcp-read-only` on `serve`, add `citadel edit` and `citadel inspect`, add `SAFETY`/`STRIPS` columns to `list`/`show` and safety stats to Sync summaries, escape remote text and `query --format table` cells through `format_terminal_escaped`, and print a `citadel skill install --force` reminder after `citadel update`.

**Blocked by:** 10 (MCP safety contract, read-only mode & stdio framing).

**Status:** done

- [x] Red tests first in `src/cli/mod.rs` and `src/update/mod.rs` covering `citadel edit`, `citadel inspect`, `--safety-level`, `--read-only`/`--mcp-read-only`, terminal escaping in `list`/`show`/`query --format table`, and the post-update skill reminder.
- [x] `run_cli` resolves `VaultConfig::resolve(cli.data_dir)?` and dispatches `Commands::Mcp { read_only }` *before* locking `std::io::stdout()` (invoking `crate::mcp::run_stdio_server(&config)` directly while keeping `Commands::Mcp` in `run_cli_with_writer` for tests); `should_check_update` matches `Commands::Mcp { .. }` and excludes `Commands::Inspect { .. }`.
- [x] `citadel add --safety-level` shows fidelity one-liners in `--help`; `citadel mcp --read-only` and `citadel serve --mcp-read-only` set `config.mcp_read_only = true`.
- [x] `citadel edit <name>` supports `--safety-level`, `--tags`/`--clear-tags`, `--max-pages`, `--max-depth`, `--render-js <true|false>`, `--include`/`--clear-include`, `--exclude`/`--clear-exclude`, `--interval <duration|0>` (via `ingest::parse_duration_secs`, `0` disabling scheduled Sync), and `--sync`, calling `SourceLifecycle::update` (`TrustedHuman`), rejecting conflicting `--clear-*` flags, exiting non-zero on `AlreadySyncing`, and printing updated level plus `replayed_pages`, `notice`, or Sync summary.
- [x] `citadel inspect <file|-> [--as html|md] [--safety-level <level>]` defaults to `high`, infers `--as` (`html` for `.html`/`.htm`, else `md`, required for `-`), bounds file reads via `fs::metadata` and stdin via `Read::take((limit + 1) as u64)` (`limit` = `MAX_RAW_HTML_BYTES` for HTML or `md` at `none`, else `policy.max_page_bytes`), runs `sanitize_document` with `https://inspect.local/` (HTML) and `SafetyReport::capturing()` with no DB or network, prints `level`, `input_kind`, `stripped_count`, sorted rule counts, escaped snippets, and `"+N more snippets omitted"` when capped, and exits non-zero on `PageTooLarge` or invalid args.
- [x] `citadel list` shows `SAFETY` (appending `*` when `pending_resync_pages > 0`) and `STRIPS`; `citadel show` displays the safety header and `STRIPS` column; Sync summaries include safety stats; remote `uri`, `title`, `error_message`, `warnings`, and `citadel query --format table` cells pass through `format_terminal_escaped`.
- [x] `src/update/mod.rs` prints a reminder after an update to run `citadel skill install --force`.
- [x] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test cli update`, `cargo test --no-default-features cli update`.
