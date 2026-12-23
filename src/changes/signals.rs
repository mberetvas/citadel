//! Breaking signals: what a Page's last change says, comparing its previous version,
//! rebuilt from the stored diff, with its current content. A rule of thumb, so the word
//! everywhere is "likely".

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag as MdTag, TagEnd};
use serde::Serialize;

use crate::ingest::normalize::{
    append_heading_text, split_yaml_frontmatter, DIFF_TRUNCATION_SUFFIX,
};
use crate::ingest::persist::DIFF_OMITTED;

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

/// What the signals were read from; anything but `Complete` can hide some.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffState {
    #[default]
    Complete,
    /// Cut at 64 KB.
    Truncated,
    /// Replaced when a tighter safety policy changed the content.
    Omitted,
    /// It does not fit the current content.
    Unmatched,
}

#[derive(Debug, Default)]
pub(crate) struct Analysis {
    pub lines_added: usize,
    pub lines_removed: usize,
    pub diff: DiffState,
    pub signals: Vec<Signal>,
}

/// Evidence items kept per signal, and characters kept per item.
const MAX_EVIDENCE: usize = 10;
const MAX_EVIDENCE_CHARS: usize = 120;

/// Read one stored diff against the current content of its Page.
pub(crate) fn analyze(diff: &str, current: &str) -> Analysis {
    if diff == DIFF_OMITTED {
        return Analysis {
            diff: DiffState::Omitted,
            ..Analysis::default()
        };
    }
    let (body, truncated) = complete_lines(diff);
    let hunks = hunks(body);
    let lines: Vec<&str> = current.split_terminator('\n').collect();
    let versions = (!truncated && (diff.is_empty() || !hunks.is_empty()))
        .then(|| Versions::rebuild(&lines, &hunks))
        .flatten();

    let tagged = |tag: Tag| {
        hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(move |(t, _)| *t == tag)
            .map(|(_, line)| *line)
    };
    let new = Document::parse(current);
    let mut old_names = BTreeSet::new();
    let mut old_headings = Vec::new();
    let mut removed_plain = Vec::new();
    // Each added line as stored, and as plain text.
    let mut added = Vec::new();
    let state = match versions {
        Some(versions) => {
            let old = Document::parse(&versions.old);
            removed_plain.extend(versions.removed.iter().map(|&i| old.plain_line(i)));
            added.extend(
                versions
                    .added
                    .iter()
                    .map(|&i| (lines[i], new.plain_line(i))),
            );
            old_names = old.names;
            old_headings = old.headings;
            DiffState::Complete
        }
        None => {
            for line in tagged(Tag::Removed) {
                for span in code_spans(line) {
                    collect_names(span, true, &mut old_names);
                }
                old_headings.extend(atx_heading(line));
                removed_plain.push(plain_alone(line));
            }
            added.extend(tagged(Tag::Added).map(|line| (line, plain_alone(line))));
            if truncated {
                DiffState::Truncated
            } else {
                DiffState::Unmatched
            }
        }
    };

    let code = unnamed(old_names, &new.naming_text(current));

    let current_headings: HashSet<String> = new.headings.iter().map(|h| heading_key(h)).collect();
    let headings: BTreeSet<String> = old_headings
        .into_iter()
        .filter(|h| !current_headings.contains(&heading_key(h)))
        .collect();

    let old_phrases: HashSet<&str> = removed_plain.iter().flat_map(|l| phrases_in(l)).collect();
    let deprecations: BTreeSet<String> = added
        .iter()
        .filter(|(_, plain)| phrases_in(plain).any(|p| !old_phrases.contains(p)))
        .map(|(line, _)| line.trim().to_string())
        .collect();

    Analysis {
        lines_added: tagged(Tag::Added).count(),
        lines_removed: tagged(Tag::Removed).count(),
        diff: state,
        signals: [
            (SignalKind::RemovedCode, code),
            (SignalKind::RemovedHeading, headings),
            (SignalKind::Deprecation, deprecations),
        ]
        .into_iter()
        .filter_map(|(kind, found)| signal(kind, found))
        .collect(),
    }
}

fn signal(kind: SignalKind, found: BTreeSet<String>) -> Option<Signal> {
    let total = found.len();
    // Cutting sorted strings keeps them sorted, so equal cuts are neighbours.
    let mut evidence: Vec<String> = found
        .iter()
        .map(|item| item.chars().take(MAX_EVIDENCE_CHARS).collect())
        .collect();
    evidence.dedup();
    evidence.truncate(MAX_EVIDENCE);
    (total > 0).then_some(Signal {
        kind,
        total,
        evidence,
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
    for line in diff.split_terminator('\n') {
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

/// The previous version of a Page and which lines the change touched.
struct Versions {
    old: String,
    /// Line indices in `old`.
    removed: Vec<usize>,
    /// Line indices in the current content.
    added: Vec<usize>,
}

impl Versions {
    /// Apply `hunks` in reverse to the current lines; `None` when a context or added
    /// line is not the current one.
    fn rebuild(current: &[&str], hunks: &[Hunk<'_>]) -> Option<Self> {
        let mut old: Vec<&str> = Vec::new();
        let mut removed = Vec::new();
        let mut added = Vec::new();
        let mut at = 0;
        for hunk in hunks {
            old.extend_from_slice(current.get(at..hunk.new_start)?);
            at = hunk.new_start;
            for &(tag, line) in &hunk.lines {
                if tag == Tag::Removed {
                    removed.push(old.len());
                    old.push(line);
                    continue;
                }
                if current.get(at) != Some(&line) {
                    return None;
                }
                if tag == Tag::Added {
                    added.push(at);
                } else {
                    old.push(line);
                }
                at += 1;
            }
        }
        old.extend_from_slice(current.get(at..)?);
        Some(Self {
            old: old.join("\n"),
            removed,
            added,
        })
    }
}

/// One version of a Page, read as a whole Markdown document.
#[derive(Default)]
struct Document {
    /// Plain text of every heading.
    headings: Vec<String>,
    /// Candidates from code spans and code blocks.
    names: BTreeSet<String>,
    /// Plain text by source line.
    plain: Vec<String>,
    /// Byte ranges of code, where every character is literal.
    code: Vec<Range<usize>>,
    /// Byte ranges of emphasis delimiters.
    marks: Vec<Range<usize>>,
}

impl Document {
    fn parse(content: &str) -> Self {
        let body_start = split_yaml_frontmatter(content).map_or(0, |fm| fm.body_start);
        let body = &content[body_start..];
        let line_starts: Vec<usize> = std::iter::once(0)
            .chain(content.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        let mut doc = Self {
            plain: vec![String::new(); line_starts.len()],
            ..Self::default()
        };
        // Frontmatter is not Markdown: its plain text is its lines.
        for (line, raw) in doc.plain.iter_mut().zip(content[..body_start].lines()) {
            line.push_str(raw);
        }

        // Without these a table is one run of text and a footnote a link definition.
        let options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES;
        let mut heading: Option<String> = None;
        let mut block: Option<String> = None;
        let mut in_tag = false;
        for (event, range) in Parser::new_ext(body, options).into_offset_iter() {
            let range = range.start + body_start..range.end + body_start;
            let line = line_starts.partition_point(|&start| start <= range.start) - 1;
            match &event {
                Event::Start(MdTag::Heading { .. }) => heading = Some(String::new()),
                Event::End(TagEnd::Heading(_)) => {
                    if let Some(text) = heading.take().filter(|t| !t.trim().is_empty()) {
                        doc.headings.push(text.trim().to_string());
                    }
                }
                Event::Start(MdTag::CodeBlock(_)) => {
                    doc.code.push(range);
                    block = Some(String::new());
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(text) = block.take() {
                        collect_names(&text, false, &mut doc.names);
                    }
                }
                Event::Start(MdTag::Emphasis) => doc.mark(range, 1),
                Event::Start(MdTag::Strong) => doc.mark(range, 2),
                // Cells would otherwise run into one word.
                Event::Start(MdTag::TableCell) => doc.plain[line].push(' '),
                Event::Code(text) => {
                    doc.code.push(range);
                    collect_names(text, true, &mut doc.names);
                    doc.plain[line].push_str(text);
                }
                Event::Text(text) => {
                    if let Some(buf) = block.as_mut() {
                        buf.push_str(text);
                    }
                    doc.add_plain(line, text);
                }
                // Tags are markup, not text; a tag may span lines, so it stays open.
                Event::Html(html) => {
                    let shown: String = html
                        .chars()
                        .filter(|&c| {
                            let markup = in_tag || c == '<';
                            in_tag = markup && c != '>';
                            !markup || c == '\n'
                        })
                        .collect();
                    doc.add_plain(line, &shown);
                }
                _ => {}
            }
            if let Some(buf) = heading.as_mut() {
                append_heading_text(buf, &event);
            }
        }
        doc
    }

    /// Append text that starts on source line `line`.
    fn add_plain(&mut self, line: usize, text: &str) {
        for (offset, part) in text.split('\n').enumerate() {
            if let Some(plain) = self.plain.get_mut(line + offset) {
                plain.push_str(part);
            }
        }
    }

    fn mark(&mut self, range: Range<usize>, len: usize) {
        self.marks.push(range.start..range.start + len);
        self.marks.push(range.end - len..range.end);
    }

    fn plain_line(&self, index: usize) -> String {
        self.plain.get(index).cloned().unwrap_or_default()
    }

    /// The content a name is looked for in: outside code, without backslash escapes and
    /// emphasis delimiters.
    fn naming_text(&self, content: &str) -> String {
        let mut literal = vec![false; content.len()];
        for range in &self.code {
            literal[range.clone()].fill(true);
        }
        let mut dropped = vec![false; content.len()];
        for range in &self.marks {
            dropped[range.clone()].fill(true);
        }
        let mut out = String::with_capacity(content.len());
        let mut chars = content.char_indices().peekable();
        while let Some((at, ch)) = chars.next() {
            if dropped[at] {
                continue;
            }
            if ch == '\\' && !literal[at] {
                if let Some((_, next)) = chars.next_if(|(_, c)| c.is_ascii_punctuation()) {
                    out.push(next);
                    continue;
                }
            }
            out.push(ch);
        }
        out
    }
}

/// The plain text of one line read on its own, for a diff that cannot be applied.
fn plain_alone(line: &str) -> String {
    Document::parse(line).plain.join(" ")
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

/// Sentence punctuation that ends a name.
const TRAILING: [char; 4] = ['.', ':', '-', '/'];

/// Each name in `text` with the text after it, sentence punctuation trimmed off.
fn names(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let start = rest.find(is_name_char)?;
        let from = &rest[start..];
        let end = from.find(|c| !is_name_char(c)).unwrap_or(from.len());
        let (run, after) = from.split_at(end);
        rest = after;
        let name = run.trim_end_matches(TRAILING);
        if !name.is_empty() {
            return Some((name, after));
        }
    })
}

/// Add the candidates of a code span or a code block to `found`.
fn collect_names(code: &str, whole_span: bool, found: &mut BTreeSet<String>) {
    // What the span holds, as a name: asked once, not once per name in it.
    let span = whole_span.then(|| {
        let span = code.trim();
        span.strip_suffix("()")
            .unwrap_or(span)
            .trim_end_matches(TRAILING)
    });
    for (name, after) in names(code) {
        if name.chars().count() < 3 || !name.chars().any(char::is_alphabetic) {
            continue;
        }
        let identifier_like = name.contains(['_', '-', '.', ':', '/', '$'])
            || name.chars().any(|c| c.is_numeric())
            || name.chars().skip(1).any(char::is_uppercase)
            || after.starts_with('(');
        if identifier_like || span == Some(name) {
            found.insert(name.to_string());
        }
    }
}

/// A state of the Aho-Corasick automaton over the candidates.
#[derive(Default)]
struct State {
    next: HashMap<char, usize>,
    fail: usize,
    /// The candidate that ends here, and its length in characters.
    ends: Option<(usize, usize)>,
    /// The nearest state down the `fail` chain where a candidate ends; 0 for none.
    shorter: usize,
}

/// The candidates `text` does not name. One pass over the text, whatever their number.
fn unnamed(candidates: BTreeSet<String>, text: &str) -> BTreeSet<String> {
    let candidates: Vec<String> = candidates.into_iter().collect();
    let mut states = vec![State::default()];
    for (index, name) in candidates.iter().enumerate() {
        let mut at = 0;
        for ch in name.chars() {
            at = match states[at].next.get(&ch) {
                Some(&next) => next,
                None => {
                    let next = states.len();
                    states.push(State::default());
                    states[at].next.insert(ch, next);
                    next
                }
            };
        }
        states[at].ends = Some((index, name.chars().count()));
    }

    // Breadth first, so a state's `fail` target is complete before the state is.
    let mut queue: VecDeque<usize> = states[0].next.values().copied().collect();
    while let Some(at) = queue.pop_front() {
        let edges: Vec<(char, usize)> = states[at].next.iter().map(|(&c, &n)| (c, n)).collect();
        for (ch, next) in edges {
            let mut back = states[at].fail;
            while back != 0 && !states[back].next.contains_key(&ch) {
                back = states[back].fail;
            }
            let fail = states[back]
                .next
                .get(&ch)
                .copied()
                .filter(|&f| f != next)
                .unwrap_or(0);
            states[next].fail = fail;
            states[next].shorter = if states[fail].ends.is_some() {
                fail
            } else {
                states[fail].shorter
            };
            queue.push_back(next);
        }
    }

    let chars: Vec<char> = text.chars().collect();
    let mut named = vec![false; candidates.len()];
    let mut at = 0;
    for (i, ch) in chars.iter().enumerate() {
        while at != 0 && !states[at].next.contains_key(ch) {
            at = states[at].fail;
        }
        at = states[at].next.get(ch).copied().unwrap_or(0);
        if !may_end(&chars, i + 1) {
            continue;
        }
        let mut hit = at;
        while hit != 0 {
            if let Some((index, len)) = states[hit].ends {
                named[index] |= may_start(&chars, i + 1 - len);
            }
            // Drop candidates already found from the chain, so it stays short.
            let mut shorter = states[hit].shorter;
            while shorter != 0 && states[shorter].ends.is_some_and(|(index, _)| named[index]) {
                shorter = states[shorter].shorter;
            }
            states[hit].shorter = shorter;
            hit = shorter;
        }
    }
    candidates
        .into_iter()
        .zip(named)
        .filter_map(|(name, named)| (!named).then_some(name))
        .collect()
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Whether a name may start at `at`: no word character before it, and no `x-`, `x.` or
/// `x:` that makes it the tail of a longer name.
fn may_start(chars: &[char], at: usize) -> bool {
    match chars[..at] {
        [] => true,
        [.., word, '-' | '.' | ':'] => !word.is_alphanumeric(),
        [.., before] => !is_word(before),
    }
}

/// Whether a name may end before `at`, by the mirror of [`may_start`].
fn may_end(chars: &[char], at: usize) -> bool {
    match chars[at..] {
        [] => true,
        ['-' | '.' | ':', word, ..] => !word.is_alphanumeric(),
        [after, ..] => !is_word(after),
    }
}

/// The text of an ATX heading line indented at most 3 spaces, Markdown stripped.
fn atx_heading(line: &str) -> Option<String> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 || !trimmed.starts_with('#') {
        return None;
    }
    Document::parse(trimmed).headings.into_iter().next()
}

/// What two headings must share to be the same one.
fn heading_key(text: &str) -> String {
    text.split_whitespace().collect::<String>().to_lowercase()
}

/// The deprecation phrases a line holds as whole words.
fn phrases_in(line: &str) -> impl Iterator<Item = &'static str> {
    let line = line.to_lowercase();
    DEPRECATION_PHRASES.into_iter().filter(move |phrase| {
        line.match_indices(phrase).any(|(at, _)| {
            !line[..at].ends_with(is_word) && !line[at + phrase.len()..].starts_with(is_word)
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
        assert_eq!(code(old, "Set config.max_pages now.\n"), ["max_pages"]);
        assert_eq!(code(old, "Set conf/max_pages now.\n"), Vec::<String>::new());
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
    fn prose_next_to_a_fence_is_not_code() {
        let old = "```bash\ncitadel sync --prune\n```\n";
        assert_eq!(code(old, "```bash\ncitadel sync\n```\n"), ["--prune"]);
        let old = "```\nx\n```\nsee old_name here\n";
        assert_eq!(code(old, "```\nx\n```\nsee here\n"), Vec::<String>::new());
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
        assert_eq!(out.diff, DiffState::Truncated);
        assert_eq!(
            evidence(&out, SignalKind::RemovedCode),
            Vec::<String>::new()
        );
        assert_eq!(analyze("a\n", "b\n").diff, DiffState::Complete);
    }

    const NONE: Vec<String> = Vec::new();

    #[test]
    fn a_backslash_is_an_escape_only_before_punctuation_outside_code() {
        let old = "Set `max_pages` and `out_dir`.\n";
        let new = "```sh\nprintf \"max_pages\\n\"\n```\n\nC:\\base\\out_dir\n";
        assert_eq!(code(old, new), NONE);
        assert_eq!(code("Set `max_pages`.\n", "Set max\\_pages.\n"), NONE);
    }

    #[test]
    fn underscores_count_but_emphasis_marks_do_not() {
        assert_eq!(
            code("Set `max_pages`.\n", "Set `_max_pages`.\n"),
            ["max_pages"]
        );
        assert_eq!(code("Set `max_pages`.\n", "Set _max_pages_ now.\n"), NONE);
        assert_eq!(code("Set `max_pages`.\n", "Set __max_pages__ now.\n"), NONE);
    }

    #[test]
    fn fences_are_judged_on_the_previous_version() {
        let old = "Intro.\n\n```\nrun old_name\n```\n\nA.\n";
        let new = "Intro.\n\n````\nrun old_name\n````\n\nA.\n";
        assert_eq!(code(old, new), NONE);
        let new = "Intro.\n\nrun nothing\n\nA.\n";
        assert_eq!(code(old, new), ["old_name"]);
        let old = "```\n1\n2\n3\n4\nold_name\n5\n6\n7\n8\n```\n";
        let new = "```\n1\n2\n3\n4\n5\n6\n7\n8\n```\n";
        assert_eq!(code(old, new), ["old_name"]);
    }

    #[test]
    fn code_blocks_of_every_shape_hold_candidates() {
        for old in [
            "~~~\nuse old_name\n~~~\n",
            "> ```\n> use old_name\n> ```\n",
            "- item\n\n  ```\n  use old_name\n  ```\n",
            "Text.\n\n    use old_name\n",
        ] {
            assert_eq!(code(old, "Gone.\n"), ["old_name"], "{old:?}");
        }
    }

    #[test]
    fn a_deprecation_is_read_from_the_plain_text() {
        let found = deprecations("x\n", "_Deprecated since 2.0_\n");
        assert_eq!(found, ["_Deprecated since 2.0_"]);
        assert_eq!(deprecations("x\n", "The deprecated_field.\n"), NONE);
        assert_eq!(deprecations("x\n", "See [here](/docs/deprecated).\n"), NONE);
        assert_eq!(deprecations("x\n", "no **longer** supported\n").len(), 1);
        assert_eq!(deprecations("x\n", "---\nnote: deprecated\n---\n").len(), 1);
        assert_eq!(deprecations("_deprecated_\n", "Deprecated.\n"), NONE);
    }

    #[test]
    fn headings_are_compared_as_plain_text_of_the_whole_document() {
        let old = "## The [sync][1] guide\n\n[1]: https://x.example\n";
        let new = "### The [sync][1] guide\n\n[1]: https://x.example\n";
        assert_eq!(headings(old, new), NONE);
        assert_eq!(headings("Old title\n===\n\nx\n", "x\n"), ["Old title"]);
        assert_eq!(
            headings("Old title\n---\n\nx\n", "## Old title\n\nx\n"),
            NONE
        );
        assert_eq!(headings("Text.\n\n    # comment\n", "Text.\n"), NONE);
        assert_eq!(headings("---\n# comment\ntitle: a\n---\nx\n", "x\n"), NONE);
    }

    #[test]
    fn a_name_is_still_there_by_its_boundaries() {
        let old = "Use `--full-refresh` and `conf.toml`.\n";
        let new = "Use --full-refresh/--no-full-refresh and ./conf.toml now.\n";
        assert_eq!(code(old, new), NONE);
        for new in [
            "--full-refresh-all conf.toml\n",
            "--full-refresh2 conf.toml\n",
            "--full-refresh:x conf.toml\n",
        ] {
            assert_eq!(code(old, new), ["--full-refresh"], "{new}");
        }
        for new in [
            "--full-refresh my.conf.toml\n",
            "--full-refresh a-conf.toml\n",
        ] {
            assert_eq!(code(old, new), ["conf.toml"], "{new}");
        }
        assert_eq!(code(old, "--full-refresh. conf.toml: -\n"), NONE);
        // A longer name is not either of its parts.
        assert_eq!(code("`a.bb` `bb.c`\n", "x a.bb.c x\n"), ["a.bb", "bb.c"]);
        // A candidate that ends another one is found along with it.
        assert_eq!(code("`ab/cde` `cde`\n", "ab/cde\n"), NONE);
    }

    #[test]
    fn a_whole_span_keeps_its_name_without_the_punctuation() {
        assert_eq!(code("Add `verbose:` here.\n", "Add it.\n"), ["verbose"]);
    }

    #[test]
    fn total_counts_distinct_items_before_the_cut() {
        let long = "é".repeat(130);
        let new = format!("{long} a deprecated\n{long} b deprecated\n");
        let out = analyze("x\n", &new);
        assert_eq!(out.signals[0].total, 2);
        assert_eq!(out.signals[0].evidence.len(), 1);
    }

    #[test]
    fn a_large_hostile_page_is_read_in_linear_time() {
        let names: String = (0..2500).map(|i| format!("`a/a/a/a/n{i}`\n")).collect();
        // Unchanged bulk: unpaired backticks and one very long run of names.
        let bulk = format!(
            "{}\n\n{}\n\n1\n2\n3\n4\n",
            "a/".repeat(400_000),
            "` ".repeat(50_000)
        );
        let started = std::time::Instant::now();
        let out = analyze(&format!("{bulk}{names}"), &format!("{bulk}gone\n"));
        let took = started.elapsed();
        assert_eq!(out.diff, DiffState::Complete);
        assert_eq!(out.signals[0].total, 2500);
        assert!(took.as_secs() < 30, "{took:?}");
    }

    #[test]
    fn a_diff_that_does_not_fit_or_was_omitted_says_so() {
        let diff = unified_diff("Use `old_name`.\n\n# Old\n\n    # indented\n", "Gone.\n");
        let out = super::analyze(&diff, "Rewritten since.\n");
        assert_eq!(out.diff, DiffState::Unmatched);
        assert_eq!(evidence(&out, SignalKind::RemovedCode), ["old_name"]);
        assert_eq!(evidence(&out, SignalKind::RemovedHeading), ["Old"]);
        assert_eq!((out.lines_added, out.lines_removed), (1, 5));
        let garbage = super::analyze("not a diff", "x");
        assert_eq!(garbage.diff, DiffState::Unmatched);
        let omitted = super::analyze("[diff omitted: safety policy tightened]", "x");
        assert_eq!(omitted.diff, DiffState::Omitted);
        assert!(omitted.signals.is_empty());
        // Context that does not fit is noticed, not only added lines.
        let diff = unified_diff("a\nb\nold\n", "a\nb\nnew\n");
        assert_eq!(
            super::analyze(&diff, "a\nz\nnew\n").diff,
            DiffState::Unmatched
        );
    }

    #[test]
    fn a_change_far_down_a_long_page_still_rebuilds() {
        let page = |a: &str, b: &str| format!("{a}\n{}{b}\n", "text\n".repeat(20));
        let old = page("`first_name`", "`last_name`");
        let new = page("one", "two");
        let out = analyze(&old, &new);
        assert_eq!(out.diff, DiffState::Complete);
        assert_eq!(
            evidence(&out, SignalKind::RemovedCode),
            ["first_name", "last_name"]
        );
        assert_eq!(analyze("`a_name`\n", "").diff, DiffState::Complete);
        assert_eq!(analyze("", "new\n").diff, DiffState::Complete);
    }

    #[test]
    fn markup_is_not_the_plain_text() {
        for new in [
            "a <span class=\"deprecated\">b</span>\n",
            "<div class=\"deprecated\">\nok\n</div>\n",
            "<div\n  data-x=\"deprecated\">\nok\n</div>\n",
        ] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
        for new in [
            "<div>\ndeprecated\n</div>\n",
            "<div>it was removed</div>\n",
            "| a | b |\n|---|---|\n| x | sunset |\n",
            "Note.[^n]\n\n[^n]: deprecated\n",
        ] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new:?}");
        }
    }

    #[test]
    fn a_longer_name_on_either_side_does_not_count() {
        let old = "Read `conf.toml`.\n";
        for new in ["xconf.toml\n", "conf.tomlx\n", "conf.toml.bak\n"] {
            assert_eq!(code(old, new), ["conf.toml"], "{new}");
        }
    }

    #[test]
    fn nested_and_overlapping_names_are_all_found() {
        let old = "`aa/bb/cc_d` `bb/cc_d` `cc_d` `qq/ab_long` `ab_c`\n";
        assert_eq!(code(old, "aa/bb/cc_d qq/ab_c\n"), ["qq/ab_long"]);
    }

    #[test]
    fn a_cut_or_unfitting_diff_still_compares_phrases() {
        let diff = unified_diff("_Deprecated_ now.\n", "Deprecated since.\n");
        let out = super::analyze(&diff, "Other.\n");
        assert_eq!(out.diff, DiffState::Unmatched);
        assert!(out.signals.is_empty());
        assert_eq!(super::analyze("", "same\n").diff, DiffState::Complete);
    }

    #[test]
    fn inside_code_a_backslash_is_a_character() {
        for new in ["`conf\\_key`\n", "```\nconf\\_key\n```\n"] {
            assert_eq!(code("`conf_key`\n", new), ["conf_key"], "{new:?}");
        }
    }
}
