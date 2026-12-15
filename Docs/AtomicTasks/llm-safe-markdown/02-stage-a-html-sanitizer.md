# 02: Stage A HTML & inline-CSS sanitizer

**Spec:** [llm-safe-markdown.md](../../NewFeatures/llm-safe-markdown.md) (Phase 1.4)

**What to build:** Implement `src/ingest/safety/html.rs` (exported via `src/ingest/safety/mod.rs`) with two `pub` building blocks ready for Stage B Markdown HTML checking and Phase 3 HTML extraction: a deterministic `inline_style_hiding(&str) -> Option<&'static str>` scanner (no backtracking regexes) and fused `lol_html` rule builders taking `rendered: bool` and `&mut SafetyReport`.

**Blocked by:** 01 (Safety policy core, covert-char cleaner & terminal escaper).

**Status:** done

- [x] Red tests first in `src/ingest/safety/html.rs` covering `inline_style_hiding` and `lol_html` rewriting at `none`, `low`, `medium`, and `high`, for both `rendered = false` and `rendered = true`.
- [x] `inline_style_hiding` strips `/*…*/` comments, decodes CSS hex escapes (e.g. `\6e one`), strips `!important`, and detects `display:none`, `visibility:hidden|collapse`, `content-visibility:hidden`, `opacity < 0.05` (numeric or `< 5%`), `font-size < 1px` (`0`, `< 1px`, `< 0.0625rem`/`em`, `< 5%`), `clip:rect(0…)`, `clip-path:inset(100%)|circle(0)|polygon(0 0)`, zero width/height paired with `overflow:hidden|clip`, `left|top|margin-left|text-indent` with `|value| >= 999px` (negative or positive), `transform:scale(0)|scaleX(0)|scaleY(0)|translate(±999px+)`, and transparent colors (`color:transparent`, CSS Color 4 slash-alpha `/ 0` or `/ 0%`, trailing `, 0`, `#RGB0`, `#RRGGBB00`).
- [x] `lol_html` rewriting tracks `removed_depth: Cell<usize>`, skips counting nested descendants while `removed_depth > 0` or `el.removed()`, and registers `el.on_end_tag(...)` to decrement only when `el.can_have_content()` is true (so void elements like `<meta>`, `<input>`, `<source>` never leak depth).
- [x] At `low+`, HTML comments are stripped via `lol_html::doc_comments!`.
- [x] At `medium+`, dangerous/hidden elements (`template`, `iframe`, `object`, `embed`, `math`, `canvas`, `head`, `meta`, `form`, `input`, `textarea`, `select`, `picture > source`, `[hidden]`, `[inert]`, inline-hidden `[style]`, and `[data-citadel-hidden="stealth"]` only when `rendered == true`) are removed; `aria-label`, `data-*`, and `on*` attributes are stripped; interactive containers (`[role="tabpanel"]` and `details` non-`summary` content tracked via `el.on_end_tag`) are exempt only from `[hidden]`/`display:none` and never from stealth CSS; `[aria-hidden="true"]` survives at `medium` (preserving KaTeX `.katex-html`).
- [x] When `rendered == false`, page-supplied `data-citadel-*` attributes are ignored and stripped so static pages cannot spoof interactive exemptions.
- [x] At `high`, `[aria-hidden="true"]`, `[data-citadel-hidden="interactive"]` (when `rendered == true`), interactive `[hidden]` nodes, and `[data-citadel-unwalked]` subtrees are removed.
- [x] Presence of `[data-citadel-unwalked]` on a rendered crawl records `html.visibility_budget_exceeded` once per page at every level.
- [x] Checks gate passes: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --no-default-features --all-targets -- -D warnings`, `cargo test ingest::safety`.
