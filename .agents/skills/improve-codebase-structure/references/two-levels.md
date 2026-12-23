# How the Two Levels Meet

A folder can itself be a module: it has an interface (what outsiders import from it) and an implementation (the rest). So the levels share one test, the deletion test, and often one cause. Reconciling means finding that cause, then ordering the work.

## Which level is the problem?

| You see | Ask | Then |
|---|---|---|
| Files in different folders change together | Does one know details of the other? | Yes: the seam leaks, a **module** change. No, they serve one concept: a **folder** move, unless the repo keeps its layers apart throughout. |
| Folders import each other | Does moving one file remove the cycle? | Yes: a **folder** move. No: a **module** change, a seam that turns one direction round. |
| Callers reach past a folder's entry file | Do they need something the interface doesn't offer? | Yes: a **module** change to the interface. No: point them at the entry file. |
| Many tiny files in one folder | Does the deletion test say they are pass-throughs? | Yes: a **module** change, merge them. No: grouping them is a **folder** move, if a reader gets lost. |
| A catch-all folder | Does a file in it have one user? | Yes: a **folder** move to that user. No, but several files share one concept: it may be a **module** waiting to be named. |

Moving functions from one file to another is a **module** change: it needs evidence about those functions, and a file being long is none.

## Reconcile

For each candidate, list the files it touches and **where each ends up**. Then compare candidates that share a file:

- **Same end state**: merge them into one candidate.
- **One makes the other pointless**: keep the one that removes the cause, with the other waiting on it.
- **Both needed**: order them. If the module change is queued, a move with evidence of its own can still go ahead. Deepen first when that merges, splits or deletes the files to be moved, so that nothing is moved twice. Move first when the deepened module needs its files side by side and the move is worth keeping on its own.
- **Opposite directions**: keep the better evidence, with the other waiting on it.

If the kept candidate is reverted, dropped or refused, judge the one that waited again on its own evidence. If it is committed, drop the one that waited and say why. A candidate that was only ordered second stays open.

A move and a rewrite of the same file are two passes and two commits, each passing the checks alone. A pure move keeps `git log --follow` and review readable.

Compare with the ledger too. Within one run, a file moves at most once, and no candidate undoes an earlier commit. If you want to, the earlier evidence was wrong: put both in the report rather than going back and forth.

## The move record

Every candidate that moves files carries:

- **Evidence**: the signal and its measured value.
- **Benefit**: what a reader or maintainer gains, in terms of locality or leverage.
- **Migration cost**: files moved, imports rewritten, config and docs touched, and recently active unmerged branches that edit these files (`git diff --name-only HEAD...<branch>`).
- **What could break**: every place the old path is written down. Search the whole repo, dotfiles included, for the old path, the old module name and relative paths out of the moved file: imports, path aliases, build, test and lint config, CI filters, Dockerfiles, CODEOWNERS, embedded or included files, templates, dynamic imports, scripts, docs and agent instructions. Search for each parent folder too, and for globs that match the old or the new path; an entry that covers both needs nothing. Then list what the file gets from where it sits: owners, CI jobs, nested config, package visibility, folder-level settings. Losing one of those leaves every check green, so the file keeps the same ones after the move: carry its entry over, delete the stale one, and mind files where the last match wins. Changing who reviews it or which jobs run is a question for the queue.

If the cost outweighs the benefit, the candidate is dropped, however right the target looks.

## Making the move

Use `git mv`. Update every reference in the same commit. Remove the moved files' old build output and rebuild, so that a stale copy can't hide a broken reference. Afterwards search for the old path again: what remains must be deliberate, such as a changelog, an ADR or a re-export kept for outside consumers.
