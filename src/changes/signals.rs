//! Breaking signals: what a Page's stored diff and current content say about a change.
//! A rule of thumb, so the word everywhere is "likely".

use std::collections::{BTreeSet, HashSet};

use pulldown_cmark::{Event, Parser, Tag as MdTag, TagEnd};
use serde::Serialize;

use crate::ingest::normalize::{
    append_heading_text, split_yaml_frontmatter, DIFF_TRUNCATION_SUFFIX,
};

pub(crate) const DEPRECATION_PHRASES: [&str; 14] = [
    "deprecated",
    "deprecation",
    "no longer supported",
    "no longer available",
    "breaking change",
    "breaking changes",
    "end of life",
    "end-of-life",
    "has been removed",
    "have been removed",
    "was removed",
    "were removed",
    "will be removed",
    "sunset",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    RemovedCode,
    RemovedHeading,
    Deprecation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Signal {
    pub kind: SignalKind,
    pub total: usize,
    pub evidence: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Analysis {
    pub lines_added: usize,
    pub lines_removed: usize,
    pub diff_truncated: bool,
    pub signals: Vec<Signal>,
}

/// Evidence items kept per signal, and characters kept per item.
const MAX_EVIDENCE: usize = 10;
const MAX_EVIDENCE_CHARS: usize = 120;

/// Read one stored diff against the current content of its Page.
pub(crate) fn analyze(diff: &str, current: &str) -> Analysis {
    let (body, diff_truncated) = complete_lines(diff);
    let current_lines: Vec<&str> = current.lines().collect();
    let fences_before = fence_states(&current_lines);

    let mut analysis = Analysis {
        diff_truncated,
        ..Analysis::default()
    };
    let mut removed_names = BTreeSet::new();
    let mut removed_headings = Vec::new();
    let mut removed_lines = Vec::new();
    let mut added_lines = Vec::new();

    for hunk in hunks(body) {
        // The old side of a hunk is its context and removed lines. Fence state is only
        // judged when one of them is a fence line; where the hunk starts is then read
        // from the current content, whose text before the hunk is the same.
        let shows_fence = hunk
            .lines
            .iter()
            .any(|(tag, line)| *tag != Tag::Added && is_fence_line(line));
        let start = fences_before.get(hunk.new_start).copied().flatten();
        let mut fence = start.filter(|_| shows_fence);
        // A `#` comment deep in a code block is no heading, though no fence line shows it.
        let hidden_in_code = !shows_fence && start.is_some();
        for (tag, line) in hunk.lines {
            match tag {
                Tag::Added => {
                    analysis.lines_added += 1;
                    added_lines.push(line);
                }
                Tag::Context => {
                    step_fence(&mut fence, line);
                }
                Tag::Removed => {
                    analysis.lines_removed += 1;
                    removed_lines.push(line);
                    if step_fence(&mut fence, line) {
                        continue;
                    }
                    if shows_fence && fence.is_some() {
                        collect_names(line, false, &mut removed_names);
                    } else {
                        for span in code_spans(line) {
                            collect_names(span, true, &mut removed_names);
                        }
                        if !hidden_in_code {
                            removed_headings.extend(atx_heading(line));
                        }
                    }
                }
            }
        }
    }

    let present = PresentNames::of(current);
    let code: BTreeSet<String> = removed_names
        .into_iter()
        .filter(|name| !present.contains(name))
        .collect();

    let current_headings: HashSet<String> = heading_texts(current)
        .iter()
        .map(|h| heading_key(h))
        .collect();
    let headings: BTreeSet<String> = removed_headings
        .into_iter()
        .filter(|h| !current_headings.contains(&heading_key(h)))
        .collect();

    let old_phrases: HashSet<&str> = removed_lines.iter().flat_map(|l| phrases_in(l)).collect();
    let deprecations: BTreeSet<String> = added_lines
        .iter()
        .filter(|line| phrases_in(line).any(|p| !old_phrases.contains(p)))
        .map(|line| line.trim().to_string())
        .collect();

    analysis.signals = [
        (SignalKind::RemovedCode, code),
        (SignalKind::RemovedHeading, headings),
        (SignalKind::Deprecation, deprecations),
    ]
    .into_iter()
    .filter_map(|(kind, found)| signal(kind, found))
    .collect();
    analysis
}

fn signal(kind: SignalKind, found: BTreeSet<String>) -> Option<Signal> {
    let cut: BTreeSet<String> = found
        .iter()
        .map(|item| item.chars().take(MAX_EVIDENCE_CHARS).collect())
        .collect();
    (!cut.is_empty()).then(|| Signal {
        kind,
        total: cut.len(),
        evidence: cut.into_iter().take(MAX_EVIDENCE).collect(),
    })
}

/// The diff without the 64 KB marker and the line it cut in half: half an identifier
/// would look like a removed one.
fn complete_lines(diff: &str) -> (&str, bool) {
    match diff.strip_suffix(DIFF_TRUNCATION_SUFFIX) {
        Some(cut) => {
            let end = cut.rfind('\n').map_or(0, |newline| newline + 1);
            (&cut[..end], true)
        }
        None => (diff, false),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Context,
    Added,
    Removed,
}

struct Hunk<'a> {
    /// Index in the current content of the hunk's first new-side line.
    new_start: usize,
    lines: Vec<(Tag, &'a str)>,
}

/// The hunks of a unified diff. Everything before the first `@@` is the file header;
/// after it a line's first character is its tag, so `---x` is the removed line `--x`.
fn hunks(diff: &str) -> Vec<Hunk<'_>> {
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            hunks.push(Hunk {
                new_start: new_start(header),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            continue;
        };
        let tag = match line.chars().next() {
            Some('+') => Tag::Added,
            Some('-') => Tag::Removed,
            Some(' ') => Tag::Context,
            _ => continue,
        };
        hunk.lines.push((tag, &line[1..]));
    }
    hunks
}

/// The zero-based new-side line of a `-a,b +c,d @@` header. An empty range names the
/// line before it, so its index needs no adjustment.
fn new_start(header: &str) -> usize {
    let Some(range) = header.split(' ').find_map(|part| part.strip_prefix('+')) else {
        return 0;
    };
    let (start, len) = range.split_once(',').unwrap_or((range, "1"));
    let start: usize = start.parse().unwrap_or(0);
    if len == "0" {
        start
    } else {
        start.saturating_sub(1)
    }
}

/// An open code fence: its character and length.
type Fence = Option<(char, usize)>;

/// The fence character, run length and rest of a line that starts with ``` or ~~~.
fn fence_marker(line: &str) -> Option<(char, usize, &str)> {
    let line = line.trim_start();
    let ch = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = line.chars().take_while(|c| *c == ch).count();
    let rest = &line[len..];
    // ```` ```x``` ```` on one line is a code span, not a fence.
    (len >= 3 && !(ch == '`' && rest.contains('`'))).then_some((ch, len, rest))
}

fn is_fence_line(line: &str) -> bool {
    fence_marker(line).is_some()
}

/// Apply one line to the fence state; true when the line opened or closed a fence.
fn step_fence(open: &mut Fence, line: &str) -> bool {
    let Some((ch, len, rest)) = fence_marker(line) else {
        return false;
    };
    match *open {
        None => *open = Some((ch, len)),
        Some((open_ch, open_len)) if ch == open_ch && len >= open_len && rest.trim().is_empty() => {
            *open = None;
        }
        Some(_) => return false,
    }
    true
}

/// The fence state before each line, and after the last one.
fn fence_states(lines: &[&str]) -> Vec<Fence> {
    let mut open = None;
    let mut states = vec![open];
    for line in lines {
        step_fence(&mut open, line);
        states.push(open);
    }
    states
}

/// The contents of the inline code spans of one line.
fn code_spans(line: &str) -> Vec<&str> {
    let mut runs = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch != '`' {
            continue;
        }
        let mut len = 1;
        while chars.next_if(|(_, c)| *c == '`').is_some() {
            len += 1;
        }
        runs.push((start, len));
    }

    let mut spans = Vec::new();
    let mut next = 0;
    while let Some(&(start, len)) = runs.get(next) {
        next += 1;
        if let Some(close) = runs[next..].iter().position(|(_, l)| *l == len) {
            spans.push(&line[start + len..runs[next + close].0]);
            next += close + 1;
        }
    }
    spans
}

fn is_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '$')
}

/// Each name in `text` with the text after it, sentence punctuation trimmed off.
fn names(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let start = rest.find(is_name_char)?;
        let from = &rest[start..];
        let end = from.find(|c| !is_name_char(c)).unwrap_or(from.len());
        let (run, after) = from.split_at(end);
        rest = after;
        let name = run.trim_end_matches(['.', ':', '-', '/']);
        if !name.is_empty() {
            return Some((name, after));
        }
    })
}

/// Add the candidates of a code span or a fenced code line to `found`.
fn collect_names(code: &str, whole_span: bool, found: &mut BTreeSet<String>) {
    for (name, after) in names(code) {
        if name.chars().count() < 3 || !name.chars().any(char::is_alphabetic) {
            continue;
        }
        let identifier_like = name.contains(['_', '-', '.', ':', '/', '$'])
            || name.chars().any(|c| c.is_numeric())
            || name.chars().skip(1).any(char::is_uppercase)
            || after.starts_with('(');
        let is_span = whole_span && {
            let span = code.trim();
            span.strip_suffix("()").unwrap_or(span) == name
        };
        if identifier_like || is_span {
            found.insert(name.to_string());
        }
    }
}

/// The names the current content still has.
struct PresentNames {
    /// Runs of letters, digits and `_`.
    words: HashSet<String>,
    /// Whole names, joiners included.
    compounds: HashSet<String>,
}

impl PresentNames {
    fn of(content: &str) -> Self {
        // HTML conversion escapes `_` and friends in prose.
        let content = content.replace('\\', "");
        Self {
            words: content
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .flat_map(|word| [word, word.trim_matches('_')])
                .map(str::to_string)
                .collect(),
            compounds: names(&content).map(|(name, _)| name.to_string()).collect(),
        }
    }

    fn contains(&self, name: &str) -> bool {
        if name.contains(['-', '.', ':', '/', '$']) {
            self.compounds.contains(name)
        } else {
            self.words.contains(name)
        }
    }
}

/// The text of an ATX heading line, Markdown stripped.
fn atx_heading(line: &str) -> Option<String> {
    let line = line.trim_start();
    let level = line.chars().take_while(|c| *c == '#').count();
    let rest = &line[level..];
    if !(1..=6).contains(&level) || !rest.starts_with([' ', '\t']) {
        return None;
    }
    heading_texts(line).into_iter().next()
}

/// The text of every heading in a Markdown document.
fn heading_texts(md: &str) -> Vec<String> {
    let body = split_yaml_frontmatter(md).map_or(md, |fm| &md[fm.body_start..]);
    let mut headings = Vec::new();
    let mut current: Option<String> = None;
    for event in Parser::new(body) {
        match &event {
            Event::Start(MdTag::Heading { .. }) => current = Some(String::new()),
            Event::End(TagEnd::Heading(_)) => {
                if let Some(text) = current.take().filter(|t| !t.trim().is_empty()) {
                    headings.push(text.trim().to_string());
                }
            }
            _ => {
                if let Some(buf) = current.as_mut() {
                    append_heading_text(buf, &event);
                }
            }
        }
    }
    headings
}

/// What two headings must share to be the same one.
fn heading_key(text: &str) -> String {
    text.split_whitespace().collect::<String>().to_lowercase()
}

/// The deprecation phrases a line holds as whole words.
fn phrases_in(line: &str) -> impl Iterator<Item = &'static str> {
    let line = line.to_lowercase();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    DEPRECATION_PHRASES.into_iter().filter(move |phrase| {
        line.match_indices(phrase).any(|(at, _)| {
            !line[..at].ends_with(word) && !line[at + phrase.len()..].starts_with(word)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::normalize::{unified_diff, MAX_DIFF_BYTES};

    fn analyze(old: &str, new: &str) -> Analysis {
        super::analyze(&unified_diff(old, new), new)
    }

    fn evidence(analysis: &Analysis, kind: SignalKind) -> Vec<String> {
        analysis
            .signals
            .iter()
            .find(|s| s.kind == kind)
            .map(|s| s.evidence.clone())
            .unwrap_or_default()
    }

    fn code(old: &str, new: &str) -> Vec<String> {
        evidence(&analyze(old, new), SignalKind::RemovedCode)
    }

    fn headings(old: &str, new: &str) -> Vec<String> {
        evidence(&analyze(old, new), SignalKind::RemovedHeading)
    }

    fn deprecations(old: &str, new: &str) -> Vec<String> {
        evidence(&analyze(old, new), SignalKind::Deprecation)
    }

    #[test]
    fn a_dropped_flag_is_removed_code_unless_the_page_still_names_it() {
        let old = "Run it:\n\nUse `--full-refresh` to rebuild.\n";
        assert_eq!(code(old, "Run it:\n\nRebuild.\n"), ["--full-refresh"]);
        let still = "Run it:\n\nRebuild.\n\nThe --full-refresh flag is rare.\n";
        assert_eq!(code(old, still), Vec::<String>::new());
    }

    #[test]
    fn a_plain_name_is_still_there_inside_a_dotted_or_escaped_use() {
        let old = "Set `max_pages`.\n";
        assert_eq!(
            code(old, "Set config.max_pages now.\n"),
            Vec::<String>::new()
        );
        assert_eq!(code(old, "Set max\\_pages now.\n"), Vec::<String>::new());
        assert_eq!(code(old, "Set max_pages_total now.\n"), ["max_pages"]);
    }

    #[test]
    fn a_compound_name_must_appear_whole() {
        let old = "Call `client.sync_all()`.\n";
        assert_eq!(code(old, "Call sync_all on client.\n"), ["client.sync_all"]);
        assert_eq!(code(old, "Call client.sync_all.\n"), Vec::<String>::new());
    }

    #[test]
    fn only_identifier_like_names_of_three_characters_with_a_letter_count() {
        let old = "Words the and Also: plain words, -y 123 1.2.3 a_\n\n`ab` `42` `...`\n";
        assert_eq!(code(old, "Nothing.\n"), Vec::<String>::new());
        let old = "```sh\nrun the plain words with maxPages utf8 load( $HOME a/b k:v x-y\n```\n";
        assert_eq!(
            code(old, "Nothing.\n"),
            ["$HOME", "a/b", "k:v", "load", "maxPages", "utf8", "x-y"]
        );
        // A whole code span counts even when it looks like a plain word.
        assert_eq!(code("Use `verbose`.\n", "Use it.\n"), ["verbose"]);
        assert_eq!(
            code("Use `be verbose`.\n", "Use it.\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn prose_outside_code_is_not_a_candidate() {
        assert_eq!(
            code("A read-only max_pages note.\n", "A note.\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_line_inside_a_visible_fence_is_code_and_one_without_a_fence_is_not() {
        let old = "```bash\ncitadel sync --prune\n```\n";
        assert_eq!(code(old, "```bash\ncitadel sync\n```\n"), ["--prune"]);
        // Only the closing fence is in the hunk.
        let old = "```\none\ntwo\nthree\nfour\nold_name\n```\n";
        let new = "```\none\ntwo\nthree\nfour\n```\n";
        assert_eq!(code(old, new), ["old_name"]);
        // Only the closing fence is in the hunk, then prose: the prose is not code.
        let old = "```\nx\n```\nsee old_name here\n";
        assert_eq!(code(old, "```\nx\n```\nsee here\n"), Vec::<String>::new());
        // No fence line in the hunk: only code spans count.
        let old = "```\n1\n2\n3\n4\nold_name\n5\n6\n7\n8\n```\n";
        let new = "```\n1\n2\n3\n4\n5\n6\n7\n8\n```\n";
        assert_eq!(code(old, new), Vec::<String>::new());
    }

    #[test]
    fn a_removed_heading_is_one_the_current_page_no_longer_has() {
        let old = "# Guide\n\n## The `sync` **command** ##\n\nText.\n";
        assert_eq!(headings(old, "# Guide\n\nText.\n"), ["The sync command"]);
        // Level, case, spacing and Markdown do not make it another heading.
        let moved = "# Guide\n\nText.\n\n### the  Sync command\n";
        assert_eq!(headings(old, moved), Vec::<String>::new());
    }

    #[test]
    fn a_comment_in_a_removed_code_line_is_not_a_heading() {
        let old = "```sh\n# install deps\nmake\n```\n";
        assert_eq!(headings(old, "```sh\nmake\n```\n"), Vec::<String>::new());
    }

    #[test]
    fn a_comment_deep_inside_a_code_block_is_not_a_heading() {
        let old = "```sh\n1\n2\n3\n4\n# install deps\n5\n6\n7\n8\n```\n";
        let new = "```sh\n1\n2\n3\n4\n5\n6\n7\n8\n```\n";
        assert_eq!(headings(old, new), Vec::<String>::new());
    }

    #[test]
    fn an_added_line_that_says_so_is_a_deprecation() {
        for phrase in DEPRECATION_PHRASES {
            let new = format!("Note.\nThis is {}.\n", phrase.to_uppercase());
            assert_eq!(deprecations("Note.\n", &new).len(), 1, "{phrase}");
        }
        for line in [
            "The deprecated_field name.",
            "Undeprecated now.",
            "The sunsets.",
        ] {
            assert_eq!(
                deprecations("Note.\n", &format!("{line}\n")),
                Vec::<String>::new(),
                "{line}"
            );
        }
    }

    #[test]
    fn a_phrase_that_was_already_in_a_removed_line_is_not_news() {
        let old = "`old` is deprecated.\n";
        assert_eq!(
            deprecations(old, "`new` is Deprecated.\n"),
            Vec::<String>::new()
        );
        assert_eq!(deprecations(old, "It was removed.\n"), ["It was removed."]);
    }

    #[test]
    fn lines_that_look_like_diff_headers_are_content() {
        let old = "```sh\n--full-refresh\n```\n";
        let new = "```sh\n++deprecated\n```\n";
        let out = analyze(old, new);
        assert_eq!(evidence(&out, SignalKind::RemovedCode), ["--full-refresh"]);
        assert_eq!(evidence(&out, SignalKind::Deprecation), ["++deprecated"]);
        assert_eq!((out.lines_added, out.lines_removed), (1, 1));
    }

    #[test]
    fn evidence_is_sorted_unique_cut_and_counted() {
        let names: Vec<String> = (0..12).rev().map(|i| format!("`name_{i:02}`")).collect();
        let old = format!("{}\n{}\n", names.join(" "), names[0]);
        let out = analyze(&old, "Gone.\n");
        let signal = &out.signals[0];
        assert_eq!(signal.total, 12);
        assert_eq!(signal.evidence.len(), 10);
        assert_eq!(signal.evidence[0], "name_00");
        assert_eq!(signal.evidence[9], "name_09");

        let long = format!("{} is deprecated\n", "é".repeat(200));
        let cut = deprecations("x\n", &long);
        assert_eq!(cut[0].chars().count(), 120);
    }

    #[test]
    fn a_cut_diff_is_marked_and_its_partial_line_is_dropped() {
        let line = "Use `--full-refresh-mode` here.\n";
        let old = line.repeat(MAX_DIFF_BYTES / line.len() + 100);
        let new = "Use `--full-refresh-mode` here, friend.\n";
        let diff = unified_diff(&old, new);
        let out = super::analyze(&diff, new);
        assert!(out.diff_truncated);
        assert_eq!(
            evidence(&out, SignalKind::RemovedCode),
            Vec::<String>::new()
        );
        assert!(!analyze("a\n", "b\n").diff_truncated);
    }
}
