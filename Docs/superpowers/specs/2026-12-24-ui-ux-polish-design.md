# UI/UX polish of the embedded Web UI: design

**Status:** approved 2026-12-24. **Release:** 0.12.0.

## Intent

Make the Web UI good enough for daily reading and Source management (PRD FR-5.1 to FR-5.6, journey 4), judged by how it looks and behaves in the browser.

## Goals

- Reading: Markdown tables, nested lists, numbered lists around code blocks and headings of every level render correctly.
- Sync: progress and result of a Sync are visible until it ends, without a manual refresh.
- Keyboard: every action is reachable, and focus stays where the user is.
- Links: view, filters, search and open Page are in the URL, so Back, reload and sharing work.
- Phone: picking a Page shows that Page; no view scrolls sideways.
- First run: an empty vault explains the next step.
- One consistent hierarchy, spacing, type and color, with WCAG AA contrast in both themes.

## Non-goals

New views, changes to the CLI, MCP or daemon, authentication, a new brand.

## Anti-goals

A framework, a build step, a CDN, inline styles or scripts (the CSP refuses them), more idle RAM, polling when nothing is syncing.

## Constraints

Vanilla JS and CSS embedded through `rust-embed`; the terms of `CONTEXT.md`; the Host/Origin guard, CSP and read-only boundary stay as they are; the real vault is never opened.

## Approaches

1. **Refine the current look in plain JS/CSS (picked).** Keeps a sound base (cobalt, Porthole logo, four views); every change stays reviewable.
2. Redesign from zero: more visual freedom, but discards what works and raises regression risk.
3. A framework (Preact, Svelte): easier state handling, but adds a build step to a self-contained binary.

## Process

At least three audit rounds, each: audit the running UI, implement the highest-ranked findings, compare screenshots, have a separate expert critic review the running UI, screenshots and diff, fix its findings, verify visually. A fourth pass runs only if significant findings remain; after that, stop and report.

- Round 1: behavior (the goals above).
- Round 2: hierarchy, consistency, narrow widths, contrast.
- Round 3: a fresh audit of the result, including states and journeys not touched before.

## Builder's calls

Tests: asset tests in `src/ui/mod.rs` as today, plus browser checks of behavior. README screenshots are refreshed. `Docs/SPEC.md` section 7 is updated with the behavior.
