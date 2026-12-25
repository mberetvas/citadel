# UI/UX Polish Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the embedded Web UI good enough for daily reading and Source management, over at least three audit rounds.

**Architecture:** Plain JS/CSS in `src/ui/assets/`. Markdown rendering moves to its own file, `markdown.js`, tested with `node --test`. `app.js` keeps view state in the URL hash and polls only while a Sync runs.

**Tech Stack:** Vanilla JS, CSS, `rust-embed`, headless Chrome.

**Spec:** `Docs/superpowers/specs/2026-12-24-ui-ux-polish-design.md`

## Global Constraints

- No framework, build step, CDN, inline style or inline script.
- No polling when nothing is syncing.
- WCAG AA contrast in both themes; terms from `CONTEXT.md`.
- The CSP, the Host/Origin guard and the read-only boundary do not change.
- The real vault is never opened; every check runs on a seeded copy.
- Version 0.12.0.

## Review Focus

1. A Page with hostile Markdown (deep nesting, script in a table cell): stays inert and fast. Task 1.
2. A response that arrives after the user moved on: is dropped, never shown. Task 2.
3. A Sync started elsewhere (CLI, daemon, another tab): its progress shows too. Task 2.
4. A link to a Page that no longer exists, or to a removed Source: says so and offers a way back. Task 2.
5. The server stops while the UI is open: the UI says it cannot reach Citadel, and recovers. Task 2.

### Task 1: Markdown renderer

**Files:** create `src/ui/assets/markdown.js`, `tests/ui/markdown.test.mjs`; modify `src/ui/assets/{index.html,app.js,style.css}`, `src/ui/mod.rs`, `.github/workflows/ci.yml` (run the JS tests in `lint`).

**Interfaces:** produces `globalThis.CitadelMarkdown = { render(md, { baseUrl }), escapeHtml(value), slugify(text) }`.

- [ ] Tests for tables, nesting, numbering, headings, links, images, hostile input; see them fail.
- [ ] Implement; `node --test tests/ui/*.test.mjs` passes.
- [ ] Point `app.js` at it, move the Rust asset test for NUL and `//` to `markdown.js`, commit.

### Task 2: Round 1, behavior

**Files:** `src/ui/assets/*`, `src/ui/mod.rs`.

- [ ] Extend the asset tests: `POLL_MS`, `detailSeq`, `aria-current` on Page items, `page=` and `q=` in the hash; see them fail.
- [ ] Sync progress: while any Source is `syncing`, re-read the Sources every 2 s, stop when none is or the tab is hidden, and announce the result per Source.
- [ ] URL state: `#browser?source=&status=&q=&page=`, pushed on picking a Page, replaced while typing.
- [ ] Focus: selection updates in place, never by re-rendering the list.
- [ ] Phone: below 1024 px the Browser shows the list or the Page, with a Back control.
- [ ] Empty vault: one panel with what Citadel does and an Add Source button.
- [ ] The highest-ranked findings of the round 1 audit.
- [ ] Screenshots, critic, fixes, checks, commit.

### Task 3: Round 2, visual consistency

- [ ] Fresh audit of the result; apply one type scale, spacing scale and badge color roles as tokens; fix narrow widths and contrast.
- [ ] Screenshots, critic, fixes, checks, commit.

### Task 4: Round 3, fresh audit

- [ ] A new auditor that has seen neither earlier list; fix what is significant.
- [ ] Screenshots, critic, fixes, checks, commit. A fourth round runs only if significant findings remain.

### Task 5: Release preparation

- [ ] `Docs/SPEC.md` section 7, `Docs/VERIFICATION.md` (JS tests), README screenshots, version 0.12.0.
- [ ] Full checks gate, push the branch, open the PR, HumanAudit handoff.
