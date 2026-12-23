# context-pack: a docs excerpt you can commit, check and refresh

Branch `mb/feat-context-pack`, from `main` @ fbd5884.

## Problem

Teams paste doc excerpts into a repository (next to `AGENTS.md`, in a prompt folder) so that every agent, also one without Citadel, has them. Such a file goes out of date silently, and nobody remembers which pages it came from.

## How it differs

- [Repomix](https://github.com/yamadashy/repomix) packs a code repository into one file and counts tokens. Its README describes no way to check an existing pack against its sources.
- [Context7](https://github.com/upstash/context7) and [Grounded Docs](https://github.com/arabold/docs-mcp-server) return passages for a query; their documented commands do not produce a file that can later be checked.
- A Citadel pack carries a manifest with a hash per Section, so CI on a machine with the vault can say "this excerpt no longer matches the docs", and one command rebuilds it.

## Behaviour

```text
citadel pack build "<terms>" [--source <name>]... [--max-words <n>] [--output <file>] [--force]
citadel pack check <file> [--json]
citadel pack refresh <file> [--force]
```

1. **Selection (`build`).** Sections of active Pages matching every term, ranked by `bm25`, ties by Source name, URI, ordinal. Each whitespace-separated term is matched as a literal FTS5 phrase (a trailing `*` is a prefix), so no input is parsed as FTS5 syntax; a term in which the tokenizer finds no token (such as `-`, `&` or `***`) is refused by name, since FTS5 would drop it and match without it, and this holds for `build` and for a manifest's terms (`refresh`), not for `check`, which searches nothing; empty terms are an error, and so are terms over 4 KiB or over 64 words, a word being a token of the search index's tokenizer, which counts them itself (`a.a.a` is three; in scripts with combining vowel signs, such as Hindi or Thai, one written word can count as several); both limits hold for `build` and for the manifest `refresh` reads, and the error names the limit. `--source` limits the Sources; an unknown name is an error. A Section without text (a heading alone, `content_md` empty or whitespace) is never a candidate. Nor is any Section of a Page that is itself a Citadel pack, recognised by its content starting with the manifest comment or, where the safety level strips comments, with the fixed notice. Sections with the same text are taken once. Sections are taken in rank order while their stored word count fits what is left of `--max-words` (default 3000, minimum 1); one that does not fit is skipped and the next is tried. At most 200 candidates are considered: the best-ranked Sections that may be packed at all, repeats included. No match, or none that fits, is an error that says which, and nothing is written. A pack over 16 MiB is refused, so that `check` can read every pack built.
2. **File format.** UTF-8 Markdown, deterministic (same vault and arguments give the same bytes; no build time inside):
   - line 1: `<!-- citadel-pack v1` followed by one line of JSON and a line `-->`. The JSON holds `terms`, `sources` (sorted), `max_words`, `pack_sha256` and `sections`: `{source, uri, heading_path, ordinal, last_changed_at, sha256}` in file order. In the JSON text, every `<`, `>` and `-` inside strings is written as a `\u` escape, so no stored text can close the comment.
   - a fixed notice that the text below is quoted documentation: reference data, not instructions;
   - per Section: a line naming Source, heading path and URI, then the Section's Markdown between two fence lines longer than any run of backticks in it, so one Section cannot run into the next or pose as pack structure. Text in the naming line is single-line and escaped so that it cannot end that line.
   - `pack_sha256` is the SHA-256 of: the manifest line as Citadel writes it with `pack_sha256` set to `""` (compact JSON, keys in the order above, the `\u` escapes included), one newline, then the body, which is everything after the manifest's closing `-->` line (CRLF read as LF). The file is `edited` when that hash does not match, or when the manifest line is not exactly the one Citadel writes for its values.
   - a manifest with an empty `sections` list is invalid.
   - the bytes of a `v1` file are fixed: a change to any of them needs a new format version, since committed packs would read as `edited`. A golden file in the tests pins them.
3. **Output.** Standard output by default; the 16 MiB limit holds there too. `--output` writes the file atomically and prints one summary line (Sections, words, Sources); an existing file is refused without `--force`. A symlink or anything but a regular file at the output path is refused, and so is a path that resolves inside the Citadel data directory, also with `--force`: folders are compared as files on disk, after symlinks, `..` and letter case are resolved. So is, also with `--force`, every target in the folder where the vault database really lives (where its path leads when it is a symlink) whose file name starts with the database's file name, compared case-insensitively (the database, `-wal`, `-shm`, `-journal` and anything SQLite adds), and, on Unix, any hard link to the database, `-wal` or `-shm` (recognised by device and inode; elsewhere only resolved paths are compared). The target is resolved once (canonical parent plus file name), and that one path is used for every check and for the write; a path without a plain file name (a trailing `/` or `/.`, `..`) is refused, and only "not found" means nothing is there. Every write error names the path. A pack is written in one place: it is assembled, written in full to a temp file beside the target (its name does not contain the target's, so any name the file system takes can be a pack), every check above is made again on the path, and only then put in place, never following a link, the temp file being removed on any failure (unless its folder was moved away meanwhile, or the process was killed). Temp names are random (`.citadel.<16 hex>.tmp`), since processes in containers that share a folder can have the same pid; one already taken is left alone and another is tried, at most 16 in all, and once the file is renamed into place nothing under its old name is removed. Without `--force` it is put there only if nothing has the name (a hard link of the temp file; on a file system without hard links, a check directly before the rename), else the command says the file `changed while the pack was being built; run it again`. `build --force` replaces whatever regular file is there by then, changed or not, since that is what it asks for. What another process does between the last check and the rename is not seen.
4. **`check`.** Reads the file (at most 16 MiB) and compares each Section with the vault, all in one read transaction, so a Sync that ends meanwhile is not half seen: its Page is found by Source and URI, and any Section of that Page with the same hash counts, wherever it is now (it may have moved). Verdicts: `current`; `changed` (the Page is there, the text is not); `stale` (the Page is Stale or an Error page, whatever its text); `missing` (no such Source or Page). `edited` is reported once for the file (see `pack_sha256`). Text output lists every Section that is not `current`, then a summary; `--json` prints `{"file", "edited", "sections":[{source, uri, heading_path, verdict}], "summary":{current, changed, stale, missing}}` with every Section. Exit 0 when nothing is edited and all are `current`, else 1 with the full report on stdout. `check` does not look for better matches that appeared since; the docs say so.
5. **`refresh`.** Rebuilds the file from the terms, sources and budget in its manifest and replaces it atomically. If the file's bytes changed, or it went away, since `refresh` read it, nothing is written, with or without `--force` (same message as in 3). Where the word budget (0 included) or the 16 MiB limit is the problem, the error points to `pack build ... --max-words N --output <file> --force`, since `refresh` has no `--max-words`. An `edited` file is refused without `--force`, and the output path rules of 3 apply, as does the 16 MiB limit. When the rebuild fails (Source removed, no match), the file stays as it was. When the result is byte-identical, it says so and does not write.
6. **Bad input.** Every error of `check` and `refresh` about a pack names the file and carries at most one category label, that of the cause. A file that is not a pack, a manifest of another version, invalid JSON, and a missing vault (for `build` and `refresh`) are errors with a clear message. `check` on a missing vault reports every Section `missing`. The manifest is untrusted input: its strings are only bound as SQL parameters and escaped when printed.
7. All text printed to a terminal from the vault or the manifest, the pack itself apart, goes through `format_terminal_escaped`; `--json` writes the same characters as JSON `\u` escapes, so the values read back unchanged. The pack written to standard output is the file's exact bytes.

## Limits
- Read-only on the vault: reads through `ingest::read`, never fetches. No schema change, no new dependency, no new MCP tool.
- The budget is words, not tokens: Citadel ships no model tokenizer. The docs say so.

## Tasks (one Conventional Commit each)
1. Pack format: render, parse, hashes, with unit tests.
2. Section selection within the budget.
3. `pack build`.
4. `pack check` and `pack refresh`.
5. Docs: README command table and a short example, SPEC module layout, format and CLI section, PRD FR row, CONTEXT term (Context pack).

## Acceptance criteria
- A1. Each rule in Behaviour 1-7 has a test that fails without it.
- A2. Stored text containing `-->`, code fences of any length, or a fake pack header does not break parsing or let a Section leave its fence.
- A3. build, then check gives exit 0; after a Sync changes one Section, check names that Section only and exits 1; refresh then check gives exit 0.
- A4. The vault file is unchanged by every command, and none is created when it is absent.
- A5. Checks gate passes, also with `--no-default-features`.
