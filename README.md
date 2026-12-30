<p align="center">
  <img src="Docs/assets/logo/citadel-intro.gif" alt="Citadel logo: local knowledge vault &amp; MCP server for docs" width="720" />
</p>

<p align="center">
  <a href="https://github.com/mberetvas/citadel/actions/workflows/ci.yml?query=branch%3Amain"><img src="https://img.shields.io/github/actions/workflow/status/mberetvas/citadel/ci.yml?branch=main&label=CI" alt="CI status" /></a>
  <a href="https://github.com/mberetvas/citadel/releases/latest"><img src="https://img.shields.io/github/v/release/mberetvas/citadel?sort=semver&label=release" alt="Latest release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/mberetvas/citadel" alt="License: Apache-2.0" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey" alt="Platforms: macOS, Linux and Windows" />
</p>

Local knowledge vault and MCP server for web documentation sites and local Markdown folders. `citadel` crawls documentation sites, watches local Markdown directories, indexes content into SQLite + FTS5 with section splitting and unified diff history, and serves an offline embedded Web UI alongside a 2-tool MCP interface.

## Key Features

- **Unified ingestion:** Crawl `http(s)://` docs sites (`spider`, `sitemap.xml`, `llms.txt`, optional headless Chromium) and watch local Markdown folders with incremental SHA-256 diffing and `stale`/`error` tracking.
- **SQLite + FTS5 search:** Single-file WAL database with heading-level sections (`H1`–`H3`), breadcrumbs, FTS5 tables (`pages_fts`, `sections_fts`), and query views (`v_sources`, `v_recent_changes`).
- **Hardened 2-tool MCP server:** Exposes `query` (strictly read-only SQLite authorizer, 5s timeout, row/byte caps) and `manage` (Private-origin check on the URL and on what its name resolves to, canonicalized path validation) over Streamable HTTP (`/mcp`) or `stdio`. `query` results carry an untrusted-data notice, and `manage` can never lower a Source's safety level.
- **LLM-safe content:** Every Sync sanitizes content before storing it, stripping hidden HTML, invisible Unicode, ANSI escapes, `javascript:` links and image-exfiltration URLs according to the Source's safety level: `none` < `low` (local default) < `medium` (web default) < `high`; `citadel inspect` shows what a level strips. Details: [Docs/NewFeatures/llm-safe-markdown.md](Docs/NewFeatures/llm-safe-markdown.md).
- **Self-contained runtime:** Single Rust binary with bundled SQLite and `rust-embed` offline Web UI (Sources, Knowledge Browser, Changes & Health, SQL Explorer).

## Web UI

Launch the embedded offline Web UI with `citadel ui` (or open `http://127.0.0.1:4317` with `citadel serve` / Docker):

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="Docs/assets/screenshots/sources-dark.png">
        <img src="Docs/assets/screenshots/sources-light.png" alt="Citadel Sources view showing vault totals and the registered websites and folders">
      </picture>
      <br />
      <strong>Sources</strong> — Track web docs and local Markdown folders, page counts, word totals and safety levels; start a Sync and follow it to its result.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="Docs/assets/screenshots/browser-dark.png">
        <img src="Docs/assets/screenshots/browser-light.png" alt="Citadel Knowledge Browser view with FTS5 search and structured Markdown sections">
      </picture>
      <br />
      <strong>Knowledge Browser</strong> — Filter by source or status, search with FTS5, and read Pages as rendered or raw Markdown, with an outline and marked matches.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="Docs/assets/screenshots/changes-dark.png">
        <img src="Docs/assets/screenshots/changes-light.png" alt="Citadel Changes and Health view with unified diff viewer and stale or error pages">
      </picture>
      <br />
      <strong>Changes &amp; Health</strong> — Review unified diffs from recent Syncs alongside stale or failing pages.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="Docs/assets/screenshots/sql-dark.png">
        <img src="Docs/assets/screenshots/sql-light.png" alt="Citadel SQL Explorer view running a read-only SQLite query with preset queries">
      </picture>
      <br />
      <strong>SQL Explorer</strong> — Run read-only SQLite + FTS5 queries through the same guarded engine used by MCP.
    </td>
  </tr>
</table>

## Resource Usage

Measured on an M1 Pro Mac with a real docs site (500 pages of dlthub docs):

| | Memory | CPU |
|---|---|---|
| Daemon, idle | ~5 MB (empty vault), ~25–35 MB after Syncs | ~0.1 % |
| Daemon, syncing 500 pages | ~45–60 MB median, up to ~120 MB peak, for about a minute | ~6–7 CPU-seconds per Sync |
| `citadel mcp`, agent queries | under 8 MB | ~3 ms per query |
| `citadel ui` | under 10 MB | negligible |

Method, every scenario, and caveats (measured on `v0.1.0`): [Docs/resource-usage.md](Docs/resource-usage.md).

## Install (Recommended)

Install the `citadel` binary straight from GitHub with Cargo. Requires a Rust toolchain ([`rustup`](https://rustup.rs/)); SQLite is bundled, so no system `sqlite3` library is needed.

```bash
cargo install --git https://github.com/mberetvas/citadel --locked

# Lite build: no headless-browser support (smaller binary, no Chrome needed)
cargo install --git https://github.com/mberetvas/citadel --locked --no-default-features
```

The default build includes the `chrome` feature, so Sources added with `--render-js` can crawl sites whose navigation is built by JavaScript. Those crawls need Google Chrome or Chromium installed (or `CHROME_URL` pointing at a running instance, with [less protection](#security)); Citadel launches a private headless browser only while such a crawl runs, so other Sources and the idle daemon never start one. On Linux, see [Troubleshooting `render_js` on Linux](#troubleshooting-render_js-on-linux) if those Syncs fail with `No usable sandbox!`.

This builds the `main` branch; add `--tag <tag>` or `--branch <name>` to pin another ref, and re-run with `--force` to upgrade. Ensure `~/.cargo/bin` is on your `$PATH`, then verify and optionally register the background service:

```bash
citadel --version

# Register and start the background scheduler & local folder watcher
# (macOS and Linux: launchd on macOS, systemd --user on Linux)
citadel daemon install
```

### Prebuilt Binaries (macOS & Linux)

Every [GitHub Release](https://github.com/mberetvas/citadel/releases) ships a `citadel` binary built with the default features (including `chrome`) for macOS (Apple Silicon `aarch64-apple-darwin`, Intel `x86_64-apple-darwin`) and Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`; glibc 2.35+), plus a `checksums.sha256` manifest. No Rust toolchain needed:

```bash
V=$(curl -fsSLo /dev/null -w '%{url_effective}' https://github.com/mberetvas/citadel/releases/latest)
V=${V##*/}                # latest release tag, e.g. v0.9.0 (or set one yourself)
T=aarch64-apple-darwin    # your target, from the list above
curl -LO https://github.com/mberetvas/citadel/releases/download/$V/citadel-$V-$T.tar.gz
curl -LO https://github.com/mberetvas/citadel/releases/download/$V/checksums.sha256
shasum -a 256 -c --ignore-missing checksums.sha256   # Linux: sha256sum -c --ignore-missing checksums.sha256
mkdir -p ~/.local/bin
tar xzf citadel-$V-$T.tar.gz && install -m 755 citadel ~/.local/bin/
```

Make sure `~/.local/bin` is on your `$PATH` (on macOS it is not by default: add `export PATH="$HOME/.local/bin:$PATH"` to `~/.zshrc`). After that, `citadel update` keeps it current. On macOS, a binary downloaded through a **browser** is quarantined by Gatekeeper (the release is not notarized); clear it once with `xattr -d com.apple.quarantine citadel`. Downloads via `curl`, `cargo install`, and `citadel update` are not affected.

### Upgrading to 0.10.0

This release hardens the defaults, so some setups need a change:

- **`citadel serve` listens on `127.0.0.1:4317`**, no longer on every interface. To reach it from another machine, use an SSH tunnel or a reverse proxy (see [Security](#security)); `--bind` and `CITADEL_BIND` still work.
- **Every request needs a loopback Host**, reads included. Opening the Web UI or `/mcp` under another host name answers `403`, and so does any request with a non-loopback `Origin` header.
- **Sources whose host name resolves to a private address** now fail their Sync. Set `CITADEL_ALLOW_PRIVATE_ORIGINS=1` if you want them. An IPv6 address that embeds an IPv4 one (NAT64, 6to4) is judged by that IPv4 address.
- **Redirects to a private address**, CGNAT and multicast included, are refused by Citadel's HTTP clients and reported on the Sync.
- **Symlinks that lead out of a local folder** are no longer followed. Pages indexed through one are deleted at the next Sync, also without `--prune`. The link must still be there. If you already removed it, run the Sync with `--prune`. The content stays until a Sync runs, so run `citadel sync --all` after upgrading.
- **A proxy set only in the macOS or Windows system settings is no longer used** for public Origins. Set `HTTPS_PROXY` / `HTTP_PROXY`, [for the daemon too](#proxies). A `socks*://` proxy fails the Sync. Each Sync through a proxy warns that Citadel cannot check what names resolve to.
- **`render_js`:**
  - The Chrome that Citadel launches uses the same proxy as the rest of the Sync. A proxy URL with credentials cannot be used: that Sync fails.
  - Each Sync of a public Origin through `CHROME_URL` warns that Citadel cannot protect that browser.
  - A page that navigates to another document while it is read is marked as failed and keeps its earlier content.
  - An Origin with a comma in its host name fails the Sync when Citadel launches Chrome without a proxy.

### Upgrading to 0.9.0

- The first 0.9.0 run migrates `vault.db` to schema v1. Existing web Sources move to the `medium` safety level, local ones to `low`.
- Stored pages are re-sanitized offline at startup. Hidden HTML goes at each web Source's next Sync, because that needs the fetched HTML, so agents may then see less text on pages that hid content with CSS.
- The Web UI now sends a strict Content Security Policy.
- Refresh installed agent skills, otherwise agents keep the old skill text: `citadel skill install --global --force` for a global install, `citadel skill install --force` inside each project with its own copy. `citadel doctor` lists outdated copies and the command that fixes each.
- Rolling back to 0.8.x still works, but pages it Syncs are stored unsanitized and new web Sources it adds start at `low`, not `medium`. 0.9.0 re-sanitizes them when it runs again.

### How to install on Windows

Citadel is tested on Windows on every change. There is no prebuilt binary yet, so you build it with Rust's MSVC toolchain. You need Windows 11 24H2 or later. Run the commands in PowerShell.

#### If you already have `rustup` and `cargo`

Check your setup first:

```powershell
rustup show active-toolchain   # should contain x86_64-pc-windows-msvc
```

If the toolchain is not an MSVC one, do steps 1 and 3 below. Then install Citadel:

```powershell
cargo install --git https://github.com/mberetvas/citadel --locked
citadel --version
```

To connect your coding agents, run `citadel setup`.

#### From scratch

Run these steps in order:

1. **Install the Visual Studio Build Tools** (C++ compiler, linker and Windows SDK). This is a multi-GB download and asks for admin rights. Reboot if the installer asks you to.

   ```powershell
   winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

2. **Install Rust** through `rustup`.

   ```powershell
   winget install --id Rustlang.Rustup -e
   ```

3. **Open a new terminal** so it picks up the new `PATH`, then select the MSVC toolchain and check it.

   ```powershell
   rustup default stable-x86_64-pc-windows-msvc
   cargo --version
   ```

4. **Install Citadel** and verify it.

   ```powershell
   cargo install --git https://github.com/mberetvas/citadel --locked
   citadel --version
   ```

5. **Connect your coding agents** (optional).

   ```powershell
   citadel setup
   citadel doctor
   ```

#### Upgrading from 0.12.1

- **A `\` in the `--exclude` and `--include` patterns of a local folder Source now works like `/`.** A pattern that matched nothing before, such as `docs\old`, can start to leave pages out.
- **A stored pattern that is only `.\` or `\` now fails the Sync** as empty. Replace the list with `citadel edit <name> --exclude <pattern> --sync` (or `--include`), giving every pattern you keep, or empty it with `--clear-exclude` (or `--clear-include`).
- **Restart your coding agents after the upgrade,** and do not keep a 0.12.1 `citadel` running beside the new one.

#### Windows limitations

Sources added with `--render-js` also need Google Chrome or Chromium.

Not supported on Windows yet:

- `citadel daemon install`: run `citadel daemon start --foreground` in a terminal instead.
- `citadel daemon stop`: press Ctrl-C in that terminal, or run `taskkill /PID <pid> /T /F` (`citadel daemon status` prints the pid).
- `citadel update`: when there is a newer version, it prints the `cargo install` command that upgrades. Close your agents and stop any running `citadel` first.

## Alternative: Container (Docker)

The `Makefile` drives Docker by default. Apple's `container` CLI ([`apple/container`](https://github.com/apple/container)) also works: add `RUNTIME=container` to any target (for example `make build RUNTIME=container`). It is still beta, and its build VM cache once grew to 98 GB and filled the disk (clear it with `container builder delete`), so Docker is the default.

```bash
# Build the multi-stage non-root image (includes Chromium for --render-js Sources)
make build

# Lite image without Chromium; --render-js Sources fall back to static HTTP
make build-lite

# Start the container (Web UI + REST API + MCP HTTP on loopback)
make run

# Mount a local Markdown folder read-only at /sources/books
BOOKS_DIR=/path/to/your/markdown make run
```

Open the embedded Web UI at **http://127.0.0.1:4317**.

`make run` publishes the port on `127.0.0.1` only. If you write your own `docker run`, do the same (`-p 127.0.0.1:4317:4317`) and do not use host networking: the server has no authentication, and inside a container it cannot warn you that it is exposed.

Useful `Makefile` targets:

```bash
make logs                      # Inspect container logs
make exec CMD="list"           # Run CLI commands inside the container
make exec CMD="sync --all"     # Trigger a manual sync inside the container
make stop                      # Stop the running container
make clean                     # Stop and remove the container (preserves data volume)
```

## Alternative: Install from a Local Checkout

For development, install from a cloned repository instead:

```bash
make install          # cargo install --path . --locked --force (default features, includes chrome)

make install-lite     # same, with --no-default-features (no headless-browser support)
```

## Quick Start

```bash
# Index a docs site (or a local Markdown folder) and run its first Sync
citadel add https://docs.example.com --name example-docs

# Browse and search it in the Web UI
citadel ui

# Connect your coding agents (skill + MCP entry)
citadel setup
```

In the container, run the same commands through `make exec`, for example `make exec CMD="add https://docs.example.com"`; the Web UI is already running at http://127.0.0.1:4317.

## MCP Client Configuration

`citadel` exposes two MCP tools:

- **`query`**: Execute a single read-only SQLite/FTS5 `SELECT` statement against the vault (`v_sources`, `pages`, `sections`, `pages_fts`, `sections_fts`, `v_recent_changes`) with `SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only = ON`, authorizer allowlist, 5-second timeout, and row/byte caps.
- **`manage`**: Register, update, sync, or remove sources (`add`, `update`, `sync`, `remove`) with directory canonicalization on local paths. Every entry point (CLI, UI, MCP, daemon) refuses Private origins (loopback, private network, link-local, CGNAT, `localhost`, and any host name that resolves to such an address); set `CITADEL_ALLOW_PRIVATE_ORIGINS=1` to index intranet or `localhost` docs. A local folder never yields content from outside itself: symlinks that lead out of it are skipped. An agent cannot use `manage` to lower a Source's `safety_level` or turn off `render_js` on a `medium`/`high` Source, or to remove a Source above its default posture (web: `medium` without `render_js`; local: `low`); those calls are refused with `policy rejected (<reason code>)`.

To give agents search only, hide and refuse `manage` with `citadel mcp --read-only`, `citadel serve --mcp-read-only`, or `CITADEL_MCP_READ_ONLY=1`.

`citadel setup` (see [Agent Skill Installation](#agent-skill-installation)) writes these entries for Claude, Antigravity, and Codex. Use the snippets below for other clients or to configure by hand.

### Streamable HTTP (Recommended with `citadel serve` or the container)

Point Antigravity or any Streamable HTTP MCP client to the endpoint below. Claude Code also needs `"type": "http"` in the `citadel` entry (`citadel setup` adds it for you):

```json
{
  "mcpServers": {
    "citadel": {
      "url": "http://127.0.0.1:4317/mcp"
    }
  }
}
```

### Native `stdio` (`citadel mcp`)

```json
{
  "mcpServers": {
    "citadel": {
      "command": "citadel",
      "args": ["mcp"]
    }
  }
}
```

Read-only variant (no `manage` tool): use `"args": ["mcp", "--read-only"]`.

### Container `stdio` (`docker exec -i citadel citadel mcp`)

```json
{
  "mcpServers": {
    "citadel": {
      "command": "docker",
      "args": ["exec", "-i", "citadel", "citadel", "mcp"]
    }
  }
}
```

With `RUNTIME=container`, use `"command": "container"` instead.

## Agent Skill Installation

The quickest route is the setup wizard, which installs the skill and registers the MCP server for Claude, Antigravity, and Codex in one step:

```bash
# Interactive wizard
citadel setup

# Non-interactive: global skill + stdio MCP entry for Claude and Codex
citadel setup --agent claude --agent codex --scope global --transport stdio -y
```

`--scope local` writes into the current project (for example `.mcp.json`, `.codex/config.toml`); `--scope global` writes into your home directory. Use `--only skill` or `--only mcp` to configure one part, `--transport http` (with `--url`) to point agents at a running `citadel serve`, and `--force` to overwrite existing entries.

To install only the skill, install the embedded `SKILL.md` router so coding agents know the vault schema, FTS5 recipes, and `query`/`manage` workflows:

```bash
# Install into the current repository (.agents/skills/citadel/SKILL.md)
citadel skill install

# Install globally into ~/.agents/skills, symlinked into each agent's skill directory
citadel skill install --global

# Limit a global install to one agent (agents, claude, copilot, opencode; default: all)
citadel skill install --global --target claude

# Install into a custom skills parent directory
citadel skill install --path /path/to/skills
```

Add `--force` to overwrite an existing `SKILL.md` or symlink.

## Core CLI Commands

| Command | Description |
|---|---|
| `citadel add <URL_OR_PATH> [--name SLUG] [OPTIONS]` | Register and sync a documentation URL or local Markdown directory. Options: `--tags`, `--interval` (e.g. `24h`, `30m`; `0` turns off scheduled Syncs), `--max-pages`, `--max-depth`, `--include`/`--exclude` (glob or prefix), `--render-js` (headless Chrome), `--safety-level` (`none`/`low`/`medium`/`high`; default `low` for local, `medium` for web), `--no-sync`. |
| `citadel edit <NAME> [OPTIONS]` | Change a Source: `--safety-level`, `--tags`/`--clear-tags`, `--max-pages`, `--max-depth`, `--render-js <true\|false>`, `--include`/`--clear-include`, `--exclude`/`--clear-exclude`, `--interval`, `--sync`. Raising the safety level re-sanitizes stored pages offline; lowering it needs a Sync to restore stripped content. |
| `citadel inspect <FILE\|-> [--as html\|md] [--safety-level L]` | Dry-run the sanitizer on a local file or stdin (default level `high`) and print each snippet a rule would strip. Writes and fetches nothing. |
| `citadel list [--json] [--totals]` | List configured sources, page counts, health status, safety level (`SAFETY`), pages with stripped content (`STRIPS`), and the storage size of each source (`SIZE` column, an estimate in B/KB/MB/GB), with a total line under the table: `Sources: 412.0 MB · database file: 530.4 MB`. `--json` adds `size_bytes` per source; `--totals` prints only the total line (`--totals --json`: `sources_bytes`, `database_file_bytes`). |
| `citadel show <NAME> [--json]` | Inspect source details, safety level (pages pending re-sanitization, pages with strips), size breakdown (page text, sections, search index, last changes), recent sync runs, and stale/error pages. |
| `citadel impact [PATH] [--since D] [--exclude GLOB]... [--check] [--json]` | List the files at or under `PATH` (default `.`) that cite a documentation page which is gone, failing or changed (see [Doc impact](#doc-impact)). |
| `citadel sync [NAME \| --all] [--prune]` | Manually sync one or all sources (optionally pruning stale pages). |
| `citadel gaps [NAME] [--limit N] [--json]` | Report what web Sources' active pages link to and the vault lacks. Reads only; see [Coverage gaps](#coverage-gaps). |
| `citadel changes [--source NAME]... [--since DUR] [--breaking] [--limit N] [--json]` | Rank the recorded Page changes by whether they are likely breaking: removed code names, removed headings and new deprecation notices. Reads only the vault (default 50 changes). [Example and limits](#what-changed-and-does-it-matter). |
| `citadel verify <FILE\|-> [--source NAME]... [--min-words N] [--json]` | Check that the quotes in an answer are in the vault: `verified`, `outdated` (only in a stale or error page), `removed` (deleted by the page's last change) or `missing`. Exits 1 unless every checked quote is `verified`. See [Checking quotes](#checking-quotes). |
| `citadel rm <NAME> [--yes]` | Remove a source and cascade-delete its indexed pages. |
| `citadel query "<SQL>" [--limit N] [--format table\|json\|csv]` | Run a read-only SQLite/FTS5 query against the vault (default 50 rows, max 200). |
| `citadel pack build "<TERMS>" [--source NAME]... [--max-words N] [--output FILE] [--force]` | Write the best-matching Sections as one Markdown file with a manifest (default 3000 words). |
| `citadel pack check <FILE> [--json]` | Compare a pack with the vault; exits 1 if a Section is changed, Stale or missing, or the file was edited. |
| `citadel pack refresh <FILE> [--force]` | Rebuild a pack from its own manifest; `--force` discards edits made by hand. |
| `citadel ui [--port PORT] [--no-open]` | Launch the embedded local Web UI server on `127.0.0.1` (default port 4317; falls back to a free port if 4317 is taken). |
| `citadel serve [--bind ADDR] [--mcp-read-only]` | Run the all-in-one server (daemon + Web UI + MCP Streamable HTTP on `/mcp`); default bind `127.0.0.1:4317` (also respects `CITADEL_BIND`). No authentication: see [Security](#security) before you bind anything else. |
| `citadel mcp [--read-only]` | Run the MCP server over `stdio` (newline-delimited JSON-RPC 2.0); `--read-only` hides and refuses `manage`. |
| `citadel daemon <start [--foreground]\|stop\|status\|install\|uninstall>` | Manage the background scheduler/watcher and OS service registration. |
| `citadel doctor [--json]` | Read-only health report: versions, what is running, and where the skill and MCP entry are set up. Exits 1 if a check fails. |
| `citadel skill install [--global [--target T] \| --path DIR] [--force]` | Install the embedded agent router `SKILL.md`. |
| `citadel setup [--agent A] [--scope S] [--transport T] [--only O] [--force] [-y]` | Wizard that installs the skill and MCP entry for Claude, Antigravity (`agy`), and Codex. |
| `citadel update [--check] [-y]` | Check for or install the latest GitHub Release binary (macOS and Linux; on Windows, when there is a newer version, it names the `cargo install` command, but not with `--check`). |

All commands also accept `--data-dir <DIR>` (or `CITADEL_HOME`) to override the vault data directory.

### Coverage gaps

```text
$ citadel gaps docs
docs: 2 pages stored (max_pages 2)
  missed (1 URL; linking pages, URL):
       2  https://docs.example.org/guide/reference
  out of scope (1 URL):
    /api/  1 URL, linked from 1 page
  external (1 URL):
    github.com  1 URL, linked from 1 page
  hint: The page budget is probably used up (2 pages stored, max_pages 2): `citadel edit docs --max-pages 100 --sync`. A new Source or --include patterns would cover the top out-of-scope group. --include patterns replace the path prefix, so list that too.
```

- `missed`: the Source's scope would store it, but no page is stored under this URL. `out of scope`: same host and port (equal when both use their own scheme's default port, or both name the same other port), but the path prefix or a pattern keeps it out. `external`: another host or port.
- A URL can stay `missed` for several reasons. The known ones include:
  - the page budget (`--max-pages`) ran out; Markdown twins, redirects and duplicates use it too, so it can run out before that many pages are stored;
  - its path is deeper than `--max-depth` allows, or `robots.txt` disallows it;
  - the crawl never finds it: links are followed from HTML pages, not from Markdown ones, and not to some file endings, such as `.txt`, `.yaml`, `.xml` or `.csv` (`sitemap.xml` or `llms.txt` can list such a URL);
  - it redirects: only the destination is stored (as an error page when it fails), and nothing when the destination is outside the Source. No Sync or budget clears this;
  - it is the Markdown twin a page declares at another address (`rel="alternate"`): its text is stored under the page's URL. No Sync or budget clears this;
  - it is a duplicate by `rel="canonical"` (the same path with another query): only the canonical URL is stored. No Sync or budget clears this, unless a page is stored at the URL without its query;
  - it was read from a relative link and does not exist (below), or no Sync has run since the link or your settings changed.

  A URL whose fetch failed or returned an error status is not `missed`: it is stored as an error page.
- Links converted from HTML are stored percent-decoded, so a missing URL can differ from the address on the site.
- For the same reason a real gap can be hidden: `/docs/h` counts as stored when only `/docs/h%23z` is.
- A link whose URL or text has unusual characters can be changed or lost when a page is converted to Markdown; its page may then be reported although stored, or a gap not reported (for example an unbalanced parenthesis in the URL, an unbalanced `]` in the link text, or `%2F` in a page-relative link).
- The commands a hint prints carry no `--data-dir`: add yours if you gave one.
- `--include` patterns replace the Source's path prefix: list the prefix too, or the next complete Sync marks the Pages outside them stale (`--prune` deletes them).
- A run during a Sync is not one snapshot; run it again when the Sync has ended.
- A Source without active pages has nothing to check: it says so and suggests `citadel sync <name>`. In `--json`, `active_pages` is the number of pages read.
- `--limit` (default 10) caps each list per Source. Only web Sources are checked; nothing is fetched or changed.
- Only links in the stored text are seen. Converting a web page removes navigation, footers, sidebars (`<aside>`, role complementary) and dialogs, so a page linked only from there can be missed.
- The vault does not record what a relative link was relative to. A reported URL that came from one may not exist (a Markdown twin in another directory, or a `<base href>`), another Sync does not clear it, and a real gap can stay hidden when another reading of the link matches a stored page.

### Doc impact

`citadel impact` reads the `http(s)://` URLs in your files and looks each one up among the vault's stored pages. It reports pages that are `gone` (stale), `failing` (last fetch failed) or `changed` (a change recorded within `--since`, default `30d`), with the `file:line` places that cite them. It only reads the vault and your files: no page is fetched, so run `citadel sync` first for fresh results. With `--check` it exits 1 when a page is affected, for example in a scheduled CI job that keeps its vault between runs (a new vault has no history, so nothing is `changed` there):

```bash
citadel sync --all
citadel impact . --since 7d --check
```

Limits:

- `--since` is one window for the whole run; it does not know when each file was written.
- `.gitignore` is not read. Below `PATH`, hidden directories (except `.github`), `target`, `node_modules`, `vendor`, `dist`, `build`, `__pycache__` and symlinks are skipped. So are binary files and files over 1 MiB, with a warning when `PATH` is that file. Add more with `--exclude`, a glob relative to `PATH` (`*` also matches `/`; a leading `./` is ignored and a trailing `/` matches directories only; a pattern with a leading or doubled `/`, or a `.` or `..` part, is an error). On Windows `\` works like `/`, and a pattern that starts with a drive letter is an error. `--exclude` does not apply to a file given as `PATH`.
- A file or directory that cannot be read is a warning and does not fail `--check`.
- Two addresses name one document when their paths are equal once trailing `/`, the index names `index`, `index.html` and `index.htm`, and `.md` are stripped until nothing changes. A URL with a query falls back to the pages without it.
- A page merged into another one (a query variant or Markdown twin) is judged by the live page. A stored page that a redirect replaced cannot be told from a removed one and is reported `gone`, as is a twin at another address. A query variant or twin that really vanished is judged by the live page.
- A URL ends at whitespace, quotes and typographic marks such as `“ ” …`; write such characters percent-encoded if they belong to it. Punctuation and `*` at its end are left out, and `_` only where one opens before it (`_https://ex.com/a_`), so `__main__` is kept; `_` around a longer phrase therefore stays on the URL. `<…>` delimits a URL exactly, brackets and punctuation included, as long as no white space, quote or other `<` comes before the `>`.
- A URL cut at `{`, such as `https://ex.com/{version}/guide`, is a template: it is left out, and not counted as "not in the vault". `<` only ends a URL, because a placeholder cannot be told from an HTML tag, so `https://ex.com/<version>` cites `https://ex.com/`.
- A character and its percent-encoding are the same URL, except `/`, `?`, `#` and `%`, and in a query `&`, `=` and `+`. HTML entities are not decoded: `&amp;` in an attribute stays as written.
- The vault keeps one change per page, so the change time and line counts are those of the most recent recorded change, not of everything that changed within the window.
- Line counts of a diff cut at 64 KB may be too low and are shown as `12+`.

### Context packs

A context pack is a documentation excerpt you can commit next to `AGENTS.md`, so that an agent without Citadel has it too. The file records where each Section came from, so it can be checked and rebuilt:

```bash
citadel pack build "incremental model" --source dbt --output docs/dbt-pack.md
citadel pack check docs/dbt-pack.md     # exit 1 once the vault no longer matches
citadel pack refresh docs/dbt-pack.md
```

A pack kept inside a local Source is never packed into itself. Citadel does not write a pack over its database or inside its data directory. The budget (`--max-words`) counts words, not tokens: Citadel ships no model tokenizer. `check` says whether the packed text is still in the vault; it does not look for better matches added since (`refresh` does). It compares with the vault on that machine, so sync first.

### What changed, and does it matter

After a few Syncs, `citadel changes` puts the changes that are likely to break something first:

```text
$ citadel changes --since 7d
likely breaking  demo  guide.md
  CLI guide (changed 2026-12-23T00:00:50Z, +4/-9)
  removed code: --full-refresh, DBT_PROFILES_DIR, etc/dbt
  removed heading: Full refresh
routine  demo  intro.md
  Intro (changed 2026-12-23T00:00:50Z, +1/-1)
1 likely breaking, 1 routine
```

Read "likely" as a guess:

- Only the last recorded change of a Page is seen, and at most 64 KB of its diff. The output marks an incomplete one.
- A removal is missed while the Page still mentions the name anywhere, a comment included. One can be reported that is none when markup now splits the name.
- Deprecation notices are found by English words that stand on one line.
- Raw HTML is read best effort, and only for deprecation notices.
- A 2 MB Page with 100,000 names takes roughly 50 to 100 times its size in memory.

The [specification](Docs/SPEC.md#ranked-changes-changes) has the exact rules and limits.

### Checking quotes

```bash
$ citadel verify answer.md
verified  "the default port is 4317 unless you pass --bind"  notes guide.md (active, changed 2026-12-01T09:30:00Z)
missing   "the daemon refreshes every Source once an hour"
2 checked: 1 verified, 0 outdated, 0 removed, 1 missing; 0 skipped
```

A quote is a block quote (also `<blockquote>`), or a `"…"` or `“…”` span in prose or HTML text (other quote marks are not checked), of at least 4 words with a letter or a digit (`--min-words`). Matching is by whole words. Markdown syntax, the page's HTML tags, spacing, case, the style of quote marks, and whether a dash is en or em make no difference; a hyphen is not a dash. Punctuation is ignored only at the ends of a quote, and `...` skips text where it stands alone or starts or ends a word (not in code such as `a[...]`). The parts around it may be single words anywhere later on the same page, so a quote made of short parts proves little. So `50%` is not `50`, and a true paraphrase in quote marks is `missing`. A quote is also found when the page has it exactly as typed, for example `Set __name__ to main` without the page's backticks; the report then shows it as typed, but a reader of the rendered answer can see something else (`2**3**2` as 232, `&lt;` as `<`, a comment not at all). `removed` sees only each page's last recorded change (at most 64 KB of it). The answer is at most 1 MiB. Nothing is written or fetched.

### Update checks

Interactive CLI commands and the Web UI check GitHub Releases for a newer version at most once every 24 hours, in the background, and show a notice when there is one. Set `CITADEL_NO_UPDATE_CHECK=1` to turn this off; `citadel update` still works.

## Security

**The server.** `citadel ui` and `citadel serve` have no authentication. They listen on `127.0.0.1` and refuse every request, reads included, whose `Host` (or `Origin`, when the browser sends one) is not loopback. If you bind `serve` to another address outside a container, it logs a warning that it is reachable from the network. For remote use, keep the default bind and take one of these:

- an SSH tunnel: `ssh -L 4317:127.0.0.1:4317 your-host`, then open http://127.0.0.1:4317;
- a reverse proxy that authenticates users, sends a loopback `Host`, and drops or rewrites the browser's `Origin`.

**Private addresses.** Citadel checks what a web Source's host name resolves to when you add it, before every Sync, and again when its HTTP clients connect, redirects included. For `render_js` Sources, the Chrome that Citadel launches is pinned to the checked address, and a page is stored only when it was read from its own origin. Chrome does follow a rendered page's redirect to a private address, but Citadel drops that page and stores nothing of the target. What this does not cover:

- a browser you provide through `CHROME_URL`: only the check before the Sync applies (behind a proxy, only the check of the URL's text);
- a Source reached through an HTTP proxy: the proxy resolves names, so only the URL's text is checked. The Chrome that Citadel launches uses the same proxy;
- scripts on a rendered page, as in any browser: they can send blind requests to other hosts, and read a private service that itself allows cross-origin reads.

The first two log a warning on every Sync. The full list is in [Docs/SPEC.md](Docs/SPEC.md), section 4.1.

### Proxies

To crawl public sites through a proxy, set `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` to an `http://` or `https://` proxy, and list hosts to reach directly in `NO_PROXY`. A proxy set only in the operating system is not used, and `socks*://` proxies are not supported. A proxy URL with credentials works for static crawls but not for `render_js`: Citadel would have to put them on Chrome's command line, where other local processes can read them. For those Sources, use a proxy without credentials, or a browser at `CHROME_URL` that is set up for the proxy. The background daemon does not inherit your shell's environment, so give its service the variables too: on Linux with `systemctl --user edit citadel`, as shown [below](#troubleshooting-render_js-on-linux); on macOS with `launchctl setenv HTTPS_PROXY <url>`, then `citadel daemon stop && citadel daemon start` (repeat after a reboot).

## Troubleshooting `render_js` on Linux

Natively, Citadel keeps Chrome's sandbox on. On Ubuntu 23.10+ (and other distros that restrict unprivileged user namespaces through AppArmor), a Chrome or Chromium without its own AppArmor profile cannot start that sandbox, so every `render_js` Sync fails with `No usable sandbox!`. Fixes, safest first:

1. Use a browser that ships an AppArmor profile (Google Chrome's `.deb`, the Chromium snap), or give yours one. See [Chromium's AppArmor guide](https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md), which also covers the system-wide `sysctl` alternative.
2. Point `CHROME_URL` at a browser that runs elsewhere (e.g. `http://127.0.0.1:9222`). Citadel cannot pin that browser to the checked address (see [Security](#security)).
3. Set `CITADEL_CHROME_NO_SANDBOX=1` to launch Chrome without its sandbox. This weakens isolation from the pages Citadel crawls; use it only for sites you trust.

Chrome also refuses to run as root with its sandbox on, whatever AppArmor allows: run Citadel as a regular user, point `CHROME_URL` at a browser that runs elsewhere, or set `CITADEL_CHROME_NO_SANDBOX=1`. The container image is not affected: there, the container is the isolation boundary.

The background daemon does not inherit your shell's environment. To set the variable for it on Linux, run `systemctl --user edit citadel` and add:

```ini
[Service]
Environment=CITADEL_CHROME_NO_SANDBOX=1
```

Then restart it with `systemctl --user restart citadel`.

## Documentation

- [Docs/PRD.md](Docs/PRD.md) — Product scope, user journeys, and requirements.
- [Docs/SPEC.md](Docs/SPEC.md) — Architecture, SQLite + FTS5 schema, MCP contracts, and deployment details.
- [Docs/resource-usage.md](Docs/resource-usage.md) — Memory and CPU measurements and how they were taken.
- [Docs/adr/](Docs/adr/) — Architecture decision records.
- [CONTEXT.md](CONTEXT.md) — Domain glossary (Source, Origin, Sync, Sync claim).

## Development

Contributors and coding agents follow [AGENTS.md](AGENTS.md). Every change must pass:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
