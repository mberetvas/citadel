//! Breaking signals: what a Page's last change says, comparing its previous version,
//! rebuilt from the stored diff, with its current content. A rule of thumb, so the word
//! everywhere is "likely".

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;

use pulldown_cmark::{Event, Parser, Tag as MdTag, TagEnd};
use serde::Serialize;
use similar::{capture_diff_slices, Algorithm, ChangeTag};

use crate::ingest::normalize::{
    append_heading_text, split_yaml_frontmatter, DIFF_TRUNCATION_SUFFIX,
};
use crate::ingest::persist::DIFF_OMITTED;
use crate::ingest::safety::covert::is_covert_candidate;
use crate::ingest::safety::PARSER_OPTIONS;

const DEPRECATION_PHRASES: [&str; 14] = [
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

#[derive(Debug, Clone, Serialize)]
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

#[derive(Default)]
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
    let lines: Vec<&str> = current.lines().collect();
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
            old_names.extend(old.block_names);
            old_headings = old.headings;
            DiffState::Complete
        }
        None => {
            for line in tagged(Tag::Removed) {
                let alone = Document::alone(line);
                old_headings.extend(atx_heading(line));
                removed_plain.push(alone.plain.join(" "));
                old_names.extend(alone.names);
            }
            added.extend(
                tagged(Tag::Added).map(|line| (line, Document::alone(line).plain.join(" "))),
            );
            if truncated {
                DiffState::Truncated
            } else {
                DiffState::Unmatched
            }
        }
    };

    let code = unnamed(old_names, &new.naming_text(current));

    let current_headings: HashSet<String> = new.headings.iter().map(|h| heading_key(h)).collect();
    // By key, so that a heading written two ways counts once; the first way is shown.
    let mut gone = BTreeMap::new();
    for heading in old_headings {
        let key = heading_key(&heading);
        if !current_headings.contains(&key) {
            gone.entry(key).or_insert(heading);
        }
    }
    let headings: BTreeSet<String> = gone.into_values().collect();

    let old_phrases: HashSet<&str> = removed_plain.iter().flat_map(|l| phrases_in(l)).collect();
    let deprecations = added
        .iter()
        .filter_map(|(line, plain)| {
            let phrase = phrases_in(plain).find(|p| !old_phrases.contains(p))?;
            Some((line.trim(), (plain, phrase)))
        })
        .collect::<BTreeMap<_, _>>();

    Analysis {
        lines_added: tagged(Tag::Added).count(),
        lines_removed: tagged(Tag::Removed).count(),
        diff: state,
        signals: [
            signal(
                SignalKind::RemovedCode,
                code.len(),
                code.iter().map(|c| head(c)),
            ),
            signal(
                SignalKind::RemovedHeading,
                headings.len(),
                headings.iter().map(|h| head(h)),
            ),
            signal(
                SignalKind::Deprecation,
                deprecations.len(),
                deprecations
                    .iter()
                    .map(|(line, (plain, phrase))| excerpt(line, plain, phrase)),
            ),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// A signal over `total` distinct items, given as they are shown.
fn signal(kind: SignalKind, total: usize, shown: impl Iterator<Item = String>) -> Option<Signal> {
    // Sorted and without duplicates: two items can be cut to the same text.
    let shown: BTreeSet<String> = shown.collect();
    let evidence = shown.into_iter().take(MAX_EVIDENCE).collect();
    (total > 0).then_some(Signal {
        kind,
        total,
        evidence,
    })
}

/// The start of a name or heading that is too long to show whole.
fn head(item: &str) -> String {
    item.chars().take(MAX_EVIDENCE_CHARS).collect()
}

/// The diff without the 64 KB marker and the line it cut in half: half an identifier
/// would look like a removed one.
fn complete_lines(diff: &str) -> (&str, bool) {
    match diff.strip_suffix(DIFF_TRUNCATION_SUFFIX) {
        Some(cut) => (cut.rsplit_once('\n').map_or("", |(whole, _)| whole), true),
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
        // cannot be taken at its word: `similar` can put a leading removal one line down.
        if !matches!(hunk.lines.first(), Some((Tag::Context, _))) {
            hunk.new_start = 0;
        }
        hunk.lines = settle(&hunk.lines);
    }
    hunks
}

/// Match the two sides of a hunk again, on lines without their newline. Stored content has
/// no final newline, so the diff rewrites a last line that another one now follows. The
/// cost is at most that of the diff the Sync made to store the hunk.
fn settle<'a>(lines: &[(Tag, &'a str)]) -> Vec<(Tag, &'a str)> {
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

/// The zero-based new-side line a `-a,b +c,d @@` header starts at. An empty range names
/// line 0 here: with its context, only an empty Page leaves a hunk nothing on the new side.
fn new_start(header: &str) -> usize {
    header
        .split(' ')
        .find_map(|part| part.strip_prefix('+'))
        .and_then(|range| range.split(',').next()?.parse::<usize>().ok())
        .unwrap_or_default()
        .saturating_sub(1)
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
    /// The names of code blocks, kept apart: a line read alone tells no block.
    block_names: BTreeSet<String>,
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
        let newlines: Vec<usize> = content.match_indices('\n').map(|(at, _)| at).collect();
        let mut doc = Self {
            plain: vec![String::new(); content.split('\n').count()],
            ..Self::default()
        };
        // Frontmatter is not Markdown: its plain text is its lines.
        for (line, raw) in doc.plain.iter_mut().zip(content[..body_start].lines()) {
            line.push_str(raw);
        }

        let mut heading: Option<String> = None;
        let mut block: Option<String> = None;
        // An HTML block and its first line: a tag or comment may span its lines.
        let mut html: Option<(usize, String)> = None;
        for (event, range) in Parser::new_ext(body, PARSER_OPTIONS).into_offset_iter() {
            let range = range.start + body_start..range.end + body_start;
            let line = newlines.partition_point(|&newline| newline < range.start);
            match &event {
                Event::Start(MdTag::Heading { .. }) => heading = Some(String::new()),
                Event::End(TagEnd::Heading(_)) => {
                    let text = heading.take().unwrap_or_default();
                    // Without a key it has no text anyone sees.
                    if !heading_key(&text).is_empty() {
                        doc.headings.push(text.trim().to_string());
                    }
                }
                Event::Start(MdTag::CodeBlock(_)) => {
                    doc.code.push(range);
                    block = Some(String::new());
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(text) = block.take() {
                        collect_names(&text, false, &mut doc.block_names);
                    }
                }
                // Cells are separate words, and no phrase runs from one into the next.
                Event::End(TagEnd::TableCell) => doc.add_plain(line, " | "),
                Event::Start(MdTag::Emphasis) => doc.mark(range, 1),
                Event::Start(MdTag::Strong) => doc.mark(range, 2),
                Event::Code(text) => {
                    // From the source: a wrapped span's text has spaces for its line breaks,
                    // and each part belongs to the line it stands on.
                    doc.add_plain(line, content[range.clone()].trim_matches('`'));
                    doc.code.push(range);
                    collect_names(text, true, &mut doc.names);
                }
                Event::Text(text) => match block.as_mut() {
                    Some(buf) => {
                        buf.push_str(text);
                        doc.add_plain(line, text);
                    }
                    // Outside a code block a text stands on one line: a line break in it was
                    // written as an entity and is white space there.
                    None => doc.add_plain(line, &text.replace('\n', " ")),
                },
                Event::Start(MdTag::HtmlBlock) => html = Some((line, String::new())),
                Event::Html(raw) => {
                    if let Some((_, buf)) = html.as_mut() {
                        buf.push_str(raw);
                    }
                }
                Event::End(TagEnd::HtmlBlock) => {
                    if let Some((first, buf)) = html.take() {
                        doc.add_plain(first, &strip_markup(&buf));
                    }
                }
                Event::InlineHtml(raw) => doc.add_plain(line, &strip_markup(raw)),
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

    /// One line read on its own, for a diff that cannot be applied. Its indentation is
    /// dropped, or a list line would read as a code block.
    fn alone(line: &str) -> Self {
        Self::parse(line.trim_start_matches([' ', '\t']))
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

/// The elements that stand inside a word. Every other one, an unknown one too, separates
/// the words around it.
const INLINE: &[&str] = &[
    "a", "abbr", "acronym", "b", "bdi", "bdo", "big", "cite", "code", "data", "del", "dfn", "em",
    "font", "i", "ins", "kbd", "mark", "nobr", "q", "s", "samp", "small", "span", "strike",
    "strong", "sub", "sup", "time", "tt", "u", "var", "wbr",
];

/// The text of raw HTML, read best effort: comments, tags and what `<style>` and `<script>`
/// hold are removed, their line breaks kept; a tag that separates words leaves a space;
/// only `&nbsp;` and `&amp;` are decoded. What is not closed is text. One pass.
fn strip_markup(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    while let Some(found) = html[at..].find('<') {
        out.push_str(&html[at..at + found]);
        at += found;
        let rest = &html[at..];
        let markup = markup_len(rest);
        match markup {
            Ok(len) => {
                let name = tag_name(&rest[..len]);
                // `<!…>` and `<?…>` are no tags.
                if !rest[1..].starts_with(['!', '?']) && !INLINE.contains(&name.as_str()) {
                    out.push(' ');
                }
                let mut skipped = len;
                if !rest.starts_with("</") && matches!(name.as_str(), "style" | "script") {
                    skipped = lower[at + len..]
                        .find(&format!("</{name}"))
                        .map_or(rest.len(), |end| len + end);
                }
                out.extend(rest[..skipped].matches('\n'));
                at += skipped;
            }
            Err(text) => {
                out.push_str(&rest[..text]);
                at += text;
            }
        }
    }
    out.push_str(&html[at..]);
    // `&amp;` last, so that `&amp;nbsp;` stays the text `&nbsp;`.
    out.replace("&nbsp;", " ").replace("&amp;", "&")
}

/// The length of the markup `html` starts with, or else how much of it is text. Comments,
/// processing instructions, declarations and CDATA sections end where CommonMark ends
/// them: `<!-->` and `<!--->` are whole comments. Any other `<!` ends at `>`, as in browsers.
fn markup_len(html: &str) -> std::result::Result<usize, usize> {
    let closed_by = |from: usize, mark: &str| {
        html[from..]
            .find(mark)
            .map(|at| from + at + mark.len())
            .ok_or(html.len())
    };
    if html.starts_with("<!--") {
        closed_by("<!".len(), "-->")
    } else if html.starts_with("<![CDATA[") {
        closed_by("<![CDATA[".len(), "]]>")
    } else if html.starts_with("<?") {
        closed_by("<?".len(), "?>")
    } else if html.starts_with("<!") {
        closed_by("<!".len(), ">")
    } else {
        tag_len(html)
    }
}

/// The length of the tag `html` starts with, or else how much of it is text.
fn tag_len(html: &str) -> std::result::Result<usize, usize> {
    let opens = |c: char| c.is_ascii_alphabetic() || c == '/';
    if !html[1..].starts_with(opens) {
        return Err(1);
    }
    let mut quote = None;
    let mut after_equals = false;
    for (at, ch) in html.char_indices().skip(1) {
        match (quote, ch) {
            (Some(open), _) => {
                if ch == open {
                    quote = None;
                }
            }
            (None, '>') => return Ok(at + 1),
            (None, '<') => return Err(at),
            (None, '"' | '\'') if after_equals => quote = Some(ch),
            _ => {}
        }
        if !ch.is_ascii_whitespace() {
            after_equals = ch == '=';
        }
    }
    Err(html.len())
}

/// The element a tag is for, lower case.
fn tag_name(tag: &str) -> String {
    tag.split(|c: char| c.is_ascii_whitespace() || matches!(c, '<' | '/' | '>'))
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// What a name is made of, both where it is taken from and where it is looked for.
fn is_name_char(ch: char) -> bool {
    joins(ch) || matches!(ch, '_' | '-' | '.' | ':' | '/' | '$')
}

/// Punctuation that starts no name: what `.listen` or `/users` hang on is not part of it.
const LEADING: [char; 3] = ['.', ':', '/'];

/// Sentence punctuation that ends a name.
const TRAILING: [char; 4] = ['.', ':', '-', '/'];

/// Each run of name characters in `text`, punctuation trimmed off both ends, with the text
/// after it. Nothing is left of a run that is all punctuation.
fn names(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest.find(is_name_char)?;
        let from = &rest[start..];
        let end = from.find(|c| !is_name_char(c)).unwrap_or(from.len());
        let run = &from[..end];
        rest = &from[end..];
        let name = bare(run);
        // What follows the name itself, the punctuation trimmed off included.
        let lead = run.len() - run.trim_start_matches(LEADING).len();
        Some((name, &from[lead + name.len()..]))
    })
}

fn bare(run: &str) -> &str {
    run.trim_start_matches(LEADING).trim_end_matches(TRAILING)
}

/// Add the candidates of a code span or a code block to `found`.
fn collect_names(code: &str, whole_span: bool, found: &mut BTreeSet<String>) {
    // What the span holds, as a name: asked once, not once per name in it.
    let span = whole_span.then(|| {
        // `name()` needs no care: a `(` already makes it a candidate.
        bare(code.trim())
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

/// A state of the Aho-Corasick automaton over the candidates' bytes. Kept small: a Page
/// can name very many of them. A state's children lie side by side, sorted by byte.
struct State {
    first: u32,
    count: u16,
    /// The byte that leads here from the parent.
    byte: u8,
    fail: u32,
    /// The candidate that ends here, or [`NONE`].
    ends: u32,
    /// The nearest state down the `fail` chain where a candidate ends; 0 for none.
    shorter: u32,
}

const NONE: u32 = u32::MAX;

/// The states of the automaton, the root first, then level by level.
fn automaton(candidates: &[String]) -> Vec<State> {
    let state = |byte, ends| State {
        first: 0,
        count: 0,
        byte,
        fail: 0,
        ends,
        shorter: 0,
    };
    let mut states = vec![state(0, NONE)];
    // For each state, the candidates that pass through it and its depth.
    let mut under = vec![(0, candidates.len(), 0)];
    let mut at = 0;
    while at < states.len() {
        let (mut low, high, depth) = under[at];
        // The one that ends here sorts before those that go on.
        if low < high && candidates[low].len() == depth {
            low += 1;
        }
        states[at].first = states.len() as u32;
        while low < high {
            let byte = candidates[low].as_bytes()[depth];
            let end = low + candidates[low..high].partition_point(|c| c.as_bytes()[depth] == byte);
            let ends = if candidates[low].len() == depth + 1 {
                low as u32
            } else {
                NONE
            };
            states.push(state(byte, ends));
            under.push((low, end, depth + 1));
            states[at].count += 1;
            low = end;
        }
        at += 1;
    }

    // In level order, so a state's `fail` target is complete before the state is. The root
    // is left out: its children fall back to it alone, which is how they were made.
    for at in 1..states.len() {
        for next in children(&states[at]) {
            let fail = step(&states, states[at].fail as usize, states[next].byte);
            states[next].fail = fail as u32;
            // A shorter candidate that starts inside a word of this state's text does so
            // wherever this state is reached: leave it out.
            let (low, _, depth) = under[next];
            let mut shorter = if states[fail].ends == NONE {
                states[fail].shorter as usize
            } else {
                fail
            };
            while shorter != 0 {
                let length = candidates[states[shorter].ends as usize].len();
                if may_start(&candidates[low][..depth - length]) {
                    break;
                }
                shorter = states[shorter].shorter as usize;
            }
            states[next].shorter = shorter as u32;
        }
    }
    states
}

fn children(state: &State) -> Range<usize> {
    let first = state.first as usize;
    first..first + usize::from(state.count)
}

/// The state after reading `byte` in state `at`.
fn step(states: &[State], mut at: usize, byte: u8) -> usize {
    loop {
        let edges = children(&states[at]);
        if let Ok(found) = states[edges.clone()].binary_search_by_key(&byte, |s| s.byte) {
            return edges.start + found;
        }
        if at == 0 {
            return 0;
        }
        at = states[at].fail as usize;
    }
}

/// The first state from `at` down the `shorter` chain whose candidate is still unnamed,
/// or 0. The chain is shortened on the way, so a named candidate is passed over once.
fn unsettled(states: &mut [State], named: &[bool], mut at: usize) -> usize {
    let mut end = at;
    while end != 0 && named[states[end].ends as usize] {
        end = states[end].shorter as usize;
    }
    while at != end {
        let next = states[at].shorter as usize;
        states[at].shorter = end as u32;
        at = next;
    }
    end
}

/// The candidates `text` does not name, in one pass over it. A candidate found once is not
/// looked at again, and one that starts inside a word within a longer match is no part of
/// that match's chain, so a place costs what is newly found there plus at most two checks.
fn unnamed(candidates: BTreeSet<String>, text: &str) -> BTreeSet<String> {
    let candidates: Vec<String> = candidates.into_iter().collect();
    let mut states = automaton(&candidates);
    let mut named = vec![false; candidates.len()];
    let mut at = 0;
    for (i, byte) in text.bytes().enumerate() {
        at = step(&states, at, byte);
        let end = i + 1;
        // Inside a character no candidate ends.
        if !text.is_char_boundary(end) || !may_end(&text[end..]) {
            continue;
        }
        let starts = |index: usize| may_start(&text[..end - candidates[index].len()]);
        let own = states[at].ends;
        if own != NONE && !named[own as usize] {
            named[own as usize] = starts(own as usize);
        }
        let mut previous = at;
        while previous != 0 {
            let next = states[previous].shorter as usize;
            let hit = unsettled(&mut states, &named, next);
            if hit != 0 {
                let index = states[hit].ends as usize;
                named[index] = starts(index);
            }
            previous = hit;
        }
    }
    candidates
        .into_iter()
        .zip(named)
        .filter_map(|(name, named)| (!named).then_some(name))
        .collect()
}

/// The letters and digits of the scripts written without spaces: Han, Hiragana, Katakana,
/// Hangul and Thai. From Unicode 17.0.0 `Scripts.txt`, with the characters that
/// `ScriptExtensions.txt` gives to these scripts only; ranges without a letter or digit
/// are left out.
const UNSPACED: &[(char, char)] = &[
    ('\u{0E01}', '\u{0E3A}'),
    ('\u{0E40}', '\u{0E5B}'),
    ('\u{1100}', '\u{11FF}'),
    ('\u{3005}', '\u{3007}'),
    ('\u{3021}', '\u{3029}'),
    ('\u{3031}', '\u{3035}'),
    ('\u{3038}', '\u{303F}'),
    ('\u{3041}', '\u{3096}'),
    ('\u{3099}', '\u{30FA}'),
    ('\u{30FC}', '\u{30FF}'),
    ('\u{3131}', '\u{318E}'),
    ('\u{3190}', '\u{319F}'),
    ('\u{31F0}', '\u{321E}'),
    ('\u{3220}', '\u{3247}'),
    ('\u{3280}', '\u{32B0}'),
    ('\u{3400}', '\u{4DBF}'),
    ('\u{4E00}', '\u{9FFF}'),
    ('\u{A960}', '\u{A97C}'),
    ('\u{AC00}', '\u{D7A3}'),
    ('\u{D7B0}', '\u{D7C6}'),
    ('\u{D7CB}', '\u{D7FB}'),
    ('\u{F900}', '\u{FA6D}'),
    ('\u{FA70}', '\u{FAD9}'),
    ('\u{FF66}', '\u{FFBE}'),
    ('\u{FFC2}', '\u{FFC7}'),
    ('\u{FFCA}', '\u{FFCF}'),
    ('\u{FFD2}', '\u{FFD7}'),
    ('\u{FFDA}', '\u{FFDC}'),
    ('\u{16FE2}', '\u{16FE3}'),
    ('\u{16FF0}', '\u{16FF6}'),
    ('\u{1AFF0}', '\u{1AFF3}'),
    ('\u{1AFF5}', '\u{1AFFB}'),
    ('\u{1AFFD}', '\u{1AFFE}'),
    ('\u{1B000}', '\u{1B122}'),
    ('\u{1B132}', '\u{1B132}'),
    ('\u{1B150}', '\u{1B152}'),
    ('\u{1B155}', '\u{1B155}'),
    ('\u{1B164}', '\u{1B167}'),
    ('\u{1D360}', '\u{1D371}'),
    ('\u{20000}', '\u{2A6DF}'),
    ('\u{2A700}', '\u{2B81D}'),
    ('\u{2B820}', '\u{2CEAD}'),
    ('\u{2CEB0}', '\u{2EBE0}'),
    ('\u{2EBF0}', '\u{2EE5D}'),
    ('\u{2F800}', '\u{2FA1D}'),
    ('\u{30000}', '\u{3134A}'),
    ('\u{31350}', '\u{33479}'),
];

fn is_unspaced(ch: char) -> bool {
    UNSPACED
        .iter()
        .any(|&(first, last)| (first..=last).contains(&ch))
}

/// A letter or digit that makes one name with what it touches, or a combining mark (as in
/// `é` written as two characters), which belongs to the letter before it.
fn joins(ch: char) -> bool {
    (ch.is_alphanumeric() && !is_unspaced(ch)) || ('\u{300}'..='\u{36f}').contains(&ch)
}

/// What makes a name or a phrase part of a longer word when it stands right next to it.
fn continues(ch: char) -> bool {
    joins(ch) || ch == '_'
}

/// Whether a name may start after `before`: no letter, digit or `_` there, and no `x-`
/// that makes it the tail of a longer flag or word.
fn may_start(before: &str) -> bool {
    let mut back = before.chars().rev();
    match back.next() {
        Some('-') => !back.next().is_some_and(joins),
        Some(ch) => !continues(ch),
        None => true,
    }
}

/// Whether a name may end before `after`: no letter, digit or `_` there, and no `-x`,
/// `.x` or `:x` that continues it.
fn may_end(after: &str) -> bool {
    let mut ahead = after.chars();
    match ahead.next() {
        Some('-' | '.' | ':') => !ahead.next().is_some_and(joins),
        Some(ch) => !continues(ch),
        None => true,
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

/// What two headings must share to be the same one: the characters anyone sees, whatever
/// their case. Folded one by one, to the small letter and then to its capital: `σ` and `ς`
/// share one, and `ẞ` is `SS` only by way of `ß`.
fn heading_key(text: &str) -> String {
    text.chars()
        .filter(|&ch| !ch.is_whitespace() && !is_covert_candidate(ch))
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .collect()
}

/// Plain text as phrases are looked for in it: without invisible characters, one space for
/// each run of white space.
fn collapsed(plain: &str) -> String {
    let seen: String = plain
        .chars()
        .filter(|&ch| ch.is_whitespace() || !is_covert_candidate(ch))
        .collect();
    seen.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where in `text`, which is [`collapsed`], `phrase` first stands as whole words. Phrases
/// are ASCII, and folding only ASCII letters moves nothing.
fn find_phrase(text: &str, phrase: &str) -> Option<Range<usize>> {
    let text = text.to_ascii_lowercase();
    let found = text.match_indices(phrase).find(|(at, _)| {
        !text[..*at].ends_with(continues) && !text[at + phrase.len()..].starts_with(continues)
    });
    found.map(|(at, _)| at..at + phrase.len())
}

/// The deprecation phrases a line holds as whole words.
fn phrases_in(plain: &str) -> impl Iterator<Item = &'static str> {
    let text = collapsed(plain);
    DEPRECATION_PHRASES
        .into_iter()
        .filter(move |phrase| find_phrase(&text, phrase).is_some())
}

/// A line as evidence of `phrase`: as it is when short enough, else the part of its
/// [`collapsed`] plain text around the phrase. In the line itself the first occurrence may
/// stand in a comment or an address, and markup may split the one the line says.
fn excerpt(line: &str, plain: &str, phrase: &str) -> String {
    if line.chars().count() <= MAX_EVIDENCE_CHARS {
        return line.to_string();
    }
    let plain = collapsed(plain);
    let range = find_phrase(&plain, phrase).unwrap_or_default();
    window(&plain, range)
}

/// At most [`MAX_EVIDENCE_CHARS`] characters of `text` holding `range`, with `…`, counted,
/// on each side that was cut.
fn window(text: &str, range: Range<usize>) -> String {
    let len = text.chars().count();
    if len <= MAX_EVIDENCE_CHARS {
        return text.to_string();
    }
    let before = text[..range.start].chars().count();
    let held = text[range].chars().count();
    let one_cut = MAX_EVIDENCE_CHARS - 1;
    let part = |skip, take| text.chars().skip(skip).take(take).collect::<String>();
    if before + held <= one_cut {
        format!("{}…", part(0, one_cut))
    } else if before >= len - one_cut {
        format!("…{}", part(len - one_cut, one_cut))
    } else {
        let two_cuts = MAX_EVIDENCE_CHARS - 2;
        let start = before - (two_cuts - held) / 2;
        format!("…{}…", part(start, two_cuts))
    }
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
        assert_eq!(code(old, "Set config.max_pages now.\n"), NONE);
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
        // Capitals after the first letter are inner ones.
        assert_eq!(
            code("```sql\nSelect eTag FROM b\n```\n", "x\n"),
            ["FROM", "eTag"]
        );
        // A digit of any script.
        assert_eq!(code("```\nold ab٣\n```\n", "x\n"), ["ab٣"]);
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
        // Spelled out again, so that a phrase lost from the list is noticed.
        for phrase in [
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
        ] {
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
        assert_eq!(code(old, "--full-refresh a-conf.toml\n"), ["conf.toml"]);
        assert_eq!(code(old, "--full-refresh my.conf.toml\n"), NONE);
        assert_eq!(code(old, "--full-refresh. conf.toml: -\n"), NONE);
        // A longer name is not its own head.
        assert_eq!(code("`a.bb` `bb.c`\n", "x a.bb.c x\n"), ["a.bb"]);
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
        let new = format!("deprecated {long} a\ndeprecated {long} b\n");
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

    #[test]
    fn a_dot_or_colon_before_a_name_keeps_it_named() {
        let old = "`max_pages` `full-refresh`\n";
        for new in [
            "config.max_pages full-refresh\n",
            "std::max_pages full-refresh\n",
        ] {
            assert_eq!(code(old, new), NONE, "{new}");
        }
        assert_eq!(code(old, "max_pages --no-full-refresh\n"), ["full-refresh"]);
        assert_eq!(code(old, "max_pages --full-refresh\n"), NONE);
    }

    #[test]
    fn letters_of_unspaced_scripts_do_not_join_a_name() {
        // Thai, Hangul jamo, kana, compatibility jamo, Han (four blocks), Hangul
        // syllables and half-width kana.
        for ch in "\u{0E01}\u{1100}\u{3042}\u{30AB}\u{3131}\u{3400}\u{4F7F}\u{AC00}\u{F900}\u{FF76}\u{20000}".chars() {
            let new = format!("{ch}max_pages{ch} x-{ch}\n");
            assert_eq!(code("`max_pages`\n", &new), NONE, "{ch:?}");
            assert_eq!(code("`a_b`\n", &format!("a_b.{ch}\n")), NONE, "{ch:?}");
        }
        assert_eq!(code("`max_pages`\n", "émax_pages\n"), ["max_pages"]);
    }

    #[test]
    fn block_tags_separate_words_and_inline_tags_join_them() {
        for new in [
            "Old name<br>Deprecated since 2.0\n",
            "<table><tr><td>x_y</td><td>deprecated</td></tr></table>\n",
            "a<BR/>deprecated\n",
            "</p>deprecated<p>\n",
            "no <b>longer</b> supported\n",
            "<div>no <em>longer</em>  supported</div>\n",
            "if a < 5 this is deprecated\n",
            "<div>\nif a < 5 this is deprecated\n</div>\n",
            "<div>\n<a x=1 deprecated\n</div>\n",
            "<div>\n<!-- deprecated\n</div>\n",
        ] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new:?}");
        }
        for new in [
            "<div>\n<!-- a -> b deprecated -->\n</div>\n",
            "text <!-- a > deprecated --> here\n",
            "<div title=\"a > deprecated\">ok</div>\n",
            "<div title='<b> deprecated'>ok</div>\n",
            "<!DOCTYPE deprecated>\n",
            "<div>sun<b></b>setting</div>\n",
            "<div>\n<a x=\"unclosed\n</div>\n\n<div>deprecated_x</div>\n",
        ] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
    }

    #[test]
    fn a_line_added_back_unchanged_is_no_change() {
        let old = "a\nOld API is deprecated.";
        let out = analyze(old, "a\nOld API is deprecated.\nNew one is deprecated too.");
        assert_eq!((out.lines_added, out.lines_removed), (1, 0));
        assert_eq!(out.diff, DiffState::Complete);
        assert_eq!(
            evidence(&out, SignalKind::Deprecation),
            ["New one is deprecated too."]
        );
        let out = analyze("a\nkeep\ngone", "a\nkeep");
        assert_eq!((out.lines_added, out.lines_removed), (0, 1));
        // The same at the end of a changed block.
        let diff = "@@ -1,2 +1,2 @@\n-old\n-same\n+new\n+same\n";
        let out = super::analyze(diff, "new\nsame");
        assert_eq!((out.lines_added, out.lines_removed), (1, 1));
        assert_eq!(out.diff, DiffState::Complete);
    }

    #[test]
    fn a_cut_diff_reads_code_spans_as_markdown_does() {
        let diff = unified_diff(
            "\\`not_code\\`\n<!-- `in_comment` -->\n  - `in_item`\n    `indented`\n    bare_code\n",
            "x\n",
        );
        let out = super::analyze(&diff, "Other.\n");
        assert_eq!(
            evidence(&out, SignalKind::RemovedCode),
            ["in_item", "indented"]
        );
    }

    fn read(diff: &str, current: &str) -> Analysis {
        super::analyze(diff, current)
    }

    #[test]
    fn a_fallback_reads_the_phrase_of_an_added_line() {
        let out = read("@@ -1 +1 @@\n-a\n+It is deprecated.\n", "Other.");
        assert_eq!(out.diff, DiffState::Unmatched);
        assert_eq!(
            evidence(&out, SignalKind::Deprecation),
            ["It is deprecated."]
        );
    }

    #[test]
    fn evidence_lines_and_headings_are_trimmed() {
        assert_eq!(deprecations("x\n", "  - deprecated  \n"), ["- deprecated"]);
        assert_eq!(headings("## Gone <i></i>\n\nx\n", "x\n"), ["Gone"]);
        assert_eq!(headings("## <i></i> Gone\n\nx\n", "x\n"), ["Gone"]);
        assert_eq!(headings("## \u{3000}Gone\u{3000}\n", "x\n"), ["Gone"]);
        assert_eq!(headings("##\n\nx\n", "x\n"), NONE);
        assert_eq!(headings("# &nbsp;\n\nx\n", "x\n"), NONE);
    }

    #[test]
    fn the_line_a_cut_diff_ends_in_is_not_read() {
        let diff = format!("@@ -1,2 +1 @@\n-# Whole\n-## Half a head{DIFF_TRUNCATION_SUFFIX}");
        let out = read(&diff, "x");
        assert_eq!(evidence(&out, SignalKind::RemovedHeading), ["Whole"]);
        assert_eq!(out.lines_removed, 1);
    }

    #[test]
    fn a_block_that_repeats_lines_settles_each_once() {
        let out = read("@@ -1,2 +1 @@\n-same\n-same\n+same\n", "same");
        assert_eq!((out.lines_added, out.lines_removed), (0, 1));
        assert_eq!(out.diff, DiffState::Complete);
        let out = read("@@ -1 +1,2 @@\n-same\n+same\n+same\n", "same\nsame");
        assert_eq!((out.lines_added, out.lines_removed), (1, 0));
        assert_eq!(out.diff, DiffState::Complete);
    }

    #[test]
    fn a_second_hunk_is_placed_by_its_current_line() {
        let gap = "text\n".repeat(10);
        let old = format!("a\n{gap}`old_name`\n");
        let new = format!("a\nmore\nmore\n{gap}gone\n");
        let out = analyze(&old, &new);
        assert_eq!(out.diff, DiffState::Complete);
        assert_eq!(evidence(&out, SignalKind::RemovedCode), ["old_name"]);
    }

    #[test]
    fn hunks_that_overlap_do_not_fit() {
        let diff = "@@ -1,2 +1 @@\n a\n-b\n@@ -1,2 +1 @@\n a\n-c\n";
        assert_eq!(read(diff, "a\nz").diff, DiffState::Unmatched);
    }

    #[test]
    fn the_unchanged_end_of_a_page_is_part_of_the_previous_version() {
        // The link definition far below the change is what makes the heading "Sync".
        let filler = "text\n\n".repeat(6);
        let old = format!("## [Sync][1]\n\n{filler}[1]: https://x.io\n");
        let new = format!("## Sync\n\n{filler}[1]: https://x.io\n");
        assert_eq!(headings(&old, &new), NONE);
    }

    #[test]
    fn a_word_in_a_code_block_is_not_a_name_by_itself() {
        assert_eq!(code("```\nverbose\n```\n", "x\n"), NONE);
    }

    #[test]
    fn a_phrase_counts_in_code_and_on_the_line_that_holds_it() {
        assert_eq!(deprecations("x\n", "`deprecated`\n"), ["`deprecated`"]);
        for new in [
            "<div>\ndeprecated\n</div>\n",
            "```\nfine\ndeprecated\n```\n",
        ] {
            assert_eq!(deprecations("x\n", new), ["deprecated"], "{new:?}");
        }
    }

    #[test]
    fn each_line_and_cell_tag_separates_words() {
        for name in [
            "address",
            "article",
            "aside",
            "blockquote",
            "br",
            "caption",
            "dd",
            "details",
            "dialog",
            "div",
            "dl",
            "dt",
            "fieldset",
            "figcaption",
            "figure",
            "footer",
            "form",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "header",
            "hr",
            "li",
            "main",
            "nav",
            "ol",
            "p",
            "pre",
            "section",
            "summary",
            "table",
            "tbody",
            "td",
            "tfoot",
            "th",
            "thead",
            "tr",
            "ul",
        ] {
            for new in [
                format!("word<{name}>deprecated\n"),
                format!("word</{name}>deprecated\n"),
            ] {
                assert_eq!(deprecations("x\n", &new).len(), 1, "{new:?}");
            }
        }
    }

    #[test]
    fn the_markup_scanner_keeps_lines_and_text() {
        for (html, text) in [
            ("a<!-- c -->b", "ab"),
            ("a<!-- open <b>", "a<!-- open <b>"),
            ("<!-- br -->a<br>b", "a b"),
            ("a<!br>b", "ab"),
            ("a<b>c</b>d", "acd"),
            ("a<b\nx=1>\n<!--\n-->b", "a\n\n\nb"),
            ("a < b > c", "a < b > c"),
            ("a<<b>c", "a<c"),
            // Only ASCII white space separates the parts of a tag.
            ("<i x=\u{a0}\"a>b\">c", "b\">c"),
            ("a<b\u{a0}x>c", "a c"),
            ("a<=b> c", "a<=b> c"),
            ("<i x=\"a'>b\">c", "c"),
            ("<i x='a\">b'>c", "c"),
            ("<i x=a\"b>c", "c"),
            ("<i x= \"a>b\">c", "c"),
            ("</i>c<!x>d", "cd"),
            ("tail <i", "tail <i"),
            ("<a x=\"<b>", "<a x=\"<b>"),
        ] {
            assert_eq!(strip_markup(html), text, "{html:?}");
        }
    }

    #[test]
    fn a_line_kept_at_the_end_of_a_block_stays_before_what_follows() {
        let out = read(
            "@@ -1,3 +1,3 @@\n-old\n-same\n+new\n+same\n keep\n",
            "new\nsame\nkeep",
        );
        assert_eq!(out.diff, DiffState::Complete);
        assert_eq!((out.lines_added, out.lines_removed), (1, 1));
    }

    #[test]
    fn every_joiner_makes_a_name_and_sentence_punctuation_ends_it() {
        assert_eq!(
            code("```\nrun conf.toml $path größe_max\n```\n", "x\n"),
            ["$path", "conf.toml", "größe_max"]
        );
        assert_eq!(
            code("`opt_x.` `opt_y-` `opt_z/` `  verbose  `\n", "x\n"),
            ["opt_x", "opt_y", "opt_z", "verbose"]
        );
        assert_eq!(code("`éx` `123` `1.2.3`\n", "x\n"), NONE);
        assert_eq!(code("```\nThen Also\n```\n", "x\n"), NONE);
    }

    #[test]
    fn a_shorter_name_is_found_through_one_that_is_not_a_candidate() {
        let old = "`xx/yy/zz_a` `yy/zz_a_more` `zz_a`\n";
        assert_eq!(code(old, "xx/yy/zz_a\n"), ["yy/zz_a_more"]);
    }

    #[test]
    fn one_good_occurrence_names_it_wherever_it_stands() {
        let old = "`max_pages`\n";
        assert_eq!(code(old, "max_pages xmax_pages\n"), NONE);
        assert_eq!(code(old, "xmax_pages max_pages"), NONE);
        assert_eq!(code(old, "see max_pages"), NONE);
        assert_eq!(code(old, "max_pages_x"), ["max_pages"]);
    }

    #[test]
    fn a_cut_diff_reads_only_atx_headings_of_little_indent() {
        let diff = "@@ -1,5 +1 @@\n-   # Three   \n-\t# Tab\n-- # Item\n-> # Quote\n+x\n";
        let out = read(diff, "y");
        assert_eq!(evidence(&out, SignalKind::RemovedHeading), ["Three"]);
    }

    #[test]
    fn equal_lines_of_a_changed_block_are_matched_in_order() {
        let out = analyze(
            "a\nb\nOld API is deprecated.",
            "a\nX\nOld API is deprecated.\nNew one is deprecated too.",
        );
        assert_eq!((out.lines_added, out.lines_removed), (2, 1));
        assert_eq!(
            evidence(&out, SignalKind::Deprecation),
            ["New one is deprecated too."]
        );
        let out = analyze("a\nb\nkeep\ngone", "a\nX\nkeep");
        assert_eq!((out.lines_added, out.lines_removed), (1, 2));
        assert_eq!(out.diff, DiffState::Complete);
    }

    /// Whatever the missing final newline does to the stored diff, the counts are those of
    /// a diff of the two texts with one on both sides.
    #[test]
    fn line_counts_ignore_the_missing_final_newline() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below) as usize
        };
        const LINES: [&str; 6] = ["a", "b", "keep", "gone", "", "x y"];
        for _ in 0..3000 {
            let old: Vec<&str> = (0..random(24)).map(|_| LINES[random(6)]).collect();
            let mut new = old.clone();
            for _ in 0..=random(4) {
                let at = random(new.len() as u64 + 1);
                match random(3) {
                    0 => new.insert(at, LINES[random(6)]),
                    1 if at < new.len() => drop(new.remove(at)),
                    _ if at < new.len() => new[at] = LINES[random(6)],
                    _ => new.push(LINES[random(6)]),
                }
            }
            // Stored content has neither a trailing blank line nor a final newline.
            let stored = |lines: &[&str]| lines.join("\n").trim_end().to_string();
            let (old, new) = (stored(&old), stored(&new));
            let terminated = |text: &str| {
                text.lines()
                    .map(|line| format!("{line}\n"))
                    .collect::<String>()
            };
            let (before, after) = (terminated(&old), terminated(&new));
            let ideal = similar::TextDiff::from_lines(&before, &after);
            let count = |tag| ideal.iter_all_changes().filter(|c| c.tag() == tag).count();

            let out = analyze(&old, &new);

            assert_eq!(out.diff, DiffState::Complete, "{old:?} {new:?}");
            let current: Vec<&str> = new.lines().collect();
            let rebuilt = Versions::rebuild(&current, &hunks(&unified_diff(&old, &new)));
            assert_eq!(rebuilt.unwrap().old, old, "{old:?} {new:?}");
            assert_eq!(
                (out.lines_added, out.lines_removed),
                (
                    count(similar::ChangeTag::Insert),
                    count(similar::ChangeTag::Delete)
                ),
                "{old:?} {new:?}"
            );
        }
    }

    #[test]
    fn the_largest_stored_block_is_matched_quickly() {
        let side = |tag: &str| (0..5000).map(|i| format!("{tag}{i}\n")).collect::<String>();
        let diff = format!(
            "@@ -1,5000 +1,5000 @@\n{}{}",
            side("-o").replace("\no", "\n-o"),
            side("+n").replace("\nn", "\n+n")
        );
        let started = std::time::Instant::now();
        let out = read(&diff, side("n").trim_end());
        assert_eq!((out.lines_added, out.lines_removed), (5000, 5000));
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }

    #[test]
    fn a_wrapped_code_span_keeps_each_part_on_its_line() {
        let old = "see `run\n";
        let new = "see `run\nthe deprecated` flag\n";
        assert_eq!(deprecations(old, new), ["the deprecated` flag"]);
        let quoted = "> a `b\n> sunset` c\n";
        assert_eq!(deprecations("> a `b\n", quoted), ["> sunset` c"]);
        let later = "intro\n\nsee `run\nthe deprecated` flag\n";
        assert_eq!(
            deprecations("intro\n\nsee `run\n", later),
            ["the deprecated` flag"]
        );
        assert_eq!(
            deprecations("x\n", "It `was` removed.\n"),
            ["It `was` removed."]
        );
    }

    #[test]
    fn unspaced_letters_are_never_part_of_a_candidate() {
        assert_eq!(code("`设置max_pages`\n", "修改max_pages\n"), NONE);
        assert_eq!(code("```\n设置max_pages\n```\n", "x\n"), ["max_pages"]);
        assert_eq!(code("`配置项`\n", "x\n"), NONE);
    }

    #[test]
    fn every_range_of_the_unspaced_scripts_is_known() {
        // One letter or digit of each range, listed from the Unicode data and not from the
        // table: a range the table loses is noticed.
        for ch in "\u{16FF0}\u{0E01}\u{0E40}\u{1100}\u{3005}\u{3021}\u{3031}\u{3038}\u{3041}\u{309D}\u{30FC}\u{3131}\u{3192}\u{31F0}\u{3220}\u{3280}\u{3400}\u{4E00}\u{A960}\u{AC00}\u{D7B0}\u{D7CB}\u{F900}\u{FA70}\u{FF66}\u{FFC2}\u{FFCA}\u{FFD2}\u{FFDA}\u{16FE3}\u{1AFF0}\u{1AFF5}\u{1AFFD}\u{1B000}\u{1B132}\u{1B150}\u{1B155}\u{1B164}\u{1D360}\u{20000}\u{2A700}\u{2B820}\u{2CEB0}\u{2EBF0}\u{2F800}\u{30000}\u{31350}".chars() {
            let new = format!("{ch}max_pages{ch}\n");
            assert_eq!(code("`max_pages`\n", &new), NONE, "{ch:?}");
        }
        // The size of the whole table, so that no range loses or gains a character unseen.
        let size: u32 = UNSPACED
            .iter()
            .map(|&(first, last)| u32::from(last) - u32::from(first) + 1)
            .sum();
        assert_eq!(size, 115522);
        // Katakana's prolonged sound mark, the iteration mark and ideographic zero.
        for ch in ['\u{30FC}', '\u{FF70}', '\u{3005}', '\u{3007}'] {
            assert_eq!(
                code("`max_pages`\n", &format!("{ch}max_pages\n")),
                NONE,
                "{ch:?}"
            );
        }
    }

    #[test]
    fn headings_that_differ_only_in_case_or_spacing_are_one() {
        let out = analyze("# Foo bar\n\nx\n\n## foo  Bar\n", "x\n");
        let signal = &out.signals[0];
        assert_eq!(
            (signal.total, &signal.evidence[..]),
            (1, &["Foo bar".to_string()][..])
        );
        let many: String = (10..22).map(|i| format!("# Part {i}\n\n")).collect();
        let signal = &analyze(&many, "x\n").signals[0];
        assert_eq!((signal.total, signal.evidence.len()), (12, 10));
        assert_eq!(signal.evidence[0], "Part 10");
    }

    #[test]
    fn html_blocks_are_read_best_effort() {
        for new in [
            "<style>\n.deprecated { }\n</style>\n",
            "<SCRIPT type=\"a>b\">\nvar deprecated;\n</Script>\n",
            "<script>\nvar a = '<b>';\n// deprecated\n</script>\n",
            "<script>\ndeprecated\n",
            "<div>was&#32;removed</div>\n",
        ] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
        for new in [
            "<div>was&nbsp;removed</div>\n",
            "<script>\nx\n</script> deprecated\n",
            "<styles>deprecated</styles>\n",
            "<div><style>x</style> deprecated <style>y</style></div>\n",
        ] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new:?}");
        }
        for (html, text) in [
            ("a&amp;b&nbsp;c&lt;", "a&b c&lt;"),
            ("&amp;nbsp;", "&nbsp;"),
            ("<style>\nx\n</style>y", " \n\n y"),
            ("a</script>b", "a b"),
            ("<STYLE>x</Style>y", "  y"),
        ] {
            assert_eq!(strip_markup(html), text, "{html:?}");
        }
    }

    #[test]
    fn a_change_on_the_first_line_is_placed_there_whatever_the_header_says() {
        let old = "x\na\na\ngone\na\na\nb";
        let new = "a\na\na\nkeep\ngone\na\na\nb";
        assert_eq!(analyze(old, new).diff, DiffState::Complete);
        let out = read("@@ -1,2 +2,1 @@\n-gone\n kept\n", "kept");
        assert_eq!(out.diff, DiffState::Complete);
    }

    #[test]
    fn a_digit_joins_a_name_like_a_letter() {
        let old = "Read `conf.toml`.\n";
        for new in ["2conf.toml\n", "conf.toml.2\n", "2-conf.toml\n"] {
            assert_eq!(code(old, new), ["conf.toml"], "{new}");
        }
        assert_eq!(
            deprecations("x\n", "2deprecated deprecated2 _sunset_x\n"),
            NONE
        );
    }

    #[test]
    fn dashes_further_down_are_no_frontmatter() {
        let old = "x\n\n---\ntitle: a\n# Gone\n---\n";
        assert_eq!(headings(old, "x\n"), ["Gone"]);
    }

    #[test]
    fn a_cut_or_unfitting_diff_reads_no_setext_heading() {
        let diff = unified_diff("Title\n===\n\ny\n", "y\n");
        let out = super::analyze(&diff, "Other.\n");
        assert_eq!(out.diff, DiffState::Unmatched);
        assert_eq!(evidence(&out, SignalKind::RemovedHeading), NONE);
    }

    #[test]
    fn leading_punctuation_is_no_part_of_a_name() {
        let old = "Call `app(a).listen(80)`.\n";
        assert_eq!(code(old, "Call `server.listen(80)`.\n"), ["app"]);
        assert_eq!(code("`Vec::<T>::new()`\n", "`Vec::new()`\n"), NONE);
        assert_eq!(code("`{base}/users`\n", "`https://x.io/users`\n"), NONE);
        assert_eq!(code("Edit `.env`.\n", "Edit the env file.\n"), NONE);
        assert_eq!(code("Edit `.env`.\n", "Edit it.\n"), ["env"]);
        assert_eq!(code("Run `./run.sh`.\n", "Run it.\n"), ["run.sh"]);
        assert_eq!(code("Run `./run.sh`.\n", "bash run.sh\n"), NONE);
        assert_eq!(code("`../x`\n", "gone\n"), NONE);
        assert_eq!(code("`@scope/pkg`\n", "gone\n"), ["scope/pkg"]);
        assert_eq!(code("`@scope/pkg`\n", "@scope/pkg\n"), NONE);
        assert_eq!(
            code("`::sync_all` `--dry-run`\n", "gone\n"),
            ["--dry-run", "sync_all"]
        );
    }

    #[test]
    fn only_the_known_inline_tags_join_words() {
        for tag in "a abbr acronym b bdi bdo big cite code data del dfn em font i ins kbd mark \
                    nobr q s samp small span strike strong sub sup time tt u var wbr"
            .split_whitespace()
        {
            let html = format!("a<{}>b</{tag} >c", tag.to_uppercase());
            assert_eq!(strip_markup(&html), "abc", "{tag}");
        }
        for tag in [
            "br", "center", "legend", "menu", "hgroup", "search", "my-el", "a-x", "x:y", "div",
        ] {
            assert_eq!(strip_markup(&format!("a<{tag}>b")), "a b", "{tag}");
        }
        assert_eq!(strip_markup("a<br/>b<span\nclass=x>c"), "a b\nc");
        assert_eq!(strip_markup("a<!-- <div> -->b"), "ab");
        assert_eq!(deprecations("x\n", "was<center>removed\n").len(), 1);
    }

    #[test]
    fn a_fallback_takes_no_name_from_a_code_block() {
        let diff =
            "@@ -1,4 +1,1 @@\n--     old_name\n->     quoted_name\n-1.     listed_name\n-`span_name`\n+x\n";
        let out = read(diff, "zzz");
        assert_eq!(out.diff, DiffState::Unmatched);
        assert_eq!(evidence(&out, SignalKind::RemovedCode), ["span_name"]);
    }

    #[test]
    fn a_long_line_is_cut_around_its_phrase() {
        let one = |new: String| {
            let mut found = deprecations("x\n", &format!("{new}\n"));
            assert_eq!(found.len(), 1, "{new}");
            let found = found.remove(0);
            assert!(found.chars().count() <= 120, "{found}");
            found
        };
        let (a, b) = ("é".repeat(200), "ü".repeat(200));

        let end = one(format!("{a} was removed"));
        assert_eq!(end, format!("…{} was removed", "é".repeat(107)));
        let start = one(format!("was removed {a}"));
        assert_eq!(start, format!("was removed {}…", "é".repeat(107)));
        let middle = one(format!("{a} Was  Removed {b}"));
        assert_eq!(middle.chars().count(), 120);
        assert!(middle.starts_with('…') && middle.ends_with('…'), "{middle}");
        assert!(middle.contains("é Was Removed ü"), "{middle}");
        // Each side is cut only where it has to be, and both alike.
        for (before, after, kept) in [
            (11, 200, (11, 95)),
            (107, 200, (107, 0)),
            (108, 200, (52, 53)),
            (200, 108, (52, 53)),
            (200, 107, (0, 107)),
        ] {
            let line = |b, a| format!("{} was removed {}", "é".repeat(b), "ü".repeat(a));
            let cut = one(line(before, after));
            let whole = line(kept.0, kept.1);
            let whole = whole.trim();
            let expected = match (kept.0 < before, kept.1 < after) {
                (true, true) => format!("…{whole}…"),
                (true, false) => format!("…{whole}"),
                _ => format!("{whole}…"),
            };
            assert_eq!(cut, expected, "{before} {after}");
        }
        // The marks of a code span are not its text.
        let code = one(format!("`was removed` {a}"));
        assert_eq!(code, format!("was removed {}…", "é".repeat(107)));
        // Markup or a long run of spaces inside the phrase: the plain text is cut.
        for inside in [
            " <b>removed</b>".to_string(),
            format!("{}removed", " ".repeat(150)),
        ] {
            let cut = one(format!("{a} was{inside}"));
            assert_eq!(cut, format!("…{} was removed", "é".repeat(107)));
        }
        assert_eq!(one(format!("was{}removed", " ".repeat(150))), "was removed");
        // Characters that grow when lower-cased move nothing.
        let dotted = one(format!("{} sunset {b}", "İ".repeat(200)));
        assert!(dotted.contains("İ sunset ü"), "{dotted}");
        // A phrase in a comment or a link's address is not the one the line says.
        let hidden = one(format!("<!-- sunset --> {a} sunset {b}"));
        assert!(hidden.contains("é sunset ü"), "{hidden}");
        // The occurrence that is a whole word, of the phrase that is news.
        let old = "deprecated\n";
        let line = format!("deprecated unsunset {a} sunset {b}");
        let found = deprecations(old, &format!("{line}\n"));
        assert!(found[0].contains("é sunset ü"), "{found:?}");
        assert_eq!(
            one("short <b>was</b> removed".into()),
            "short <b>was</b> removed"
        );
    }

    #[test]
    fn unspaced_letters_do_not_make_a_phrase_part_of_a_longer_word() {
        for new in ["该选项已deprecated。\n", "sunsetは\n", "ใช้deprecated\n"] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new}");
        }
        assert_eq!(deprecations("x\n", "édeprecated 2sunset sunset_\n"), NONE);
    }

    #[test]
    fn evidence_is_cut_only_past_the_limit_and_never_through_its_phrase() {
        let exact = format!("<b>was removed</b> {}", "é".repeat(101));
        assert_eq!(exact.chars().count(), 120);
        assert_eq!(deprecations("x\n", &format!("{exact}\n")), [exact.as_str()]);
        // A phrase that starts before the cut and ends after it.
        let across = format!("{} was removed {}\n", "é".repeat(114), "ü".repeat(200));
        let found = deprecations("x\n", &across);
        assert!(found[0].contains(" was removed "), "{found:?}");
        // One that ends where the cut would be.
        let last = format!("{} was removed {}\n", "é".repeat(108), "ü".repeat(50));
        let found = deprecations("x\n", &last);
        let kept = format!("…{} was removed {}", "é".repeat(56), "ü".repeat(50));
        assert_eq!(found, [kept]);
        // A longer line whose plain text just fits is not cut.
        let plain = format!("was removed {}", "é".repeat(108));
        assert_eq!(plain.chars().count(), 120);
        let marked = format!("{}\n", plain.replace("was removed", "<b>was removed</b>"));
        assert_eq!(deprecations("x\n", &marked), [plain]);
        // Names and headings keep their start.
        let long = "é".repeat(200);
        let out = analyze(&format!("# {long}\n\n`a_{long}`\n"), "gone\n");
        for signal in &out.signals {
            assert_eq!(signal.evidence[0].chars().count(), 120, "{:?}", signal.kind);
        }
        assert_eq!(out.signals.len(), 2);
    }

    #[test]
    fn a_self_closing_inline_tag_joins_words() {
        assert_eq!(strip_markup("a<b/>c<wbr />d"), "acd");
    }

    #[test]
    fn names_are_looked_for_in_the_source_markup_included() {
        for new in ["foo_<wbr>bar\n", "foo&#95;bar\n"] {
            assert_eq!(code("`foo_bar`\n", new), ["foo_bar"], "{new}");
        }
        assert_eq!(code("`foo_bar`\n", "<!-- foo_bar -->\n"), NONE);
    }

    #[test]
    fn struck_through_headings_and_table_cells_are_read_as_gfm() {
        assert_eq!(headings("## ~~Foo~~\n", "## Foo\n"), NONE);
        let table = "| a | b |\n|---|---|\n| _private | x_ |\n";
        assert_eq!(code("`_private`\n", table), NONE);
        // Cells are separate words, and each row keeps its line.
        let head = "| a | b |\n|---|---|\n";
        let split = format!("{head}| was | removed |\n");
        assert_eq!(deprecations("x\n", &split), NONE);
        let rows = format!("{head}| 1 | 2 |\n| `old` | is deprecated |\n");
        assert_eq!(
            deprecations(&format!("{head}| 1 | 2 |\n"), &rows),
            ["| `old` | is deprecated |"]
        );
        // A task's box is no text.
        let task = format!("- [x] was removed {}\n", "é".repeat(200));
        let found = deprecations("x\n", &task);
        assert!(found[0].starts_with("was removed é"), "{found:?}");
        let diff = "@@ -1,1 +1,1 @@\n-| `gone_name` | was removed |\n+| was | removed |\n";
        let out = read(diff, "zzz");
        assert_eq!(evidence(&out, SignalKind::RemovedCode), ["gone_name"]);
        assert_eq!(evidence(&out, SignalKind::Deprecation), NONE);
    }

    #[test]
    fn a_name_that_fails_once_is_tried_again() {
        let names: BTreeSet<String> = ["b/c", "a/b/c"].map(String::from).into();
        assert_eq!(unnamed(names.clone(), "xa/b/c\n"), ["a/b/c".into()].into());
        assert_eq!(
            unnamed(names.clone(), "xb/c b/c\n"),
            ["a/b/c".into()].into()
        );
        assert_eq!(unnamed(names, "xa/b/c a/b/c\n"), BTreeSet::new());
        // Inside a longer match, what precedes a shorter name is known from it.
        let nested: BTreeSet<String> = ["a", "-a-a", "a-a", "q/-a-a"].map(String::from).into();
        assert_eq!(
            unnamed(nested.clone(), "xq/-a-a\n"),
            ["a", "q/-a-a"].map(String::from).into()
        );
        assert_eq!(unnamed(nested.clone(), "xq-a-a\n"), nested);
    }

    #[test]
    fn a_found_name_is_passed_over_once() {
        let names: Vec<String> = (0..9).map(|n| format!("a{}", "/a".repeat(n))).collect();
        let mut states = automaton(&names);
        let end_of = |states: &[State], name: u32| {
            let at = states.iter().position(|state| state.ends == name);
            at.expect("a state for each name")
        };
        let mut named = vec![true; names.len()];
        named[2] = false;
        let (longest, open) = (end_of(&states, 8), end_of(&states, 2));

        assert_eq!(unsettled(&mut states, &named, longest), open);

        // Each one on the way now leads straight to the name still looked for.
        for name in 3..9 {
            let at = end_of(&states, name);
            assert_eq!(states[at].shorter as usize, open, "{name}");
        }
        named[2] = true;
        assert_eq!(unsettled(&mut states, &named, longest), 0);
    }

    #[test]
    fn nested_names_cost_no_more_than_their_text() {
        let started = std::time::Instant::now();
        // Each one found at its first chance.
        let found: BTreeSet<String> = (1..=2000).map(|n| format!("a{}", "/a".repeat(n))).collect();
        assert_eq!(unnamed(found, &"a/".repeat(4_000_000)), BTreeSet::new());
        // None ever found: each starts inside a word, wherever it ends.
        let lost: BTreeSet<String> = (1..=2000)
            .map(|n| format!("a{}", "/aa".repeat(n)))
            .collect();
        assert_eq!(unnamed(lost, &"aa/".repeat(400_000)).len(), 2000);
        let took = started.elapsed();
        assert!(took.as_secs() < 30, "{took:?}");
    }

    #[test]
    fn a_call_is_a_parenthesis_directly_after_the_name() {
        for span in ["total-(x)", "sum/(n)", "x?yes:(no)", "foo.(x)"] {
            assert_eq!(code(&format!("`{span}`\n"), "gone\n"), NONE, "{span}");
        }
        for (span, name) in [
            ("name()", "name"),
            ("a.name(", "a.name"),
            ("obj.method(", "obj.method"),
            (".then(x)", "then"),
        ] {
            assert_eq!(code(&format!("`x {span}`\n"), "gone\n"), [name], "{span}");
        }
    }

    #[test]
    fn a_neighbour_joins_a_name_only_as_the_spec_says() {
        for new in ["x_-foo_bar\n", "foo_bar-_x\n", "foo_bar/x\n", "x/foo_bar\n"] {
            assert_eq!(code("`foo_bar`\n", new), NONE, "{new}");
        }
        // Every neighbour at distance one and two; 中 is no letter here, "" the end.
        let letters_and_digits = ["q", "é", "7"];
        let every = [
            "q", "é", "7", "_", "-", ".", ":", "/", "$", "(", ",", " ", "\n", "中", "",
        ];
        for near in every {
            for far in every {
                if near.is_empty() && !far.is_empty() {
                    continue;
                }
                let word = letters_and_digits.contains(&near) || near == "_";
                // Before: "no letter, digit or `_` directly before", and "not preceded
                // by a letter or digit plus `-`".
                let cut_off = near == "-" && letters_and_digits.contains(&far);
                let before = format!("{far}{near}");
                assert_eq!(may_start(&before), !(word || cut_off), "before {before:?}");
                // After: the same directly, and "not continued by `-`, `.` or `:` plus a
                // letter or digit".
                let goes_on = ["-", ".", ":"].contains(&near) && letters_and_digits.contains(&far);
                let after = format!("{near}{far}");
                assert_eq!(may_end(&after), !(word || goes_on), "after {after:?}");
            }
        }
    }

    #[test]
    fn a_cut_diff_counts_its_stored_part_by_the_rule_of_a_whole_one() {
        let old = "</div>\n</div>";
        let new = format!("text\n</div>\n{}\n</div>\ntext", "x".repeat(70_000));
        let out = analyze(old, &new);
        assert_eq!(out.diff, DiffState::Truncated);
        // The stored part removes both lines and adds `text` and one of them back.
        assert_eq!((out.lines_added, out.lines_removed), (1, 1));
    }

    #[test]
    fn markup_ends_where_commonmark_ends_it() {
        for (html, text) in [
            // `<!-->` and `<!--->` are whole, empty comments.
            ("a<!-->b", "ab"),
            ("a<!--->b", "ab"),
            ("a<!-->", "a"),
            ("a<!--->", "a"),
            ("a<!-->b<!-- x -->c", "abc"),
            ("a<!--->b<!-- x -->c", "abc"),
            ("<div>\n<!-->\nb\n<!-- x -->\n</div>", " \n\nb\n\n "),
            ("<!--->\nb -->", "\nb -->"),
            // A declaration ends at its first `>`, quoted or not.
            ("a<!D q=\">\">b", "a\">b"),
            ("a<!D <x>b", "ab"),
            // Processing instructions and CDATA sections end at their own marks.
            ("a<?x > y ?>b", "ab"),
            ("a<??>b", "ab"),
            ("a<?>b", "a<?>b"),
            ("a<![CDATA[ > ]] ]]>b", "ab"),
            ("a<?x>\n<br>", "a<?x>\n<br>"),
            ("a<![CDATA[x>b", "a<![CDATA[x>b"),
            // Any other `<!` is a comment up to `>`, as in browsers.
            ("a<!>b", "ab"),
            ("a<!1 <x>b", "ab"),
            ("a<! x=\">\">b", "a\">b"),
            ("a<![if x]>b", "ab"),
        ] {
            assert_eq!(strip_markup(html), text, "{html:?}");
        }
        for new in [
            "It was <!--> removed\n",
            "It was <!---> removed\n",
            "<div>\n<!-->\nIt was removed\n<!-- x -->\n</div>\n",
            // The parser leaves this one as text inside a paragraph.
            "a <![CDATA[ ]] deprecated ]]> b\n",
        ] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new:?}");
        }
        for new in [
            "a <?x deprecated ?> b\n",
            "<div><![CDATA[>deprecated]]></div>\n",
        ] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
    }

    #[test]
    fn the_spec_lists_the_inline_tags_the_code_knows() {
        let spec = include_str!("../../Docs/SPEC.md");
        let (_, after) = spec
            .split_once("every tag but the inline ones (`")
            .expect("the list in SPEC.md");
        let (list, _) = after.split_once('`').expect("its end");
        assert_eq!(list.split_whitespace().collect::<Vec<_>>(), INLINE);
    }

    #[test]
    fn white_space_written_as_an_entity_separates_words_on_its_line() {
        for entity in ["&#10;", "&#13;", "&#x0A;", "&NewLine;", "&Tab;", "&nbsp;"] {
            for (before, after) in [("", ""), ("plain\n", "\nplain"), ("- [", "](/x)")] {
                let line = |word: &str| format!("{before}{word}{after}\n");
                let apart = line(&format!("Run it. sun{entity}set"));
                assert_eq!(deprecations("x\n", &apart), NONE, "{apart:?}");
                let phrase = line(&format!("was{entity}removed"));
                assert_eq!(deprecations("x\n", &phrase).len(), 1, "{phrase:?}");
            }
        }
        // In code it is no entity.
        assert_eq!(deprecations("x\n", "`was&#10;removed`\n"), NONE);
    }

    #[test]
    fn a_diff_is_complete_up_to_64_kb() {
        // Written out, not taken from the constant. One ASCII character a byte.
        let diff = |n: usize| unified_diff("x\n", &"y".repeat(n));
        let header = diff(1).len() - 1;
        assert_eq!(diff(65_536 - header).len(), 65_536);
        let state = |n: usize| analyze("x\n", &"y".repeat(n)).diff;
        assert_eq!(state(65_536 - header), DiffState::Complete);
        assert_eq!(state(65_537 - header), DiffState::Truncated);
    }

    #[test]
    fn a_phrase_wrapped_over_two_lines_is_missed() {
        for new in ["It was\nremoved.\n", "<div>\nIt was\nremoved.\n</div>\n"] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
    }

    #[test]
    fn code_and_headings_written_as_html_are_not_read() {
        let old = "<h2>Old title</h2>\n\nUse <code>old_name</code>.\n\n<pre>\nold_name\n</pre>\n";
        assert!(analyze(old, "x\n").signals.is_empty());
    }

    /// Distinct, sorted, counted before the cuts, and at most 10 of at most 120 characters:
    /// for each kind on its own.
    #[test]
    fn every_kind_lists_its_evidence_by_the_same_rules() {
        let as_code = |item: &str| format!("- `{item}`\n");
        let as_heading = |item: &str| format!("# {item}\n\n");
        let as_notice = |item: &str| format!("{item} sunset\n");
        type Line<'a> = &'a dyn Fn(&str) -> String;
        let kinds: [(SignalKind, Line, &str); 3] = [
            (SignalKind::RemovedCode, &as_code, ""),
            (SignalKind::RemovedHeading, &as_heading, ""),
            (SignalKind::Deprecation, &as_notice, " sunset"),
        ];
        for (kind, line, end) in kinds {
            let read = |items: &[String]| {
                let page: String = items.iter().map(|item| line(item)).collect();
                let out = if kind == SignalKind::Deprecation {
                    analyze("x\n", &page)
                } else {
                    analyze(&page, "x\n")
                };
                assert_eq!(out.signals.len(), 1, "{kind:?}");
                assert_eq!(out.signals[0].kind, kind);
                (out.signals[0].total, out.signals[0].evidence.clone())
            };
            let item = |i: usize| format!("n_{i}");

            // Twelve, last first, each of them twice.
            let items: Vec<_> = (10..22).rev().flat_map(|i| [item(i), item(i)]).collect();
            let first: Vec<_> = (10..20).map(|i| format!("n_{i}{end}")).collect();
            assert_eq!(read(&items), (12, first), "{kind:?}");

            // One item twice is one, and says so in the count too.
            assert_eq!(read(&[item(1), item(1)]), (1, vec![format!("n_1{end}")]));

            // Two that differ only past the cut are two, shown as one.
            let long = |last: &str| format!("sunset_{}{last}", "a".repeat(200));
            let (total, evidence) = match kind {
                SignalKind::Deprecation => {
                    let tail = |last: &str| format!("sunset {}{last}", "a".repeat(200));
                    read(&[tail("b"), tail("c")])
                }
                _ => read(&[long("b"), long("c")]),
            };
            assert_eq!((total, evidence.len()), (2, 1), "{kind:?}");
            assert_eq!(evidence[0].chars().count(), 120, "{kind:?}");
        }
    }

    #[test]
    fn a_deprecation_line_added_twice_counts_once() {
        let out = analyze("x\n", "- It was removed.\n\ny\n\n  - It was removed.\n");
        assert_eq!(out.lines_added, 5);
        let signal = &out.signals[0];
        assert_eq!(
            (signal.total, &signal.evidence[..]),
            (1, &["- It was removed.".to_string()][..])
        );
    }

    #[test]
    fn headings_that_differ_only_in_case_or_invisible_characters_are_one() {
        for (old, new) in [
            // Greek has two small sigmas for one capital, by where in the word it stands.
            ("ΟΡΟΣ API", "Ορος API"),
            ("ΟΡΟΣ API", "οροσ api"),
            ("Übersicht", "ÜBERSICHT"),
            ("Straße", "STRASSE"),
            ("Straße", "STRA\u{1e9e}E"),
            ("Set up", "Setup"),
            ("Set\u{3000}up", "Set up"),
            ("Setup", "Set&#8203;up"),
            ("Setup", "Set\u{200b}up"),
            ("Setup ❤\u{fe0f}", "Setup ❤"),
        ] {
            for (old, new) in [(old, new), (new, old)] {
                let page = |title: &str| format!("## {title}\n\nx\n");
                assert_eq!(headings(&page(old), &page(new)), NONE, "{old:?} {new:?}");
            }
        }
        for other in ["Ubersicht", "U\u{308}bersicht"] {
            let new = format!("# {other}\n\nx\n");
            assert_eq!(headings("# Übersicht\n\nx\n", &new), ["Übersicht"]);
        }
        assert_eq!(headings("# İzmir\n\nx\n", "# izmir\n\nx\n"), ["İzmir"]);
        for empty in ["&#8203;", "\u{200b}", "&nbsp;", "&shy; &zwj;"] {
            assert_eq!(
                headings(&format!("# {empty}\n\nx\n"), "x\n"),
                NONE,
                "{empty}"
            );
        }
    }

    #[test]
    fn phrases_are_ascii_words_whatever_stands_next_to_them() {
        for new in [
            // Letters, a letter that lower-cases to two characters, a combining mark.
            "Иsunset\n",
            "İsunset\n",
            "sunsetİ\n",
            "sunset\u{301}\n",
            "resume\u{301}sunset\n",
            // The Kelvin sign is no K, the long s no s.
            "brea\u{212a}ing change\n",
            "\u{17f}unset\n",
            // An invisible character does not end a word.
            "un\u{ad}deprecated\n",
            "sunset&#8203;s\n",
        ] {
            assert_eq!(deprecations("x\n", new), NONE, "{new:?}");
        }
        for new in [
            "«sunset»\n",
            "—SUNSET…\n",
            "sun&shy;set\n",
            "was\u{3000}removed\n",
            "was\u{85}removed\n",
        ] {
            assert_eq!(deprecations("x\n", new).len(), 1, "{new:?}");
        }
        assert_eq!(deprecations("x\n", "\u{3000}sunset\u{3000}\n"), ["sunset"]);
        // What is cut keeps its characters, but for those nobody sees.
        let long = format!("{}İ\u{200b}ẞ was\u{3000}Removed\n", "é".repeat(200));
        let expected = format!("…{}İẞ was Removed", "é".repeat(105));
        assert_eq!(deprecations("x\n", &long), [expected]);
    }

    #[test]
    fn names_are_made_of_the_letters_and_digits_of_any_spaced_script() {
        let block = |text: &str| code(&format!("```\n{text}\n```\n"), "x\n");
        assert_eq!(block("old class_ x"), ["class_"]);
        assert_eq!(block("old имя_поля x"), ["имя_поля"]);
        assert_eq!(block("old максСтраниц x"), ["максСтраниц"]);
        assert_eq!(block("old страниц x"), NONE);
        // A combining mark belongs to the letter before it, from the first to the last.
        assert!(joins('\u{300}') && joins('\u{36f}') && !joins('\u{2ff}'));
        assert_eq!(block("old gro\u{308}ße_max x"), ["gro\u{308}ße_max"]);
        assert_eq!(code("`max_page`\n", "max_page\u{301}\n"), ["max_page"]);
        assert_eq!(code("`max_page`\n", "e\u{301}max_page\n"), ["max_page"]);
        // Only the ASCII parenthesis makes a call.
        assert_eq!(block("old load（x）"), NONE);
        assert_eq!(code("`\u{3000}verbose\u{a0}`\n", "x\n"), ["verbose"]);
        assert_eq!(code("`max_page`\n", "e\u{301}-max_page\n"), ["max_page"]);
        assert_eq!(code("`max_page`\n", "max_page-é\n"), ["max_page"]);
        // Written with other characters it is another name.
        let (one, two) = ("caf\u{e9}_max", "cafe\u{301}_max");
        assert_eq!(code(&format!("`{one}`\n"), &format!("{two}\n")), [one]);
        assert_eq!(code("`max_page`\n", "max\u{200b}_page\n"), ["max_page"]);
        for new in ["«max_page»\n", "max_page。\n", "max_page\u{a0}x\n"] {
            assert_eq!(code("`max_page`\n", new), NONE, "{new:?}");
        }
    }

    #[test]
    fn markup_is_ascii() {
        for (html, text) in [
            // Characters that change their length or become ASCII when lower-cased.
            ("İ<SCRIPT>x</Script>y", "İ  y"),
            ("a<mar\u{212a}>b", "a b"),
            ("a<é>b", "a<é>b"),
            ("a＜b＞c", "a＜b＞c"),
        ] {
            assert_eq!(strip_markup(html), text, "{html:?}");
        }
        // A line read alone loses its spaces and tabs, and no other white space.
        let out = read(
            "@@ -1,2 +1,3 @@\n-\u{a0}# Title\n-＃ Title\n+\u{a0}```sunset\n",
            "y",
        );
        assert_eq!(evidence(&out, SignalKind::RemovedHeading), NONE);
        assert_eq!(evidence(&out, SignalKind::Deprecation), ["```sunset"]);
        let out = read("@@ -1 +1 @@\n-x\n+ \t ```sunset\n", "y");
        assert_eq!(evidence(&out, SignalKind::Deprecation), NONE);
    }
}
