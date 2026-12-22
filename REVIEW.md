# REVIEW.md — Review rules for Citadel

Project invariants live in AGENTS.md (Engineering Invariants). These rules set how a review ranks and filters findings. Verification loops for authors live in Docs/VERIFICATION.md; a review does not run them.

## Important
- A Source change that skips the Private-origin rule on any entry point: CLI, Web UI (including the local UI), MCP, or daemon. The local UI is not trusted more than MCP.
- Pages deleted, or marked stale or error, when the Sync never checked them (capped, stalled, or failed crawls).
- A Sync claim that can stay held after its Sync ends, including when a caller's future is dropped between the claim and its guard.
- Code that starts, stops, or restarts the daemon outside its service manager, or that acts on a service, pid file, or process without checking it belongs to this vault (`data_dir`).
- Include and exclude patterns that the crawl filter and the store filter read differently.
- Any write to stdout in `citadel mcp` other than JSON-RPC frames, and any MCP `query` that bypasses `src/db/readonly.rs`.

## Nit at most
- Commit or PR scope (one atomic task), Lessons wording, and docs phrasing.
- `unwrap()` or `expect()` outside tests, unless it can panic on user input.
- Missing HumanAudit evidence or verification loops: the author checks these, not the review.

## Skip
- `Docs/AtomicTasks/**`, `Docs/superpowers/**`, `Docs/NewFeatures/**`, `Cargo.lock`, `.claude/code-review/eval/**`.
- Formatting and lints that `cargo fmt` and `cargo clippy -D warnings` already enforce.

## Evidence
- Claims about how spider, chromey, or another dependency behaves need a `file:line` in that crate's source or a test in this repo, not a guess from a name.
- Report at most 5 nits.
