# verify-quotes: blocked, open findings

Status: **blocked** after 5 passes (17, 9, 11, 11 and 12 findings). The checks gate passed on c36ec80, the commit this list is about. The fifth critique found every item below by running the built binary, unless marked otherwise. None is fixed.

## Why it stopped

Each pass fixed its findings, and the next critic found new ones of the same kind: how text inside HTML blocks and tags is read. Findings 2 to 10 are all in that part. The last two passes replaced lists of cases by general rules, and new cases still appeared.

## Findings of pass 5

Important
1. `src/verify/mod.rs:501-508` (`trim_front`), with `Wanted::of` at 386. An elision directly before a number is read as a decimal point: `"…5 seconds to start up"` is `missing` on a Page with `5 seconds` and `verified` on one with `.5 seconds`; `"The port is ...4317 for all users"` is `missing`. No test covers an elision followed by a digit.
2. `src/verify/text.rs:93-124` (`walk_html`) and `emit` (about 149-172). Code inside an HTML block loses its tag-shaped text. With the Page text inside `<Note>`: ``Run `rm <path>` now please ok`` makes `"Run rm now please ok"` `verified` (false), and ``Use `Vec<String>` for **all** names`` makes the exact quote `missing`; the same for `<!-- x -->` and `a<br>b` in code. The answer side has the same problem.
3. `src/verify/text.rs:119-122`. The placeholder left for a tag stops emphasis next to it from being parsed: `<p>_The port is always fixed_</p>` and `<td>**The default port is:**</td><td>4317</td>` make true quotes `missing`.

Nit
4. `src/verify/text.rs:43, 149-157`. A real character at U+F0000 or above (Nerd Fonts icons) in an HTML block is taken for a placeholder.
5. `src/verify/text.rs:118-122`. Text is lost after about 131,000 cuts in one HTML block, and the comment there states another limit.
6. `src/verify/text.rs:110-116`. A self-closing `<Script … />` or `<Code />` never closes, so the Markdown after it in the block is not read.
7. `src/verify/text.rs` (`tag_at`, used by `walk_html`). An autolink in an HTML block (`<https://example.com/a>`) is taken for a tag, so a quote with the URL is `missing`.
8. `src/verify/text.rs:484-500` (`without_attribution`). An attribution inside an inline tag (`<cite>— Jane</cite>`) is not recognised, so the quote is `missing`.
9. `src/verify/text.rs:66`. An unclosed `<!--` leaves placeholders glued to words (cause found by reading the code).
10. `src/verify/text.rs` (`scan`). A processing instruction ends at the first `>`, not at `?>`: `<?php echo $a->b; ?>` leaves `b; ?>` as prose.
11. (spec) `src/verify/mod.rs:386`, rule 3. `[...]` inside a word is always an elision, so the verbatim quote `Then a[...].copy() returns a new array.` is `missing`.
12. `README.md:323`. A semicolon is followed by a capital, and "set aside" is wrong for dashes: a dash is a word that must match, except at a quote's ends.

## View

All twelve look right. 1, 11 and 12 are small and separate. 2 to 10 come from one choice: reading Markdown inside HTML blocks a second time. The way out is a smaller promise, which is a product decision:

- Recommended: stop reading HTML blocks as Markdown. Remove their tags, keep the rest literally, and document that quotes from such blocks (common in MDX pages and in README files with HTML) may be reported `missing`. This removes the code behind 2 to 7 and 9; 8 and 10 stay as small fixes. The error left is mostly in the safe direction: a true quote reported `missing`, not a false one `verified`.
- Alternative: keep the promise and use a real HTML parser for these blocks. More code, and probably a new dependency.
