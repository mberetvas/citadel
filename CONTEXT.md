# Citadel

A local vault that ingests documentation websites and Markdown folders into a searchable store that agents and people can query.

## Language

### Sources

**Source**:
A registered origin of pages: either a web URL or a local Markdown folder.
_Avoid_: site, repo, collection

**Origin**:
The URL or canonical folder path that identifies a Source; unique across the vault.
_Avoid_: root, base URL, seed

**Private origin**:
An Origin that points at a loopback, private-network, link-local or other non-public address, or at a local hostname, either in its URL or through what its host name resolves to; refused unless the vault allows private origins.
_Avoid_: internal URL, SSRF target

**Source lifecycle**:
Everything that changes a Source: adding, updating, removing and syncing it.
_Avoid_: source service, source manager

### Safety

**Safety level**:
How much a Source's content is sanitized before it is stored: `none`, `low`, `medium` or `high`. A new web Source starts at `medium`, a local Source at `low`. Each level expands to one fixed set of rules (a `SafetyPolicy`).
_Avoid_: trust level, filter level, strictness

**Safety posture**:
A Source's Safety level together with, for web Sources, whether `render_js` is on. An agent over MCP may keep or raise it, never weaken it; a person (CLI, Web UI) may do either.
_Avoid_: security settings, trust profile

**Strip**:
One construct sanitization removed or defanged on a Page (a hidden element, covert characters, a dangerous link), counted per rule. The removed text itself is never stored.
_Avoid_: redaction, block, filter hit

**Safety stamp**:
What a Page's stored text was last sanitized under: the Safety level of the Markdown stage, of the HTML stage (web Pages only), and the sanitizer version. Every write records it; the sanitizer version only counts above `none`, where something is sanitized.
_Avoid_: applied levels, safety columns

**Pending page**:
A Page with content whose Safety stamp differs from what its Source now asks for: another Safety level, a web Page with no HTML level, or an older sanitizer. It stays readable as stored until an Offline replay or a Sync updates it.
_Avoid_: dirty page, unsanitized page

**Offline replay**:
Sanitizing a Source's stored Markdown again, without fetching it, under the Source's Sync claim. It only tightens: raising a level replays at once; lowering one needs a Sync to bring stripped text back.
_Avoid_: re-sync, re-crawl, rescan

**Read-only MCP**:
An MCP server started with `--read-only` (`citadel mcp`) or `--mcp-read-only` (`citadel serve`): it offers only `query`. `citadel mcp --read-only` never creates or changes the vault; `serve` keeps its Web UI writable.
_Avoid_: safe mode, query-only mode

### Syncing

**Sync**:
One pass that brings a Source's pages in line with its Origin.
_Avoid_: refresh, crawl, ingest (crawl and walk are how a Sync fetches, not the Sync itself)

**Sync run**:
The recorded history entry of one Sync, including its counts and any error.
_Avoid_: job, task

**Sync claim**:
The vault-wide exclusive right to Sync one Source; at most one holder at a time, across every process.
_Avoid_: lock, lease, in-flight

**Cut-off Sync**:
A Sync whose first crawl used up the page budget (`max_pages`), or that collected as many distinct storable pages as the budget, or recorded as many results. A result is a stored Page, an Error page, or a copy merged into another Page (a Markdown twin or Canonical duplicate). Pages count whether or not they were stored.

**Stalled Sync**:
A Sync whose crawl was stopped because no page finished for 5 minutes. It writes the Pages it finished, leaves unvisited Pages as they were (even with `--prune`), and is recorded as failed.
_Avoid_: hung sync, timed-out sync

### Context packs

**Context pack**:
A file of Sections exported from the vault under a word budget, with a manifest of where each came from and a hash of its text, so it can be checked and rebuilt.
_Avoid_: snapshot, bundle, export

### Daemon

**Supervised daemon**:
The daemon of a vault whose OS service (launchd job or systemd unit) names that vault; it is started, stopped and restarted through that service, never as a detached process beside it.
_Avoid_: managed daemon, service mode

### Pages

**Page**:
One document from a Source, identified by its URI.

**Collected page**:
A page any crawl of a web Sync delivered. It becomes a Page, an Error page or a copy merged into another Page, or it is dropped, for exactly one reason.
_Avoid_: crawled page, raw page

**Stale page**:
A Page that was present before but missing from a complete Sync, or that a Sync merged into another copy of its document; kept, not deleted. A cut-off Sync leaves unvisited Pages as they were.

**Markdown twin**:
The raw Markdown copy a site serves of one of its HTML pages (`X.md` next to `X`, or the target of `<link rel="alternate" type="text/markdown">`). A Sync stores the pair as one Page, at the HTML page's URI, with the twin's content.
_Avoid_: md copy, duplicate page

**Canonical duplicate**:
A page whose `rel=canonical` names another collected page that differs only by its query string (`/guide?version=2` for `/guide`). Stored only as the canonical page.

**URL alias**:
Another URL of a collected document: a redirect source, or a `/` or `/index` variant (`/guide/`, `/guide/index.html` for `/guide`). A Sync stores the document once, at its redirect destination; among variants, a cleanly fetched one wins, then the one a `rel=canonical` names, then the shortest URL.
_Avoid_: duplicate URL

**Coverage gap**:
A URL, other than a static file, that an active Page of a web Source links to and no Page of the vault is at. It is missed (the Source's scope would store it), out of scope (same host and port, equal when both use their own scheme's default port or both name the same other port, but the path prefix or a pattern keeps it out) or external (another host or port).
_Avoid_: broken link, dead link

**Error page**:
A Page whose latest fetch or parse failed, including a body that was cut off (truncated). It keeps its last good content.

**Doc impact**:
The local files that cite a Page which is Stale, an Error page or recently changed.
_Avoid_: link check, broken links

**Breaking signal**:
A sign that a Page's last recorded change is likely to break something: a removed code name, a removed heading or a new deprecation notice. A rule of thumb, never proof.
_Avoid_: breaking change (the thing itself, which Citadel cannot know)

**Quote verdict**:
What the vault says about one quote of an answer: `verified` (in an active Page), `outdated` (only in a Stale or Error page), `removed` (only in a Page's previous version, before its last recorded change) or `missing`.
_Avoid_: confidence, score
