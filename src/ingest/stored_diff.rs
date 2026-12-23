//! The diff kept of a Page's last change: written once by a Sync, read by `changes`,
//! `verify` and `impact`. Everything about how it looks stays here: the hunks, the 64 KB
//! cut and the marker of an omitted diff. The safety check of a stored diff reads its raw
//! text on purpose, whatever its form.

use std::ops::Range;

use similar::{capture_diff_slices, Algorithm, ChangeTag, TextDiff};

/// Maximum byte size retained for stored unified diffs (64 KB).
pub const MAX_DIFF_BYTES: usize = 64 * 1024;

pub(crate) const DIFF_TRUNCATION_SUFFIX: &str = "\n... [truncated at 64 KB]";

/// What replaces a stored diff that would show content the current policy strips.
pub(crate) const DIFF_OMITTED: &str = "[diff omitted: safety policy tightened]";

/// Generate a line-based unified diff capped at [`MAX_DIFF_BYTES`] on a valid UTF-8 boundary.
pub fn unified_diff(old_md: &str, new_md: &str) -> String {
    if old_md == new_md {
        return String::new();
    }

    let diff = TextDiff::from_lines(old_md, new_md)
        .unified_diff()
        .header("previous", "current")
        .missing_newline_hint(false)
        .to_string();

    if diff.len() <= MAX_DIFF_BYTES {
        return diff;
    }

    let budget = MAX_DIFF_BYTES.saturating_sub(DIFF_TRUNCATION_SUFFIX.len());
    let mut cut = budget.min(diff.len());
    while cut > 0 && !diff.is_char_boundary(cut) {
        cut -= 1;
    }

    let mut truncated = String::with_capacity(cut + DIFF_TRUNCATION_SUFFIX.len());
    truncated.push_str(&diff[..cut]);
    truncated.push_str(DIFF_TRUNCATION_SUFFIX);
    truncated
}

/// How much of the change a stored diff still holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extent {
    Whole,
    /// Cut at [`MAX_DIFF_BYTES`].
    Cut,
    /// Replaced by [`DIFF_OMITTED`]: nothing is left to read.
    Omitted,
}

pub(crate) struct StoredDiff<'a> {
    extent: Extent,
    /// The diff's complete lines: without the cut marker and the line it cut in half.
    lines: &'a str,
    hunks: Vec<Hunk<'a>>,
}

/// A change read against the current content of its Page.
pub(crate) struct Change<'a> {
    /// The lines the change added and removed, in diff order. A line rewritten only
    /// because the content ended there is in neither.
    pub added: Vec<&'a str>,
    pub removed: Vec<&'a str>,
    /// `None` when the diff is cut or does not fit the current content.
    pub previous: Option<Previous>,
}

/// The previous version of a Page and which lines the change touched.
pub(crate) struct Previous {
    pub text: String,
    /// Line indices in `text`.
    pub removed: Vec<usize>,
    /// Line indices in the current content.
    pub added: Vec<usize>,
}

impl<'a> StoredDiff<'a> {
    pub fn parse(diff: &'a str) -> Self {
        let (extent, kept) = if diff == DIFF_OMITTED {
            (Extent::Omitted, "")
        } else if let Some(kept) = diff.strip_suffix(DIFF_TRUNCATION_SUFFIX) {
            (Extent::Cut, kept)
        } else {
            (Extent::Whole, diff)
        };
        // The cap cuts mid-line, and half a line says something the Page never said.
        let lines = match extent {
            Extent::Cut => kept.rsplit_once('\n').map_or("", |(whole, _)| whole),
            _ => kept,
        };
        Self {
            extent,
            lines,
            hunks: hunks(lines),
        }
    }

    pub fn extent(&self) -> Extent {
        self.extent
    }

    /// The change as a whole, with the previous version when all of it can be rebuilt.
    pub fn against(&self, current: &str) -> Change<'a> {
        let hunks: Vec<(usize, Vec<TaggedLine<'a>>)> = self
            .hunks
            .iter()
            .map(|hunk| (hunk.new.start, settle(&hunk.lines)))
            .collect();
        let tagged = |tag: Tag| {
            hunks
                .iter()
                .flat_map(|(_, lines)| lines)
                .filter(|(t, _)| *t == tag)
                .map(|(_, line)| *line)
                .collect()
        };
        let readable = self.lines.is_empty() || !hunks.is_empty();
        let previous = (self.extent == Extent::Whole && readable)
            .then(|| {
                let current: Vec<&str> = current.lines().collect();
                let mut undo = Undo::new(&current);
                hunks
                    .iter()
                    .all(|(start, lines)| undo.hunk(*start, lines))
                    .then(|| undo.finish())
            })
            .flatten();
        Change {
            added: tagged(Tag::Added),
            removed: tagged(Tag::Removed),
            previous,
        }
    }

    /// What the change took away, as texts to search: the previous version, rebuilt from
    /// the hunks that fit `current`, and each run of deleted lines of the others (cut by
    /// the size cap, or the Page was rewritten without a new diff).
    pub fn removed_texts(&self, current: &str) -> Vec<String> {
        let current: Vec<&str> = current.lines().collect();
        let mut undo = Undo::new(&current);
        let mut texts = Vec::new();
        let mut placed = false;
        for hunk in &self.hunks {
            if hunk.is_as_long_as_named() && undo.hunk(hunk.new.start, &hunk.lines) {
                placed = true;
            } else {
                texts.extend(hunk.deleted_runs());
            }
        }
        if placed {
            texts.push(undo.finish().text);
        }
        texts
    }

    /// The `+` and `-` lines as written, less a line the diff repeats only because the
    /// content ends there. Of a cut diff, the complete lines left are read as if it ended there. Unlike
    /// [`Self::against`], a moved line counts as one added and one removed everywhere else.
    pub fn line_counts(&self) -> (u64, u64) {
        let mut hunks: Vec<&str> = self
            .lines
            .lines()
            .skip_while(|line| !line.starts_with("@@"))
            .collect();
        // The block of `-` and `+` lines that ends the diff, led by the line before it.
        let block = hunks
            .iter()
            .rposition(|line| !line.starts_with(['+', '-']))
            .unwrap_or(0);
        let last = hunks.split_off(block);
        let marked =
            |lines: &[&str], mark| lines.iter().filter(|l| l.starts_with(mark)).count() as u64;
        let added = marked(&hunks, '+') + marked(&last, '+');
        let removed = marked(&hunks, '-') + marked(&last, '-');
        // Stored content has no final newline, so lines appended or removed at its end make the
        // diff remove the line that was or becomes last and add it again.
        let texts = |mark| last.iter().filter_map(move |line| line.strip_prefix(mark));
        let again = texts('-')
            .next_back()
            .is_some_and(|old| texts('+').any(|new| new == old))
            || texts('+')
                .next_back()
                .is_some_and(|new| texts('-').any(|old| old == new));
        let again = u64::from(again);
        (added - again, removed - again)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Context,
    Added,
    Removed,
}

type TaggedLine<'a> = (Tag, &'a str);

struct Hunk<'a> {
    /// The lines of the old and the new text the header names, counted from 0.
    old: Range<usize>,
    new: Range<usize>,
    /// As written.
    lines: Vec<TaggedLine<'a>>,
}

impl Hunk<'_> {
    /// Whether it has the lines its header counts; one the size cap cut lacks some.
    fn is_as_long_as_named(&self) -> bool {
        let side = |without: Tag| self.lines.iter().filter(|(tag, _)| *tag != without).count();
        side(Tag::Added) == self.old.len() && side(Tag::Removed) == self.new.len()
    }

    /// The consecutive `-` lines, each run as one text.
    fn deleted_runs(&self) -> impl Iterator<Item = String> + '_ {
        self.lines
            .split(|(tag, _)| *tag != Tag::Removed)
            .filter(|run| !run.is_empty())
            .map(|run| run.iter().map(|(_, line)| format!("{line}\n")).collect())
    }
}

/// The hunks of a unified diff. Everything before the first `@@` is the file header;
/// after it a line's first character is its tag, so `---x` is the removed line `--x`.
fn hunks(diff: &str) -> Vec<Hunk<'_>> {
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            hunks.push(Hunk {
                old: header_range(header, '-'),
                new: header_range(header, '+'),
                lines: Vec::new(),
            });
        } else if let Some(hunk) = hunks.last_mut() {
            match line.split_at_checked(1) {
                Some(("+", text)) => hunk.lines.push((Tag::Added, text)),
                Some(("-", text)) => hunk.lines.push((Tag::Removed, text)),
                Some((" ", text)) => hunk.lines.push((Tag::Context, text)),
                _ => {}
            }
        }
    }
    for hunk in &mut hunks {
        // Context precedes every change but one on the first line, and there the header
        // cannot be taken at its word: `similar` can write a later start. The end it
        // writes is right.
        if !matches!(hunk.lines.first(), Some((Tag::Context, _))) {
            (hunk.old.start, hunk.new.start) = (0, 0);
        }
    }
    hunks
}

/// The zero-based lines a `-a,b +c,d @@` header names on the side marked `mark`. An empty
/// range names line 0 here: with its context, only an empty Page leaves a side nothing.
fn header_range(header: &str, mark: char) -> Range<usize> {
    let range = header
        .split(' ')
        .find_map(|part| part.strip_prefix(mark))
        .and_then(|range| {
            let (start, length) = range.split_once(',').unwrap_or((range, "1"));
            let start = start.parse::<usize>().ok()?.saturating_sub(1);
            Some(start..start.checked_add(length.parse().ok()?)?)
        });
    range.unwrap_or_default()
}

/// Match the two sides of a hunk again, on lines without their newline. Stored content has
/// no final newline, so the diff rewrites a last line that another one now follows. The
/// cost is at most that of the diff the Sync made to store the hunk.
fn settle<'a>(lines: &[TaggedLine<'a>]) -> Vec<TaggedLine<'a>> {
    let side = |without: Tag| -> Vec<&'a str> {
        lines
            .iter()
            .filter(|(tag, _)| *tag != without)
            .map(|(_, line)| *line)
            .collect()
    };
    let (old, new) = (side(Tag::Added), side(Tag::Removed));
    capture_diff_slices(Algorithm::Myers, &old, &new)
        .iter()
        .flat_map(|op| op.iter_slices(&old, &new))
        .flat_map(|(change, slice)| {
            let tag = match change {
                ChangeTag::Equal => Tag::Context,
                ChangeTag::Delete => Tag::Removed,
                ChangeTag::Insert => Tag::Added,
            };
            slice.iter().map(move |&line| (tag, line))
        })
        .collect()
}

/// The previous version of a Page, rebuilt by undoing hunks from the top.
struct Undo<'c, 'a> {
    current: &'c [&'a str],
    /// Lines of `current` already carried over into `old`.
    taken: usize,
    old: Vec<&'a str>,
    removed: Vec<usize>,
    added: Vec<usize>,
}

impl<'c, 'a> Undo<'c, 'a> {
    fn new(current: &'c [&'a str]) -> Self {
        Self {
            current,
            taken: 0,
            old: Vec::new(),
            removed: Vec::new(),
            added: Vec::new(),
        }
    }

    /// Undo the hunk whose new side starts at line `start`. `false`, with nothing changed,
    /// when a context or added line is not the current one.
    fn hunk(&mut self, start: usize, lines: &[TaggedLine<'a>]) -> bool {
        let new_side = lines.iter().filter(|(tag, _)| *tag != Tag::Removed);
        let fits = start >= self.taken
            && self.current.get(start..).is_some_and(|rest| {
                let mut rest = rest.iter();
                new_side.clone().all(|(_, line)| rest.next() == Some(line))
            });
        if !fits {
            return false;
        }
        self.old.extend_from_slice(&self.current[self.taken..start]);
        self.taken = start;
        for &(tag, line) in lines {
            match tag {
                Tag::Removed => self.removed.push(self.old.len()),
                Tag::Added => self.added.push(self.taken),
                Tag::Context => {}
            }
            if tag != Tag::Added {
                self.old.push(line);
            }
            if tag != Tag::Removed {
                self.taken += 1;
            }
        }
        true
    }

    /// With the rest of the current content, which no hunk changed.
    fn finish(mut self) -> Previous {
        self.old.extend_from_slice(&self.current[self.taken..]);
        Previous {
            text: self.old.join("\n"),
            removed: self.removed,
            added: self.added,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unified_diff_capped_at_64kb() {
        assert_eq!(unified_diff("same\nline\n", "same\nline\n"), "");

        let small_diff = unified_diff("alpha\nbeta\n", "alpha\ngamma\n");
        assert!(small_diff.contains("--- previous"));
        assert!(small_diff.contains("+++ current"));
        assert!(small_diff.contains("-beta"));
        assert!(small_diff.contains("+gamma"));

        // Large ASCII + multi-byte UTF-8 diff exceeding 64 KB.
        let mut old_large = String::new();
        let mut new_large = String::new();
        for i in 0..2500 {
            old_large.push_str(&format!("line {i:04} — 日本語テキスト🦀 old value\n"));
            new_large.push_str(&format!("line {i:04} — 日本語テキスト🦀 new value\n"));
        }

        let capped = unified_diff(&old_large, &new_large);
        assert!(!capped.is_empty());
        assert!(
            capped.len() <= MAX_DIFF_BYTES,
            "diff byte length {} exceeded MAX_DIFF_BYTES {}",
            capped.len(),
            MAX_DIFF_BYTES
        );
        assert!(capped.contains("truncated"));
        assert!(std::str::from_utf8(capped.as_bytes()).is_ok());
    }

    #[test]
    fn a_line_repeated_only_to_end_the_content_is_not_a_change() {
        // Old content, new content, lines added and removed. Stored content has no final
        // newline.
        for (old, new, counts) in [
            ("a\nlast", "a\nlast\nmore", (1, 0)),
            ("a\nlast\nmore", "a\nlast", (0, 1)),
            ("a\nx", "a\ny", (1, 1)),
            ("a\nb\nlast", "a\nc\nlast\nmore", (2, 1)),
            ("a\nx", "a\nx\nx", (1, 0)),
            // A moved line is one removed and one added, at the end too.
            ("m\na\nb\nc\nd\ne", "a\nm\nb\nc\nd\ne", (1, 1)),
            ("a\nb", "b\na", (1, 1)),
        ] {
            let diff = unified_diff(old, new);
            assert_eq!(
                StoredDiff::parse(&diff).line_counts(),
                counts,
                "{old:?} {new:?}: {diff}"
            );
        }
        // Equal lines away from the end of the diff are two changes.
        assert_eq!(
            StoredDiff::parse("@@ -1 +1 @@\n-m\n+z\n+m\n c\n").line_counts(),
            (2, 1)
        );
    }

    #[test]
    fn a_cut_diff_does_not_count_the_repeated_line() {
        let appended: String = (0..20_000).map(|i| format!("\nline {i}")).collect();
        let diff = unified_diff("a\nlast", &format!("a\nlast{appended}"));
        assert!(diff.ends_with(DIFF_TRUNCATION_SUFFIX));
        let (added, removed) = StoredDiff::parse(&diff).line_counts();
        assert!(added > 1000 && removed == 0, "{added} {removed}");
    }

    #[test]
    fn the_line_a_cut_diff_ends_in_is_not_counted() {
        let new: Vec<String> = (0..9000).map(|i| format!("line {i}")).collect();
        let new = new.join("\n");
        let diff = unified_diff("x", &new);
        let kept = diff.strip_suffix(DIFF_TRUNCATION_SUFFIX).expect("cut");
        let (whole, _half) = kept.rsplit_once('\n').expect("lines");
        let whole_lines = whole.matches("\n+line").count();
        let diff = StoredDiff::parse(&diff);
        assert_eq!(diff.extent(), Extent::Cut);
        assert_eq!(diff.line_counts(), (whole_lines as u64, 1));
        // As `changes` counts it.
        assert_eq!(diff.against(&new).added.len(), whole_lines);
    }

    #[test]
    fn hunks_out_of_order_are_not_applied_twice() {
        let diff = "@@ -2,2 +2 @@\n two\n-gone\n@@ -1,2 +1 @@\n one\n-old\n";
        assert_eq!(
            StoredDiff::parse(diff).removed_texts("one\ntwo"),
            ["old\n", "one\ntwo\ngone"]
        );
    }

    #[test]
    fn a_previous_version_is_rebuilt_exactly() {
        const LINES: [&str; 6] = ["a", "b", "c", "", "- a", "@@ -1 +1 @@"];
        let mut roll = dice(5);
        let mut changed = 0;
        for _ in 0..5_000 {
            let old: Vec<&str> = (0..roll(16)).map(|_| LINES[roll(6)]).collect();
            // A few edits, so that hunks with context and far apart are common too.
            let mut new = old.clone();
            for _ in 0..=roll(3) {
                let at = roll(new.len() + 1);
                match roll(3) {
                    0 => new.insert(at, LINES[roll(6)]),
                    1 if at < new.len() => drop(new.remove(at)),
                    _ => new.truncate(at.max(new.len() / 2)),
                }
            }
            // Stored content has no final newline.
            let (old, new) = (old.join("\n"), new.join("\n"));
            let (old, new) = (old.trim(), new.trim());
            if old == new {
                continue;
            }
            changed += 1;
            let diff = unified_diff(old, new);
            assert_eq!(
                StoredDiff::parse(&diff).removed_texts(new),
                [old],
                "{old:?} -> {new:?}\n{diff}"
            );
        }
        assert!(changed > 3_000, "{changed}");
    }

    /// A linear congruential generator: `roll(n)` is below `n`.
    fn dice(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |below| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        }
    }
}
