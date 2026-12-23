# Decide and Challenge

The original skill grills the user through a candidate's design tree. Here you walk the same tree and answer it yourself.

## 1. Decide

Write a **decision brief** in the ledger:

- **Candidate**: files, evidence, what hurts, what changes.
- **Dependency category** (module changes only): in-process, local-substitutable, ports & adapters or mock, from the "codebase-design" skill's DEEPENING.md.
- **Decisions**: for each open design question, the options, your answer and the reason. Always cover the constraints, the names and where files live. For a module change, also cover the shape of the deepened module, what sits behind the seam, and which tests survive.
- **Verification**: the checks that would go red if this were wrong.
- **What could break**, and for a move the full move record from [two-levels.md](two-levels.md).

Facts come from the code: look them up. When a question has no clear winner, take the option that is smaller and easier to undo. When the shape of a new interface is the hard part and many callers depend on it, use the design-it-twice pattern of "codebase-design" and choose between the results yourself.

## 2. Challenge

Spawn the `six-hats` agent (read-only: paste in anything it would need a shell for, such as history counts). Prompt:

> Decision: should we make this change as designed? Act as devil's advocate.
> Brief: <the decision brief, with file and line for every claim, so that it can be checked>. Read: <file paths, ADRs, agent instructions>.
> Look for: evidence that does not hold up, a caller or path the brief missed, a simpler change with the same benefit, a repo or framework convention it breaks, and anything in it that is hard to undo or that the listed checks would not catch.
> Keep the hats to a line each, 500 words in all. End with findings rated blocker, major or minor, each with the file or fact it rests on. "None" is a valid answer.

If there is no `six-hats` agent, give the same prompt to a fresh read-only sub-agent, asking it to go through facts, feelings, risks, benefits, alternatives and next steps in turn. Note it in the report.

Check each blocker and major finding against the code, then either change the brief or reject the finding with a concrete reason. Answer the agent's open questions yourself unless they trip the gate. If the design changed beyond what the agent itself proposed, challenge it once more. If a blocker still stands after that, mark the candidate `dropped`, or queue it when only the user can settle it.

## 3. Keep the domain model current

- **Naming a module or folder after a concept the glossary lacks?** Call the Skill tool with "domain-modeling" and add the term to the project's glossary in the same commit. If the repo has no glossary, suggest the term in the report instead of creating one.
- **An existing term turns out fuzzy or wrong?** Suggest the new wording in the report. What a domain word means is the user's to say, and no check catches a wrong definition.
- **Dropped a candidate for a reason a later run would need?** Suggest an ADR in the report, so that future reviews don't suggest it again. Skip reasons that are temporary or self-evident.

## Tests: replace, don't layer

New tests go at the deepened module's interface. An old test on a module that no longer exists may go only when you can name the new test that covers the same behaviour; list the pairs in the ledger. Until then it stays.
