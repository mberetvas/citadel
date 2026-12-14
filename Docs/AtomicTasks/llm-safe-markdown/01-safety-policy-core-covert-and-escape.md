# 01: Safety policy core, covert-char cleaner & terminal escaper

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 1.1, 1.2, 1.3, 1.6)

**What to build:** Add the shared safety policy types, error taxonomy, covert-character cleaner, and terminal escape helper with zero changes to existing ingest or CLI output yet. In `src/error.rs`, add `VaultError::PolicyRejected { reason_code: &'static str, message: String }` with the 7 stable reason codes. In `src/ingest/safety/mod.rs` (exported via `pub mod safety;` in `src/ingest/mod.rs`), define `SafetyLevel` (`None`, `#[default] Low`, `Medium`, `High`, ordered `None < Low < Medium < High`, lowercase serde, `Display`/`FromStr`, `default_for(SourceKind)`), `SANITIZER_VERSION: u32 = 1`, `MAX_RAW_HTML_BYTES: usize = 16 * 1024 * 1024`, `SafetyPosture`, shared HTML marker constants (`data-citadel-hidden`, `data-citadel-hidden-reason`, `data-citadel-unwalked`), `SafetyPolicy` (`SafetyLevel::policy()`), `RuleId`, `SafetyReport` (with `capturing()`, `MAX_SNIPPETS_PER_PAGE = 50`, `MAX_SNIPPET_BYTES = 200`), and `SafetyError::PageTooLarge`. In `src/ingest/safety/covert.rs`, implement `sanitize_covert_chars` with a zero-allocation fast path. In `src/cli/escape.rs` (exported via `pub mod escape;` in `src/cli/mod.rs`), implement `format_terminal_escaped` and table width calculation on escaped text.

**Blocked by:** None (can start immediately).

**Status:** todo

- [ ] Red tests first in `src/ingest/safety/covert.rs`, `src/ingest/safety/mod.rs`, and `src/cli/escape.rs`.
- [ ] `VaultError::PolicyRejected` defines all 7 stable reason codes (`safety_level_none_forbidden`, `safety_level_below_default`, `posture_floor_violation`, `level_downgrade_forbidden`, `render_js_downgrade_forbidden`, `remove_above_default_posture`, `mcp_read_only`).
- [ ] `SafetyLevel` implements `Default` (`Low`), `Ord` (`None < Low < Medium < High`), `Display`, `FromStr`, lowercase serde, `default_for(Web) == Medium`, `default_for(Local) == Low`, and `SafetyPosture::weaker_than`.
- [ ] `SafetyReport::default()` does not allocate snippets; `SafetyReport::capturing()` caps at 50 snippets and 200 UTF-8 bytes (char-boundary truncation appending `"…"`), recording `truncated_snippets`.
- [ ] `sanitize_covert_chars` returns `Cow::Borrowed` when no candidate codepoint or `ESC` byte appears.
- [ ] `sanitize_covert_chars` strips ANSI CSI and OSC/DCS/APC/PM sequences (bounding unterminated OSC/DCS/APC/PM at `\n` or 256 bytes), Unicode tags `U+E0000..=U+E007F`, supplementary variation selectors `U+E0100..=U+E01EF`, BiDi overrides/isolates/marks, invisible formatters, and C0/C1 controls including `0x7F` (keeping `\t`/`\n`/`\r`).
- [ ] `sanitize_covert_chars` strips `U+FE00..=U+FE0D`, allows at most one `U+FE0E`/`U+FE0F` immediately after an emoji/keycap base, and strips `U+200C`/`U+200D` when adjacent to ASCII or in consecutive runs while keeping single emoji ZWJ sequences and Indic joiners.
- [ ] `format_terminal_escaped` renders `ESC`, C0/C1 (`0x7F` included), BiDi, zero-width, variation selectors, and tag characters as `\x1b` / `\u{XXXX}` tokens and computes table column widths on the escaped string.
- [ ] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --no-default-features --all-targets -- -D warnings`, `cargo test ingest::safety cli::escape`.
