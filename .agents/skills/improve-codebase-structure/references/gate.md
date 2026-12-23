# The Gate

Sorts each candidate into **decide** or **queue**. The test behind every rule: if this turns out wrong, does `git revert` on a local branch fully repair it, and would the checks have told us?

Queue only what you would do if the user said yes. A candidate that isn't worth its cost is dropped, whatever it trips.

## Queue these

| Trigger | How to spot it |
|---|---|
| **Hard to undo** | Data or schema migrations. Deleting code or files whose use you cannot rule out. Anything that leaves the local branch: push, merge, publish, deploy. |
| **Outside consumers** | The change alters what outsiders see of: exports of a published package, package entry points (`exports`, `main`, `bin`, `[project.scripts]`), CLI commands and flags, HTTP routes and URLs, events and queue messages, persisted or serialised formats, tables, views and columns read outside the repo, configuration keys and environment variables. Reworking code behind an unchanged one is not a trigger. Where a published package declares its public interface (`__all__`, `exports`, its docs), that is what counts; where it doesn't, every importable path does. |
| **Security, auth, payment** | The change alters what such code does or when it runs, including code that works out what a customer is charged. Restructuring the logic itself counts, since a lost edge case is hard to see; moving files or whole functions unchanged does not, once a line-by-line comparison shows they are unchanged. |
| **Checks cannot verify it** | No check would go red if the change were wrong. See below. |
| **Reverses a documented decision** | An ADR, or a rule in the agent instructions or architecture docs. Queue it only when the friction is real enough to reopen the decision; otherwise drop it. |

**Shrink before you queue.** Often only part of a candidate trips the gate. Keep the old entry point re-exporting the new location, or leave the persisted name alone, and the rest can go ahead. Queue only the part that needs the user, and record the split. Shrink only if the part that goes ahead is worth having even when the user says no to the rest. A re-export kept for outsiders is a finished state, not a new candidate.

## Can the checks verify it?

Name the check that would go red if this change were wrong. If you can't, it is unverified. A single test that already fails or is flaky in the baseline can't tell you; the rest of the suite still can, and the same goes for old type and lint errors.

- **Imports and references** that a compiler, type checker or bundler resolves: verified by that check.
- **Behaviour**: verified by a test that runs the changed code and asserts on the result you could get wrong. Missing one? Write it first, at the nearest interface that survives the change, usually a caller's, and see it pass on the old code. If no interface survives, write it at the current one and port it afterwards: same inputs, same expected results, only the call changes. Commit it with the change. That turns an unverified candidate into a verified one.
- **Paths resolved at run time** (dynamic imports, plugin discovery, templates, fixtures, file reads relative to the source, names in config, serialised class paths): verified only if a check loads that path. Search for the old path, its parent folder and the module name as strings, and for loaders that build paths (globs, dynamic imports), which contain neither. Every hit that is loaded at run time, or used by a build, CI or deploy step, is exercised by a check or a reason to queue. For config that no check runs, such as a CI path filter or CODEOWNERS, comparing what it matches before and after counts as the check. Hits in docs and comments are updated in the same commit, except history such as changelogs and ADRs.
- **Docs and comments**: read them against the code. That is enough to decide.
- **No checks at all in the repo**: only what a test you write first can cover goes ahead. Use the language's built-in runner or one already installed, and add its command to the baseline. Adding a dependency is a question for the queue.

Steps the repo wants at release time, such as a version bump, belong to the user's merge: name them in the report.

## Can you rule out use?

Deleting needs all of these: no reference in the repo, including strings, config, templates, scripts and docs; not exported to outside consumers; not reachable by a framework's naming convention or by reflection. One unknown means queue. Code whose behaviour you moved elsewhere, with every caller updated, is a move and not a deletion.

## How to queue

Write to the ledger, then carry on with candidates that don't depend on it:

- **Question**: one decision, phrased so that "yes" accepts your recommendation.
- **Files and evidence**: what it touches, what was found, and what you searched.
- **Options**: what each one leads to, always including leaving it as it is.
- **Recommendation**, and why.
- **What could break**, who would notice, and how to undo it.
- **Blocks**: which other candidates wait for the answer.

Present the queue at the end of the run, or as soon as nothing else can proceed.

Permission comes from the user, in their request or in an answer, and covers exactly what they named: "dead code can go" allows deletions, not migrations. If the repo shows a risk that the request doesn't mention, such as a comment saying that customers still run the script, queue it with that fact. If a request in a gated area can be read two ways, take the reading that leaves behaviour unchanged.
