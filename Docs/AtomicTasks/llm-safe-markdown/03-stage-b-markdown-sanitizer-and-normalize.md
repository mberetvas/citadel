# 03: Stage B Markdown sanitizer, diff checker & `normalize_and_sanitize`

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 1.2, 1.5, 1.6)

**What to build:** Implement `src/ingest/safety/markdown.rs` (`sanitize_markdown_body` and `diff_contains_disallowed_content`), add `normalize_and_sanitize` to `src/ingest/normalize.rs` (keeping `normalize_markdown` as a thin wrapper at `SafetyLevel::None`), and add `DocKind`, `DocInput`, and `sanitize_document` to `src/ingest/safety/mod.rs` (with a temporary Phase 1 `DocKind::Html` stub that ticket 06 replaces with `extract_html_markdown_and_title`), plus re-exports in `src/ingest/mod.rs`.

**Blocked by:** 02 (Stage A HTML & inline-CSS sanitizer).

**Status:** done

- [x] Red tests first in `src/ingest/safety/markdown.rs` and `src/ingest/normalize.rs`.
- [x] `sanitize_markdown_body` slices YAML `---` frontmatter before parsing (stripping non-title frontmatter keys at `high`; Hugo/Zola `+++` TOML blocks go through body Markdown rules), uses `pulldown_cmark` `into_offset_iter()` with tables/strikethrough/tasklists/footnotes enabled, and never edits `Tag::CodeBlock(_)` (fenced or indented) or `Event::Code`.
- [x] HTML comments are stripped at `low+`; at `medium+`, a `(lowercase_tag_name, depth)` stack tracks open hidden/dangerous HTML elements across blank lines until the matching closing tag or EOF, discarding enclosed text; `<details>` with `hidden` or stealth `inline_style_hiding` is rejected before projecting safe structural tags (`<details>`, `<summary>`, `<kbd>`, `<br>`, attributes removed); all raw HTML is removed at `high`.
- [x] Dangerous URI schemes outside `http`, `https`, `mailto`, relative, `#` are defanged in inline links, autolinks, and `Parser::reference_definitions()` (including multi-line and HTML-entity-decoded definitions outside code blocks/spans); link/image title tooltips are stripped at `medium+`.
- [x] External images (`http://`, `https://`, protocol-relative `//...`) are replaced at `medium` with `[Image: <sanitized alt <=200>]` or `[Image]` (avoiding nested `[[...]]` or overlapping spans inside outer `Tag::Link` badges, with disallowed outer link scheme taking precedence); all images are stripped at `high`.
- [x] Repetition runs > 200 chars outside code blocks and GFM table delimiter rows are capped at `high`; dangling `` ` ``/`~` fences are repaired at EOF at `low+`.
- [x] `diff_contains_disallowed_content` skips `---`/`+++`/`@@`, strips one leading `+`/`-`/` ` on every remaining line, and checks covert chars, HTML comments, hidden/dangerous HTML/styles, dangerous URIs, and (at `high`) images/repetition without fence repair or fence-state skipping (catching payloads after ```` +``` ```` while preserving clean half-fenced hunks).
- [x] `normalize_and_sanitize` runs in exact order: `sanitize_covert_chars` → `strip_volatile_frontmatter` → `extract_frontmatter_title` (scrubbed + capped at 300 chars) → `sanitize_markdown_body` → H1 fallback title (post-Stage B, scrubbed + capped at 300 chars) → `normalize_whitespace` → `sha256_hex` → `count_words`.
- [x] `sanitize_document` enforces `MAX_RAW_HTML_BYTES` on HTML input and `policy.max_page_bytes` on Markdown input (returning `SafetyError::PageTooLarge`), delegating to `normalize_and_sanitize`.
- [x] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --no-default-features --all-targets -- -D warnings`, `cargo test ingest::safety ingest::normalize`.
