# HTML Report Format

The end-of-run report is a single HTML file, `report-<timestamp>.html`, written next to the ledger in the OS temp directory so nothing lands in the repo. After a resume, write a new one that covers the whole branch, compares with the first baseline and marks what is new. If you have a browser tool, look at the page and fix what doesn't render. Open it with `open` (macOS), `xdg-open` (Linux) or `start` (Windows). With no display, just give the path.

Its reader was away during the run. They want to know, in this order: what needs me, what changed, can I trust it, what did you decide for me.

Tailwind and Mermaid both come from CDNs, so the styling and diagrams need a network connection. Mermaid handles graph-shaped diagrams reliably; hand-built divs and inline SVG handle the more editorial visuals (trees, mass diagrams, cross-sections). Mix the two.

## Scaffold

```html
<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>Architecture run for {{repo name}}</title>
    <script src="https://cdn.tailwindcss.com"></script>
    <script type="module">
      import mermaid from "https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs";
      mermaid.initialize({ startOnLoad: true, deterministicIds: true, theme: "neutral", securityLevel: "strict" });
    </script>
    <style>
      .seam { stroke-dasharray: 4 4; }
      .leak { stroke: #dc2626; }
      .deep { background: linear-gradient(135deg, #0f172a, #1e293b); }
    </style>
  </head>
  <body class="bg-stone-50 text-slate-900 font-sans">
    <main class="max-w-5xl mx-auto px-6 py-12 space-y-12">
      <header>...</header>
      <section id="questions" class="space-y-6">...</section>
      <section id="changes" class="space-y-10">...</section>
      <section id="checks">...</section>
      <section id="decisions">...</section>
      <section id="not-done">...</section>
    </main>
  </body>
</html>
```

Escape `<`, `>` and `&` in anything copied from the repo.

## Sections

**Header.** Repo name, date, branch, start and end commit, passes used of the limit, why the loop stopped, and the command to review it all (`git log -p --stat --reverse <start>..<branch>`). A compact legend: solid box = module, dashed line = seam, red arrow = leakage, thick dark box = deep module. No introduction paragraph.

**Questions for you.** One card per queued question, with every field of its queue entry (see [gate.md](gate.md)). The reader should be able to answer without opening the code. If there are none, one line saying so.

**Changes.** One `<article>` per commit, in order:

- **Title**: short, names the change ("Collapse the Order intake pipeline", "Move the date helpers into Billing").
- **Badge row**: level (`Module` or `Folder`), the dependency category for a module change, and the commit hash.
- **Files**: monospaced list, `font-mono text-sm`. For a move, old path → new path.
- **Before / After diagram**: the centrepiece, two columns side by side.
- **Evidence**: one sentence with the measured signal, or the friction and where it shows if nothing was measured. What hurt.
- **Change**: one sentence.
- **Wins**: bullets, 6 words or fewer.
- **Verified by**: the check that would go red if this were wrong, and any test written, ported or removed, with its replacement.
- **Undo**: `git revert <sha>`. Try each one from the branch tip in a temporary worktree first. Running the fastest check that resolves references is enough. If it conflicts or breaks that check, name the later commits to revert before it.

**Checks.** A table with a row per command: baseline, after the last commit, and difference. Include the number of tests, failures that were there before, flaky tests, and commands that could not run and why. Say so if a substitute stood in for `six-hats`.

**Decisions taken for you.** A table: commit, decision, options, choice, reason. Include the blocker and major findings of `six-hats` that you rejected.

**Not done.** Candidates reverted, dropped or still open, each with its reason in one line. Add bugs you came across and did not fix, saying whether you reproduced them, and the ADRs, glossary terms and release steps you suggest. If the scan found the structure sound, list what was measured and the values.

## Diagram patterns

Pick the pattern that fits the change; variety is part of the point. If a diagram needs a paragraph to be understood, redraw it.

- **Mermaid graph**: "X calls Y calls Z, and look at the mess", or imports between folders. Always quote labels: a path or a call such as `src/orders/` or `getOrder(id)` breaks the parser otherwise. Leaking arrows are red, the deep module dark; `linkStyle` counts arrows from 0, so leave it out when nothing leaks. Sequence diagrams suit "before: 6 round-trips; after: 1."

  ```html
  <div class="rounded-lg border border-slate-200 bg-white p-4">
    <pre class="mermaid">
      flowchart LR
        A["OrderHandler"] --> B["OrderValidator"]
        B --> C["OrderRepo"]
        C -->|leak| D["PricingClient"]
        linkStyle 2 stroke:#dc2626,stroke-width:2px;
    </pre>
  </div>
  ```

- **Folder tree**: for moves. Two `<pre>` trees showing only the folders involved, with moved files in one accent colour on both sides and everything else grey.
- **Hand-built boxes and arrows**: when Mermaid's layout fights you, for example one thick-bordered deep module with greyed-out internals.
- **Cross-section**: horizontal bands for the layers a call passes through. Before: six thin ones. After: one thick band.
- **Mass diagram**: two rectangles per module, interface and implementation. Shallow: nearly equal. Deep: short interface, tall implementation. Draw it from real counts and show them.
- **Call-graph collapse**: a tree of calls as nested boxes, then one box with the now-internal calls faded inside it.

## Style and tone

- Editorial, with generous whitespace. One accent colour (emerald or indigo), red for leakage, amber for warnings. Diagrams about 320px tall, so before and after fit side by side.
- No scripts beyond the two CDN imports.
- Plain English, concise. A sentence that could be a bullet is a bullet; a bullet that could be cut is cut.
- The architectural nouns and verbs come straight from the "codebase-design" skill, and the domain nouns from the project's glossary. **Use exactly:** module, interface, implementation, depth, deep, shallow, seam, adapter, leverage, locality. **Never substitute:** component, service, unit (for module) · API, signature (for interface) · boundary (for seam) · layer, wrapper (for module). For directories, say folder.
- Wins name the gain in those terms: "locality: bugs concentrate in one module", "leverage: one interface, N call sites", "folder found by its glossary name". "Easier to maintain" and "cleaner code" say nothing.
- Report failures as plainly as wins, and copy every figure from the ledger or saved output.
