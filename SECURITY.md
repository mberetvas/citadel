# Security policy

## Supported versions

Only the latest release receives security fixes. Run `citadel update` to get it.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub:
**Security → Report a vulnerability** on
[mberetvas/citadel](https://github.com/mberetvas/citadel/security/advisories/new).

Do not open a public issue, pull request or discussion for a vulnerability.

You can expect a first reply within a week. Once a fix is released, the advisory is published
with credit to the reporter, unless you ask to stay anonymous.

## Verifying a release

Every release asset carries a signed build provenance attestation, and published releases are
immutable. To check a downloaded archive:

```bash
gh attestation verify citadel-vX.Y.Z-<target>.tar.gz -R mberetvas/citadel
```

## Reviewed CodeQL alerts

CodeQL scans the Rust, JavaScript, Python and GitHub Actions code on every push to `main`, on pull
requests and weekly. The alerts below were checked against the code at commit `30c8858` on
2026-12-25. They stay open on GitHub. A verdict holds only for the code it describes: review it
again when that code changes.

Verdicts: **false positive** (the reported problem cannot happen), **test code only** (not in the
shipped binary), **by design** (the behaviour is intended, and other controls contain it).

| Alerts | Rule | Location | Verdict |
|---|---|---|---|
| #15 | `rust/sql-injection` | `src/db/readonly.rs` [168](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/db/readonly.rs#L168) | By design |
| #1 | `rust/uncontrolled-allocation-size` | `src/db/readonly.rs` [198](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/db/readonly.rs#L198) | False positive |
| #2 | `rust/unsafe-deserialization` | `src/mcp/http.rs` [20](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/mcp/http.rs#L20) | False positive |
| #16 | `js/incomplete-multi-character-sanitization` | `src/ui/assets/markdown.js` [244](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ui/assets/markdown.js#L244) | False positive |
| #3 | `rust/cleartext-logging` | `src/ingest/browser.rs` [428](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/browser.rs#L428) | Test code only |
| #4–#7, #9–#14 | `rust/non-https-url` | `src/ingest/web/connect.rs` [472](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L472), [473](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L473), [573](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L573), [574](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L574), [591](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L591), [595](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L595), [605](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L605), [606](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L606), [627](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L627), [629](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web/connect.rs#L629) | Test code only |
| #8 | `rust/non-https-url` | `src/ingest/web.rs` [3457](https://github.com/mberetvas/citadel/blob/30c88582bd05430d05c2a19a5bd8c273563510ef/src/ingest/web.rs#L3457) | Test code only |

### Why each one is safe

- **SQL injection (#15).** Running the caller's own SQL is the purpose of `query`, so there is no
  fixed statement to inject into. What a query can read or change is contained: the database is
  opened read-only with `PRAGMA query_only = ON`, only one `SELECT` statement is accepted, and a
  SQLite authorizer allows reads of listed tables only and refuses writes, `ATTACH` and
  `load_extension`. This verdict covers injection only.
- **Allocation size (#1).** The flagged `Vec::with_capacity` receives `effective_limit.min(64)`, so
  the caller's `limit` can never reserve more than 64 rows there.
- **Deserialization (#2).** The body is parsed into a plain `serde_json::Value`: data only, with no
  caller-chosen types and no code run while parsing. axum refuses bodies over 2 MB, `serde_json`
  stops at 128 nested levels, and invalid JSON gets a parse error.
- **HTML sanitization (#16).** The flagged `replace` does not sanitize HTML for display. It builds a
  heading's slug, and `slugify` then removes every character except letters, digits, whitespace,
  `_` and `-`, so no `<` can remain. The slug is also escaped before it enters the page.
- **Cleartext logging (#3).** The line is an assertion message in a `#[cfg(test)]` module. The
  "secret" is the made-up value `s3cret`, and the test checks that credentials are *not* shown.
- **Non-HTTPS URLs (#4–#14).** All are in `#[cfg(test)]` modules. The requests go to a loopback
  server or port chosen by the test, or fail at a stubbed name lookup. None reaches the network.
