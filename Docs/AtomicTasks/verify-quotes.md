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
2. **What is a quote.** The answer is Markdown from its first byte: it has no frontmatter (only Pages do). Only `"…"`, `“…”` and block quotes are quotes; other quote marks are not checked.
   - Text of HTML blocks is prose, and its inline quotes are extracted. `<blockquote>` text counts as a block quote (one that is never closed changes nothing). Quote marks inside `<pre>`, `<code>`, `<script>` and `<style>` never open or close a quote.
   - An en or em dash separates words; a hyphen joins them.
   - A block quote: one quote per outermost block quote; Markdown and HTML quotes that cross are one, from the first start to the last end. An attribution is not part of the quote: the last line that has text besides closing tags, when it starts (not in code, but after any tags such as `<cite>`) with `—`, `–` or `--` followed by whitespace and other text comes before it. What follows that line, and an element that opens right before it and closes after it, go with it. A quote's only line is never an attribution.
   - An inline span in prose between `"…"` or `“…”`, within one block (paragraph, list item, table cell, heading). Straight marks pair in order within the block; an odd leftover quotes nothing, and a mark right after a digit does not open a quote (`12"`). Of nested curly quotes, the outermost span is the quote. Spans inside a block quote are not extracted a second time.
   - Text in code spans is kept as text when it sits inside a quote. Quote marks inside code spans and code blocks never open or close a quote.
   - Quotes with fewer than `--min-words` words (default 4, minimum 1) are not checked; the report counts them as `skipped`. A word without a letter or a digit does not count. In scripts written without spaces (Han, Hiragana, Katakana, Thai), each letter counts as a word.
3. **Matching by whole words.**
   - Quote and Page first lose the invisible characters that ingestion removes from a Page (`sanitize_covert_chars`). They are reduced to plain text: Markdown syntax removed (link and image text kept; URLs, list numbers and the info string of a fence dropped), comments, declarations and processing instructions dropped, entities decoded, code kept as it is. The Page's frontmatter is searched too.
   - What is what. One parser, the Markdown parser, decides what is code, a tag, a comment, a link or emphasis, in an HTML block as anywhere else. Of two constructs that overlap, the one that starts first wins, so `<` in code is text and a backtick in a comment is not code. What it does not take for a tag, or what never ends, is text.
   - HTML blocks. CommonMark leaves their text unread; here it is Markdown, as in MDX, with three differences. The indentation its lines share means nothing. A block-level tag ends the paragraph before it. A code fence that opens in the block runs to its closing fence, blank lines included.
   - Literal elements. In an HTML block, what stands between `<pre>`, `<code>`, `<script>` or `<style>` and its closing tag in the same block is text, in which only tags, comments and entities are read. One that closes itself (`<Script />`) or is never closed encloses nothing.
   - Tags. No list says which are HTML (`<b>`, `<Note>`, `Vec<String>` in prose). A block-level name (CommonMark's HTML-block names, `br`, `hgroup`) only separates words, in Page and quote alike. A Page is read twice: with every other tag removed, which joins its neighbours, and with it kept as one word (name and attributes, white space collapsed). A quote keeps these tags as words and is compared with both, so `rm <label> now` is not `rm <source> now`. The title of a link or image counts as such a tag: a quote may leave it out, but not change it.
   - Both sides become a sequence of words split at white space; each letter of the Han, Hiragana, Katakana and Thai scripts (with its vowel or voicing marks, halfwidth ones included) is a word; their digits and signs (`๑๒`, `฿`) are read like any other. An em or en dash is a free-standing `-` word. Quote marks and apostrophes are made straight, words are lower-cased, `ς` reads as `σ`.
   - A quote matches when its words equal consecutive words of one Page exactly.
   - Only the outer ends of a quote, and of each fragment, are looser, on both the quote's and the Page's word, on the outer side of the first and last word: sentence punctuation (`. , ; : ! ?` `…`), quote marks, brackets and their CJK forms are ignored, except a `.` that starts a word before a digit. Free-standing `-` words and punctuation-only words at the ends of a quote are dropped. Every other sign (`-`, `%`, `$`, `+`, `/`, `*`, `<`) is part of its word: `A-` is not `A`, `50%` is not `50`, `input/output` does not contain `output`.
   - `…` reads as `...` everywhere. Three dots are an elision, which splits a quote into fragments that must appear in that order in one Page, where they stand alone (other punctuation around them aside), or start or end a word, also with quote marks or `, ; : ! ?` on their outer side (`install..., run`, `"...port`). `[...]` is one alone and before a word; right after a word it is an index (`a[...]`). Any other dots, such as those inside a word (`wait...then`, `0...5`), belong to the word. An elision is not a decimal point: `...5` holds `5`, not `.5`. There is no fuzzy score: a changed word is not verified.
   - A quote is also compared as written, by the same word rule: its whole raw text with the raw text of the Page, so that a footnote mark or a table row copied from a Page is found, and with the Page's text without tags, so that rendered docs quoted without their backticks are found (`Set __name__ to main`). A reading of the quote is never compared with the Page's raw text. Any comparison may match; `removed` uses them all too.
     - Of a block quote it is everything from its first to its last character, less its own `>` markers (not those of a quote inside it, nor a `>` in code) and the lines of an attribution. Of an inline span it is everything between the marks.
     - A comment of the Page stands between words there and matches nothing.
     - Where it cannot be taken whole, there is no such comparison: a quote inside HTML or crossing it; an attribution on a source line that has other text; a block quote in a footnote or behind a tab; a line whose `>` stands further right than the first one, where it can be text.
4. **Verdict per quote**, best first:
   - `verified`: found in an active Page.
   - `outdated`: found only in a Stale or Error page (Citadel keeps the last good content).
   - `removed`: not in any stored content, but in the Page's previous version, rebuilt by applying its last recorded diff (`page_revisions.unified_diff`) in reverse to the current content, and compared like a Page. Context and added lines are checked while reversing: only complete hunks that fit are applied (one that starts with a change belongs at the first line, whatever its header says), and the line a capped diff cut in half is dropped. Reports when it changed.
   - `missing`: none of these.
   Each located verdict names the Source, the Page URI, the Page status and `last_changed_at` (for `removed`: the time of the change). When several Pages match, the first by Source name, then URI, is named, and the number of matching Pages is reported.
5. **Scope.** `--source` (repeatable) limits the search to those Sources; an unknown name is an error. Without it, every Source is searched.
6. **Completeness.** Every candidate Page is searched. No prefilter may turn a present quote into `missing`. Pages are read in batches, so neither memory nor the 5 s read timeout grows with the vault; matching runs outside the timed read.
7. **Output.** Text: one line per quote with its verdict, a shortened quote and its location, then a summary line. The quote is shown without its Markdown syntax; where the named Page has it only as written, it is shown as typed (white space collapsed), so that what is shown is what that Page says. JSON does the same. Remote and input text goes through `format_terminal_escaped`. `--json` prints `{"quotes":[{text, verdict, source, uri, page_status, changed_at, matching_pages}], "summary":{checked, verified, outdated, removed, missing, skipped}}`, with `null` for fields that do not apply.
8. **Exit code.** 0 when every checked quote is `verified`, or none was checked. 1 otherwise, with the full report still on stdout.
9. A missing vault is not created: every checked quote is `missing`.

## Limits
- Read-only: reads through `ingest::read`, never writes, never fetches. No schema change, no new dependency, no new MCP tool.
- Matching is literal, so a true paraphrase in quote marks is reported `missing`. The docs say so.
- With `...`, the parts may be single words anywhere later on the same Page, so a quote made of short parts proves little.
- `removed` sees only the last recorded change of a Page, whose diff is capped at 64 KB. Deleted lines of a hunk that cannot be applied (cut by the cap, or the content changed since the diff was recorded) are searched one run at a time, without the Page around them: a quote that needs that context (a reference link, a table header, the unchanged half of a sentence) is `missing`.
- A match only as written says that the Page has the characters of the quote as typed. A reader who sees only the rendered answer can see something else: `2**3**2` as 232, `&lt;` as `<`, a comment not at all.
- A Page is read as CommonMark. A quote with inline syntax in it can therefore be `missing` where an MDX site shows something else: text indented by four spaces after a blank line is code; a component tag that CommonMark does not know (a dot in its name, a JSX expression with quotes or spaces) is text, and hides the words that touch it; a footnote mark in an HTML block stays a mark. A lone backtick in an HTML block pairs with the next one, also across cells, and what lies between is code. Text in a tag's attributes is found only as written, where `title="Quick` is one word. A single unpaired fence mark in a comment or `<pre>` of an HTML block can likewise be misread as the start of code.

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
