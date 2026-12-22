# verify-quotes: check an answer's quotes against the vault

Branch `mb/feat-verify-quotes`, from `main` @ fbd5884.

## Problem

An agent answers "the docs say '…'". Nothing checks that the docs say it. The quote may be invented, or may have been true until the page changed last week.

## How it differs

- [quote-guard](https://github.com/Ayubjon/quote-guard) checks quotes, but only against source files you pass by hand. It has no index, no provenance and no notion of a page that changed.
- [Grounded Docs](https://github.com/arabold/docs-mcp-server), [Context7](https://github.com/upstash/context7) and [Ref](https://docs.ref.tools/context/mcp/tools) retrieve docs; their documented commands and tools do not check an answer afterwards.
- Citadel already stores the pages, their status and the last diff, so it can tell "never said" from "no longer says".

## Behaviour

`citadel verify <FILE|-> [--source <name>]... [--min-words <n>] [--json]`

1. **Input.** A Markdown or text file, or stdin with `-`. At most 1 MiB; more is refused, reading no further than the limit plus one byte. Invalid UTF-8 is read lossily.
2. **What is a quote.**
   - A block quote: one quote per outermost block quote. An attribution is not part of the quote: the last line of a block quote that has at least one other text line, when that line starts (not in code) with `—`, `–` or `--` followed by whitespace. A quote's only line is never an attribution.
   - An inline span in prose between `"…"` or `“…”`, within one block (paragraph, list item, table cell, heading). Straight marks pair in order within the block; an odd leftover quotes nothing, and a mark right after a digit does not open a quote (`12"`). Of nested curly quotes, the outermost span is the quote. Spans inside a block quote are not extracted a second time.
   - Text in code spans is kept as text when it sits inside a quote. Quote marks inside code spans and code blocks never open or close a quote.
   - Quotes with fewer than `--min-words` words (default 4, minimum 1) are not checked; the report counts them as `skipped`. In scripts written without spaces (Han, Hiragana, Katakana, Thai), each character counts as a word.
3. **Matching.** Quote and Page are both reduced to plain text: Markdown syntax removed (link and image text kept, URLs dropped), curly quotes and apostrophes made straight, en and em dashes made `-`, whitespace collapsed, lower case. HTML tags are removed (inline tags join their text, block tags and `<br>` separate it) and entities decoded; a `<…>` that names no HTML element (`Vec<String>`) is text. The Page's frontmatter is searched too. Unicode punctuation at the two ends of a quote is ignored, except signs that change a value (`-1`, `--force`, `c++`, `c#`, `50%`). A match starts and ends on word boundaries; each Han, Hiragana, Katakana or Thai character has a boundary on both sides. `...`, `…`, `[...]` and `[…]` inside a quote split it into fragments that must appear in that order in one Page. There is no fuzzy score: a changed word is not verified.
4. **Verdict per quote**, best first:
   - `verified`: found in an active Page.
   - `outdated`: found only in a Stale or Error page (Citadel keeps the last good content).
   - `removed`: not in any stored content, but in the Page's previous version, rebuilt by applying its last recorded diff (`page_revisions.unified_diff`) in reverse to the current content, and compared as plain text. Context and added lines are checked while reversing: only complete hunks that fit are applied, and the line a capped diff cut in half is dropped. Reports when it changed.
   - `missing`: none of these.
   Each located verdict names the Source, the Page URI, the Page status and `last_changed_at` (for `removed`: the time of the change). When several Pages match, the first by Source name, then URI, is named, and the number of matching Pages is reported.
5. **Scope.** `--source` (repeatable) limits the search to those Sources; an unknown name is an error. Without it, every Source is searched.
6. **Completeness.** Every candidate Page is searched. No prefilter may turn a present quote into `missing`. Pages are read in batches, so neither memory nor the 5 s read timeout grows with the vault; matching runs outside the timed read.
7. **Output.** Text: one line per quote with its verdict, a shortened quote and its location, then a summary line. Remote and input text goes through `format_terminal_escaped`. `--json` prints `{"quotes":[{text, verdict, source, uri, page_status, changed_at, matching_pages}], "summary":{checked, verified, outdated, removed, missing, skipped}}`, with `null` for fields that do not apply.
8. **Exit code.** 0 when every checked quote is `verified`, or none was checked. 1 otherwise, with the full report still on stdout.
9. A missing vault is not created: every checked quote is `missing`.

## Limits
- Read-only: reads through `ingest::read`, never writes, never fetches. No schema change, no new dependency, no new MCP tool.
- Matching is literal, so a true paraphrase in quote marks is reported `missing`. The docs say so.
- `removed` sees only the last recorded change of a Page, whose diff is capped at 64 KB. Deleted lines of a hunk that cannot be applied (cut by the cap, or the content changed since the diff was recorded) are searched one run at a time, without the Page around them: a quote that needs that context (a reference link, a table header, the unchanged half of a sentence) is `missing`.

## Tasks (one Conventional Commit each)
1. Quote extraction and text normalization, with unit tests.
2. Vault matching and verdicts.
3. `citadel verify` command, text and JSON output, exit code.
4. Docs: README command table and a short example, SPEC module layout and CLI section, PRD FR row, CONTEXT term (Quote verdict), and one line in `src/skill/SKILL.md` Citation Rules telling agents to run it on an answer that quotes docs.

## Acceptance criteria
- A1. Each rule in Behaviour 1-9 has a test that fails without it.
- A2. A quote whose Page text has bold, link, inline code or a soft line break in the middle is `verified`.
- A3. A sentence replaced by a Sync is `removed` with the change time.
- A4. A quote present only in the last Page of a vault larger than one batch is found.
- A5. The vault file is unchanged by a run, and none is created when it is absent.
- A6. Checks gate passes, also with `--no-default-features`.
