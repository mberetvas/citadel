# coverage-gaps: what the vault's own pages link to but the vault lacks

Branch `mb/feat-coverage-gaps`, from `main` @ fbd5884.

## Problem

A Source says "500 pages, ok". Nobody can see that the API reference was cut off by `max_pages`, or sits one path above the crawl prefix. The agent then finds nothing and guesses.

## How it differs

- [Grounded Docs](https://github.com/arabold/docs-mcp-server/blob/main/docs/guides/basic-usage.md) warns why links were skipped only when a scrape stored no documents at all; otherwise the reasons are in a verbose log.
- [Context7](https://github.com/upstash/context7) and [Ref](https://docs.ref.tools/context/mcp/tools) document no way to see what their index lacks.
- [lychee](https://github.com/lycheeverse/lychee) finds links that are broken on the web, not pages missing from a local index.
- Citadel holds the text of every Page and the Source's exact scope rules, so it can name the missing pages, say why each is missing, and suggest the setting to change, offline.

## Behaviour

`citadel gaps [<name>] [--limit <n>] [--json]`

1. **Sources.** One web Source by name, or every web Source. A local Source by name is an error that says only web Sources are checked; an unknown name is an error.
2. **Links.** Inline, reference and autolinks (`<https://…>`) of the Markdown of active Pages, resolved against the Page's URI. Images (and anything in their alt text), `mailto:` and other schemes, links in code and links in frontmatter (a YAML block at the very start of the Page, and only there) are not links. The fragment and any credentials are dropped. Links to `example.net` from a Page on another host are ignored (a placeholder an older version of the converter wrote).
   The vault does not record the base a Page's relative links had: a Sync stores a Markdown twin's text under the HTML page's URI, and `<base href>` is not kept. So a relative link is also resolved against the twin addresses Citadel tries for that Page (`X.md`, `X/index.md`), and it is covered when any of these readings is stored. When none is, it is reported once, resolved against the Page's URI. A link that starts with `/` or has a host reads the same everywhere.
3. **Stored or not.** A link is covered when any Source of the vault has a Page at that URL, whatever its status. URLs are compared after `url` parsing, with `http` equal to `https` when the ports are equal (both use their own scheme's default port, or both name the same other port) and an empty query equal to none. The rule is the one `citadel impact` uses (`UrlKey`, `src/ingest/url_key.rs`). In path and query alike, percent-escapes are compared by the byte they stand for (`%7C` = `|`, `%27` = `'`, `%7E` = `~`), except escapes of `/`, `?`, `#`, `%` (and in the query also `&`, `=`, `+`), which stay escapes, with upper-case hex digits; a `%` that starts no escape equals no escape, `%25` included. Then the path loses its trailing slashes, a last `/index`, `/index.html` or `/index.htm` segment and a `.md` ending, again and again until nothing changes (so `X.md`, `X/index.md` and `X.md/index.html` equal `X`). A URL with a query is also covered by the Page without it. The converter percent-decodes every `href` once while a Page's URI keeps its escapes, so a stored Page covers two keys: that of its URI, and that of the link to it as the converter writes one (the URI decoded once, the same lossy way; as decoded for an absolute `href`, parsed first for a root-relative one), parsed and keyed like any link, fragment dropped. Links keep one key per reading and are not decoded again.
4. **Kinds of gap** for an uncovered link:
   - `missed`: the Source's own scope would store it, but no Page is stored under this URL (page budget, depth, robots.txt, a redirect, a twin declared elsewhere, or the crawl never found it: the vault does not say which; a failed fetch leaves an error Page, which covers the link).
   - `out_of_scope`: same scheme, host and port as the Origin, but the path prefix, the include patterns or an exclude pattern keeps it out. Static assets are not a gap.
   - `external`: another host, or the Origin's host on another port.
   `http` and `https` name one Page (rule 3), so a link whose port is equal to the Origin's (both use their own scheme's default port, or both name the same other port) is judged under the Origin's scheme.
   The scope decision uses the same `WebScope` a Sync uses; the rules are not copied.
5. **Grouping.** Distinct linking Pages are counted per URL. `missed` lists URLs, by that count (descending), then URL. `out_of_scope` groups by the first path segment below the host (`/api/`), read from the path as rule 3 compares it (`/api.md` is in `/api/`, `/index.md` in `/`), and `external` by host (with its port when not the default); a group reports its distinct URLs and distinct linking Pages, sorted by linking Pages (descending), then name. `--limit` (default 10, minimum 1) caps each list per Source; what is left out is counted.
6. **Hints.** For a Source with `missed` pages. The vault does not record whether a crawl was cut off (the budget counts pages received, not Pages stored), so no remark states it. When its stored Pages (every status) number at least `max_pages`: "The page budget is probably used up (<stored> page(s) stored, max_pages <m>)" and `citadel edit <name> --max-pages <n> --sync`, `<n>` being stored plus missed (when the Source is already at the largest `max_pages` `edit` accepts: no command, but a remark that it can be narrowed or split). Below that, two sentences: `citadel sync <name>`, then what can keep pages out: the page budget first (twins, redirects and duplicates use it too) with the command that raises it (`<n>` being `max_pages` plus missed; none at the maximum), then max depth, robots.txt, redirects, duplicates and relative links. `<n>` is rounded up to the next hundred and capped at that maximum. For the top `out_of_scope` group of a Source without include patterns: a remark that a new Source or `--include` patterns would cover it, with no ready command, because includes replace the path prefix; the remark notes that exclude patterns still apply and that include patterns replace the path prefix, which therefore has to be listed too; when exclude patterns match every linked spelling of every URL of that group, it says that instead. A name that starts with `-` is written after `--`, so each command parses. Like other hints of Citadel, the commands carry no `--data-dir`; the docs say to add it. Nothing is run. Source names are slugs; no other vault text appears in a command.
7. **Output.** Text per Source: the lists that are not empty, the hint, and a line "no gaps" when all are empty. A Source without an active Page had nothing checked: it prints "no active pages to check" and the hint `citadel sync <name>` instead. When the active Pages read differ from the stored Pages, the header says how many were read. Remote text goes through `format_terminal_escaped`. A Source whose stored patterns no longer compile (invalid glob) or whose Origin cannot be parsed is reported with that error and does not stop the others; a stored pattern list that cannot be read (not a JSON list) is an error of the run, as for `citadel list`. `--json` prints `{"sources":[{name, pages, active_pages, max_pages, error, missed:[{url, linked_from}], out_of_scope:[{prefix, urls, linked_from}], external:[{host, urls, linked_from}], totals:{missed, out_of_scope, external}, hint}]}`; `linked_from` is the count, `totals` count distinct URLs before `--limit`, `active_pages` is the number of active Pages read (0 when `error` is set), `error` and `hint` are `null` or a string.
8. **Exit code** 0, also with gaps. A missing vault is not created and reads as no Sources.
9. Pages are read in batches, so the 5 s read timeout applies to a batch, not to the whole vault; parsing runs outside the timed read and Page text is not kept beyond its batch. After a Source's content, its Pages' URLs are read again, so a Page a Sync of that Source stored during the run is not reported.

## Limits
- The converter's decoding loses information, so a real gap can be hidden (`/docs/h` when only `/docs/h%23z` is stored). The docs say so.
- Links converted from HTML are stored percent-decoded, so a missing URL can differ from the address on the site. The docs say so.
- A link whose URL or text has unusual characters can be changed or lost when a page is converted to Markdown; its page may then be reported although stored, or a gap not reported (for example an unbalanced parenthesis in the URL, an unbalanced `]` in the link text, or `%2F` in a page-relative link). The docs say so.
- Read-only: reads through `ingest::read`, never writes, never fetches. No schema change, no new dependency, no new MCP tool, no change to what a Sync crawls or stores.
- It sees only links that survived extraction: converting a web page removes navigation, footers, sidebars (`<aside>`, role complementary) and dialogs, so a page linked only from there can be missed. The docs say so.
- Known causes that keep a URL `missed` on every run include: it redirects, it is a Markdown twin declared at another address, or it is a duplicate by `rel="canonical"` (the same path with another query) and no Page is stored at the URL without its query. A Sync stores only the destination, the page or the canonical URL. The docs say so.
- Relative links are read without their real base (rule 2). A reported URL from one may not exist (a twin in another directory, or `<base href>`, which is not recorded), a further Sync does not clear it, and a real gap stays hidden when another reading happens to match a stored Page. The docs say so.

## Tasks (one Conventional Commit each)
1. Link extraction and URL comparison, with unit tests.
2. Classification through `WebScope`, grouping and hints.
3. `citadel gaps` command, text and JSON output.
4. Docs: README command table and a short example, SPEC module layout and CLI section, PRD FR row, CONTEXT term (Coverage gap).

## Acceptance criteria
- A1. Each rule in Behaviour 1-9 has a test that fails without it.
- A2. A Source with `--exclude` and one with `--include` classify the same link the way a Sync of that Source would.
- A3. A link stored by another Source is not a gap.
- A4. The vault file is unchanged by a run, and none is created when it is absent.
- A5. Checks gate passes, also with `--no-default-features`.
