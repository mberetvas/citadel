# change-radar: which doc changes can break me

Branch `mb/feat-change-radar`, from `main` @ fbd5884.

## Problem

After a week of Syncs the change list holds typo fixes, new nav entries and, somewhere, a removed parameter. Reading every diff to find that one does not happen.

## How it differs

- [changedetection.io](https://changedetection.io/tutorial/ai-summary-and-change-detection-bring-your-own-key) sorts out important changes with an LLM and your own API key.
- [Firecrawl change tracking](https://docs.firecrawl.dev/features/change-tracking) returns a raw diff, or an LLM extraction against a schema, from a cloud service.
- [Grounded Docs](https://github.com/arabold/docs-mcp-server/blob/main/docs/guides/basic-usage.md) refreshes changed pages, but its documented commands do not show what changed.
- Citadel can rank changes offline and repeatably, because it keeps both the last diff and the whole current Page: a name deleted from a line but still used elsewhere on the Page is not a removal.

## Behaviour

`citadel changes [--source <name>]... [--since <duration>] [--breaking] [--limit <n>] [--json]`

1. **Input.** Every Page with a recorded change (`page_revisions`) inside the window, whatever its status. `--since` takes the durations `--interval` takes and must be above 0; without it there is no window. A change whose time is exactly the cutoff counts. `--source` (repeatable) limits the Sources; an unknown name is an error.
2. **Signals** compare the Page's previous version with its current content. The previous version is rebuilt by applying the stored diff in reverse, after checking that its context and added lines are the current ones. A removed line that the same hunk adds again is unchanged, for the signals and for the line counts: lines are matched in order, by a diff of the hunk's two sides that ignores the missing final newline. Both versions are read as whole Markdown documents, with tables, strikethrough, task lists and footnotes, as the sanitizer reads them; frontmatter counts only at the very start and holds no headings.
   - `removed_code`: an identifier that stood in a code span or a code block (fenced with ``` or ~~~, or indented, also in block quotes and lists; not HTML `<code>` or `<pre>`) of the previous version and that the current content no longer names. A candidate has at least 3 characters and at least one letter, and is identifier-like: it contains `_`, `-`, `.`, `:`, `/`, `$`, a digit or an inner capital (`maxPages`, but also `SELECT`), is followed by `(`, or is the whole content of a code span (`verbose:` as a whole span counts). Leading `.`, `:` and `/` are dropped before these rules apply (`.listen(` is `listen`, `./run.sh` is `run.sh`); leading `--` is kept (`--full-refresh`); trailing `()`, `.`, `:`, `-` and `/` are dropped. The current content **names** an identifier when it occurs with no letter, digit or `_` directly before or after it, is not continued by `-`, `.` or `:` plus a letter or digit, and is not preceded by a letter or digit plus `-`. So `config.max_pages` and `std::max_pages` name `max_pages`, `./conf.toml` names `conf.toml`, and neither `--full-refresh-all` names `--full-refresh` nor `--no-full-refresh` names `full-refresh`. A name is made of letters, digits and `_ - . : / $`. Han, Hiragana, Katakana, Hangul and Thai characters are never among those letters, in the previous version as in the current one: those scripts write no spaces. The letters and digits of every other script are, and a combining mark (U+0300 to U+036F) belongs to the letter before it, for names and for phrases. Outside code, a backslash before punctuation is an escape and emphasis marks are not part of a name.
   - `removed_heading`: an ATX or setext heading of the previous version whose plain text (case, white space and invisible characters ignored) is no heading of the current content. A level change alone is no signal, and a heading without visible text (`# &nbsp;`, `# &#8203;`) is none. Invisible are the characters the safety rules treat as covert.
   - `deprecation`: an added line whose plain text says so (HTML tags and comments are not text, see Limits), by whole words, the case of ASCII letters and invisible characters ignored (a word is made of letters, digits and `_`; Han, Hiragana, Katakana, Hangul and Thai characters are never part of it): `deprecated`, `deprecation`, `no longer supported`, `no longer available`, `breaking change`, `breaking changes`, `end of life`, `end-of-life`, `has been removed`, `have been removed`, `was removed`, `were removed`, `will be removed`, `sunset`; and whose same phrase was not already in a removed line of the same Page.
   When the diff is cut or does not fit the current content, the previous version cannot be rebuilt: each complete removed or added line is read on its own. A removed one gives candidates only from its code spans and its ATX heading (at most 3 spaces of indent), and its phrases count as removed; so a `#` comment from a code block can count as a heading there, and the Page is marked (rule 4).
   Each signal lists its evidence, sorted and without duplicates: at most 10 items of at most 120 characters, plus the count of distinct items before those cuts. A longer name or heading is cut after 120 characters. A longer deprecation line is shown as its plain text with spaces collapsed, cut to at most 120 characters that contain the phrase, at character boundaries, with `…` (counted) at each cut side.
   All candidates are searched for in one pass over the current content, so many of them do not multiply the cost.
3. **Rank.** `likely_breaking` when a Page has any signal, else `routine`. Order: `likely_breaking` first, then the number of distinct signal kinds (descending), then `changed_at` (newest first), then Source name, then URI. `--breaking` keeps the `likely_breaking` ones. `--limit` (default 50, minimum 1) applies after ranking; the output says how many were left out.
4. **Incomplete diffs** can hide signals. Each change says which `diff` it was read from: `complete`, `truncated` (cut at 64 KB), `omitted` (replaced by a safety policy change) or `unmatched` (it does not fit the current content). The text output says for a cut diff that counts and signals cover only the stored part, for an omitted or unmatched one that signals may be missed, and the summary counts those Pages as `incomplete`. The rank does not change. The line counts come from the diff: for a `truncated` one they are those of the stored part alone (the whole change can differ in either direction), and for an `omitted` or `unmatched` one there are none (`null` in JSON, no `+a/-r` in the text).
5. **Output.** Text: per Page the rank, Source, URI, title, change time, `+a/-r` line counts, and one line per signal with its evidence; then a summary with the count per rank, and of incomplete diffs, over all selected Pages in the window, also those `--breaking` and `--limit` leave out. Remote text goes through `format_terminal_escaped`. `--json` prints `{"changes":[{source, uri, title, page_status, changed_at, rank, lines_added, lines_removed, diff, signals:[{kind, total, evidence:[…]}]}], "summary":{likely_breaking, routine, incomplete, omitted}}`; `omitted` counts what `--limit` left out.
6. **Exit code** 0 on success, also with findings. A missing vault is not created and reads as no changes.
7. Pages are read in batches, each over a bounded range of revisions, so one timed read covers at most 100 revisions, also with `--since` or `--source`, and at most `--limit` plus 100 changes are held; analysis runs outside the timed read.

## Limits
- Read-only: reads through `ingest::read`, never writes to the vault, fetches no Source, no LLM (a text run makes the update check every interactive command makes). No schema change, no new dependency, no new MCP tool, no Web UI change.
- Citadel keeps one diff per Page, so only the last recorded change of a Page is seen.
- The signals are a rule of thumb: the word is "likely", in the output and the docs.
- The deprecation phrases are English. The docs say so.
- For the deprecation text, raw HTML is read so: tags, comments, declarations, processing instructions and CDATA sections are out (ended as CommonMark ends them), and every tag but the inline ones (`a abbr acronym b bdi bdo big cite code data del dfn em font i ins kbd mark nobr q s samp small span strike strong sub sup time tt u var wbr`) separates words. HTML blocks are read best effort: the content of `<style>` and `<script>` is skipped, and entities other than `&nbsp;` and `&amp;` are not decoded. The Markdown parser leaves a CDATA section that holds `]]` as text inside a paragraph, and in an HTML block `<!` before anything but a letter, `--` or `[CDATA[` is a comment up to `>`, as browsers read it.
- Names are looked for in the source of the current content, markup included: `foo_<wbr>bar` or `foo&#95;bar` does not name `foo_bar` (a removal can be reported that is none), and a name in an HTML comment still counts as named (a removal can be missed).
- A deprecation phrase wrapped over two lines is missed.
- Characters are compared as they are written, without Unicode normalization: `é` as one character and as `e` with a combining mark are two texts, Turkish `İ` is no capital of `i`, and at safety level `none` an invisible character inside a name splits it. A name or heading rewritten that way can be reported as removed.
- Because a leading `.` is dropped, `.env` is looked for as `env`: its removal can be missed.
- Memory: a 2 MB Page with 100,000 names takes roughly 50 to 100 times its size.

## Tasks (one Conventional Commit each)
1. Diff reading and the three signals, with unit tests.
2. Ranking and the batched vault read.
3. `citadel changes` command, text and JSON output.
4. Docs: README command table and a short example, SPEC module layout and CLI section, PRD FR row, CONTEXT term (Breaking signal).

## Acceptance criteria
- A1. Each rule in Behaviour 1-7 has a test that fails without it.
- A2. A Sync that drops `--full-refresh` from a Page gives `removed_code` with exactly that name; if another line of the Page still names it, there is no signal.
- A3. Content lines that start with `--` or `++`, and so look like diff headers (`---`, `+++`), are still read as content.
- A4. The vault file is unchanged by a run, and none is created when it is absent.
- A5. Checks gate passes, also with `--no-default-features`.
