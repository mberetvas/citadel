# doc-impact: which of my files rely on docs that changed

Branch `mb/feat-doc-impact`, from `main` @ fbd5884.

## Problem

Code comments, READMEs and ADRs link to the docs they were written from. When such a page changes or disappears, nothing points back to the files that relied on it.

## How it differs

- [lychee](https://github.com/lycheeverse/lychee) checks whether a link still answers, not whether the page behind it now says something else.
- [doc-freshness-checker](https://github.com/cosmocoder/doc-freshness-checker) goes the other way: it checks your docs against your code.
- [changedetection.io](https://changedetection.io/docs/api_v1/index.html) and [Firecrawl change tracking](https://docs.firecrawl.dev/features/change-tracking) report that a page changed, not which of your files cite it.
- Citadel already records what changed on every stored Page, so it can join the two offline.

## Behaviour

`citadel impact [PATH] [--since <duration>] [--exclude <glob>]... [--check] [--json]`

1. **Scan.** `PATH` (default `.`) is a file or a directory walked recursively. Skipped: symlinks, pipes, sockets and devices, directories whose name starts with `.` except `.github`, the directories `target`, `node_modules`, `vendor`, `dist`, `build`, `__pycache__`, files over 1 MiB, and files with a NUL byte in their first 8 KiB. `--exclude` (repeatable) takes `glob` patterns matched against the path relative to `PATH`, with `/` separators; a leading `./` (repeated) of a pattern is ignored; a trailing `/` means the pattern matches directories only, as in `.gitignore`; an invalid pattern is an error, and so is one that cannot match a relative path: after the leading `./` and one trailing `/` are stripped, a pattern with a leading `/` or with an empty, `.` or `..` segment (the error says patterns are relative to `PATH`). An excluded directory is not walked. A `PATH` given explicitly is scanned even if its own name is on the skip list. A file or directory that cannot be read is named in a warning, not fatal; a `PATH` that does not exist is an error. The scan order is sorted, so output is stable.
2. **URLs.** Every `http://` or `https://` URL in the text (the scheme in any case), with its 1-based line number; a URL inside another URL is part of it, and one that does not parse as a URL with a host is counted nowhere. A URL ends at whitespace (any Unicode whitespace), a control character, one of `<>"'` or a backtick, `\`, `{`, `}`, `|`, `^`, or one of the typographic marks `“ ” ‘ ’ « » …`, which belong percent-encoded in a URL. Non-ASCII letters in a path stay part of it. A URL cut at `{` is a template, not a citation (`https://ex.com/{v}`, `https://ex.com/docs/${v}/x`, `https://ex.com/{{ v }}`): it is dropped and counted nowhere, neither in `urls` nor as not in the vault. A `}` after a URL only ends it (`\url{https://ex.com/a}`). `%s` and `:id` stay part of a URL. Trailing `.,;:!?*` and an unmatched closing `)` or `]` are not part of it; a `*` is trimmed whether or not one stands before the URL. A trailing `_` is trimmed only as far as a `_` stands directly before the URL, in its run of `*` and `_`, and at most as many as stand there (`_https://ex.com/a_`, `**_https://ex.com/a_**`), so `https://ex.com/__main__` keeps its own. All of the above about where a URL ends and what is trimmed gives way to `<…>`: when `<` stands directly before the URL and a `>` follows before any white space, control character, quote (`"'`, a backtick, `“”‘’«»`) or other `<`, the URL is everything between, and only a `{` in it makes it a template. Invalid UTF-8 is read lossily.
3. **Match to a Page.** `citadel gaps` compares URLs by the same rule (`UrlKey`, `src/ingest/url_key.rs`). The fragment is ignored. URLs are compared after `url` parsing (host case, default port) with a trailing `/`, `/index.html`, `/index.htm` or `/index` of the path ignored, and `http` equal to `https`. In path and query alike, percent-escapes are compared by the byte they stand for (`%27` = `'`, `%7C` = `|`, `%7E` = `~`, `%c3%a9` = `é`), except escapes of `/`, `?`, `#`, `%` (and in the query also `&`, `=`, `+`), which stay escapes, with upper-case hex digits; an incomplete or non-hex escape stays as written and equals no escape. The comparison is of bytes, so bytes that are not UTF-8 never make two different URLs equal. Two addresses name one document when their paths are equal once trailing `/`, the index names `index`, `index.html` and `index.htm`, and `.md` are stripped until nothing changes. A URL is matched to the Pages of its document with the same query and, for a URL with one, to those without a query; the query is one-way. The Sources counted, once each, are those with a Page with the same query or, if no Source has one, without a query. Of the matched Pages of each counted Source, one is reported: not Stale first (a Sync marks a copy it merged into another Page Stale), then one with the cited query, then one at the cited path, compared with trailing `/` and index names left out (so `/p` and `/p/` count as the same, `/p.md` as another), then a page before a `.md` address, then a changed Page before an unchanged one and an Error page, then the lowest URI. A Stale redirect source (or a twin at an address of another document) cannot be recognised from the vault and stays `gone`.
4. **Verdict per matched Page:**
   - `gone`: the Page is Stale.
   - `failing`: the Page is an Error page.
   - `changed`: an active Page with a recorded change (`page_revisions.changed_at`) inside the window. `--since` takes the durations `--interval` takes (default `30d`) and must be above 0.
   - otherwise `current`.
   `gone` and `failing` do not depend on the window. The first ingest of a Page is not a change.
5. **Output.** Text: affected Pages (`gone`, `failing`, `changed`) sorted by verdict in that order, then URI, then Source name; each with Source, URI, change time, the number of lines added and removed for `changed`, and the `file:line` places that cite it (sorted, duplicates removed). Then a summary: files scanned, distinct URLs, and Pages per verdict, plus URLs with no stored Page. Paths are printed relative to `PATH`'s argument form so a terminal can open them. Remote text and file names go through `format_terminal_escaped`. `--json` prints `{"pages":[{source, uri, verdict, changed_at, lines_added, lines_removed, diff_truncated, cited_at:[{file, line}]}], "summary":{files_scanned, urls, gone, failing, changed, current, not_in_vault}, "warnings":[…]}`; `pages` holds the affected ones only. `changed_at`, `lines_added` and `lines_removed` are `null` unless the verdict is `changed`.
6. **Exit code.** A run that reports exits 0, unless `--check` is given and at least one Page is affected: then 1, with the full report still on stdout.
7. A missing vault is not created: every URL counts as not in the vault.

## Choices where the text above was silent
These are part of the contract; where one is more precise than the text above, it applies.

- **PATH:** a symlink given as `PATH` is followed. One that is neither a file nor a directory (pipe, socket, device) is an error. A file given as `PATH` and skipped as too large or binary is a warning. `--exclude` does not apply to a file given as `PATH`.
- **URL end:** `<…>` (rule 2) wins over the bracket and trimming rules: `<https://ex.com/a)>` is `/a)`. Outside it, the first `)` or `]` the URL did not open ends it, wherever it is, so that `[url](url)` is two URLs. `_` around a longer phrase (`_see https://ex.com/a_`) stays on the URL.
- **Comparison:** userinfo is ignored. Every trailing `/` and index name is stripped, not only one, so that `/a/index/`, `/a/index/index.html` and `/a` are one key. An empty query is no query. `urls` counts the distinct addresses as normalized here: `/a` and `/a.md` are two URLs of one document.
- **Copies within one Source:** a cited spelling counts one Page per Source. Different spellings of one document may each report the Page stored under their own spelling.
- **First content:** a revision whose previous hash is empty (first content after a failed first fetch) is not a change.
- **Line counts:** the `+` and `-` lines of the stored diff's hunks; of a cut diff, the complete ones, without the line the cut ended in. Stored content has no final newline, so lines appended or removed at its end make the diff remove the line that was or becomes last and add it again. In the block of `-` and `+` lines that ends the diff (for a cut diff: ends what is left of it), if the last removed line is among the added ones, or else the last added line among the removed ones, that one pair counts on neither side. Equal lines anywhere else count: a moved line is one removed and one added.
- **Omitted diff:** a `changed` Page whose diff was omitted by a tightened safety policy has `null` line counts.
- **Consistency:** Pages and diffs are read in one read transaction.

## Limits
- Read-only: reads through `ingest::read`, never writes, never fetches, never runs `git`. No schema change, no new dependency, no new MCP tool.
- The window is one duration for the whole run; it does not know when each file was written. The docs say so.
- `.gitignore` is not read (it would need a new crate); the skip list and `--exclude` cover the common cases. The docs say so.
- `<` only ends a URL: a placeholder such as `https://ex.com/<version>` cannot be told from an HTML tag, so it cites `https://ex.com/`. The docs say so.
- A Stale redirect source, or a Markdown twin at an address of another document (rule 3), is reported `gone` although the document is live. A query variant or twin that really vanished is judged by the live page. The docs say so.
- `page_revisions` keeps one row per Page, so `changed_at`, `lines_added` and `lines_removed` cover only its most recent recorded change, not the whole window. The docs say so.
- A diff cut at 64 KB can undercount lines; the text output marks such counts with `+` after the number of the kind `12+`, and JSON adds `"diff_truncated": true` on that Page (always present, `false` otherwise).

## Tasks (one Conventional Commit each)
1. File scan and URL extraction, with unit tests.
2. URL-to-Page matching and verdicts.
3. `citadel impact` command, text and JSON output, `--check`.
4. Docs: README command table and a short CI example, SPEC module layout and CLI section, PRD FR row, CONTEXT term (Doc impact).

## Acceptance criteria
- A1. Each rule in Behaviour 1-7 has a test that fails without it.
- A2. A Markdown link `[x](https://ex.com/a_(b))` and a comment `see https://ex.com/a.` extract the right URLs.
- A3. A Page first stored today with no later change is `current`.
- A4. The vault file is unchanged by a run, and none is created when it is absent.
- A5. Checks gate passes, also with `--no-default-features`.
