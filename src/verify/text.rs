//! Pull quotes out of a Markdown document, and reduce both a quote and a Page to the same
//! plain text so that they can be compared literally.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use pulldown_cmark::{
    BrokenLink, CodeBlockKind, CowStr, Event, Options, Parser, RefDefs, Tag, TagEnd,
};

use crate::ingest::normalize::{split_yaml_frontmatter, strip_bom};
use crate::ingest::safety::{sanitize_covert_chars, SafetyLevel, SafetyReport};

/// One quote of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// The quoted words, without their Markdown syntax.
    pub text: String,
    /// `text` with its tags set apart as words of their own: what is compared.
    pub words: String,
    /// All of the text they were written as, less the quote's own `>` markers; `None` where
    /// it cannot be taken whole.
    pub source: Option<String>,
}

/// One step through a Markdown document with its syntax removed.
enum Piece<'a> {
    Prose(&'a str),
    /// Code: its text counts, the quote marks in it do not.
    Code(&'a str),
    Boundary,
    QuoteStart,
    QuoteEnd,
    Tag(HtmlTag<'a>),
    /// The title of the link or image that starts here, as one word.
    Title(String),
    /// Bytes with a comment mark that are not shown: a comment, or syntax that holds one.
    Hidden,
}

/// An HTML tag, or what only looks like one (`<Note>`, `Vec<String>`).
struct HtmlTag<'a> {
    raw: &'a str,
    /// In lower case.
    name: String,
}

impl<'a> HtmlTag<'a> {
    /// The tag that the Markdown parser found; `None` for its other inline HTML: comments,
    /// declarations and processing instructions.
    fn of(raw: &'a str) -> Option<Self> {
        let name: String = raw
            .trim_start_matches(['<', '/'])
            .chars()
            .take_while(|&c| c.is_ascii_alphanumeric() || c == '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        (!name.is_empty()).then_some(Self { raw, name })
    }

    fn closes(&self) -> bool {
        self.raw.starts_with("</")
    }

    /// Whether it starts an element that has content.
    fn opens(&self) -> bool {
        !self.closes() && !self.raw.ends_with("/>")
    }

    /// Whether it separates the words on either side of it.
    fn is_block(&self) -> bool {
        BLOCK_ELEMENTS.contains(&self.name.as_str())
    }

    /// Whether the text of its element is code.
    fn is_literal(&self) -> bool {
        matches!(self.name.as_str(), "pre" | "code" | "script" | "style")
    }

    /// The tag as one word: its white space held together by a character that is none.
    fn word(&self) -> String {
        one_word(self.raw)
    }
}

/// `text` on one line, its words set apart by single spaces.
pub fn collapsed(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ")
}

fn one_word(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join("\u{1}")
}

/// CommonMark's HTML-block names, `br` and `hgroup`.
#[rustfmt::skip]
const BLOCK_ELEMENTS: &[&str] = &[
    "address", "article", "aside", "base", "basefont", "blockquote", "body", "br", "caption",
    "center", "col", "colgroup", "dd", "details", "dialog", "dir", "div", "dl", "dt",
    "fieldset", "figcaption", "figure", "footer", "form", "frame", "frameset", "h1", "h2",
    "h3", "h4", "h5", "h6", "head", "header", "hgroup", "hr", "html", "iframe", "legend",
    "li", "link", "main", "menu", "menuitem", "nav", "noframes", "ol", "optgroup", "option",
    "p", "param", "pre", "script", "search", "section", "style", "summary", "table", "tbody",
    "td", "textarea", "tfoot", "th", "thead", "title", "tr", "track", "ul",
];

/// Which literal element the tags passed so far leave open. It starts at the tag that opens
/// it, if its own closing tag follows, and ends at the first of those: other tags in it are
/// part of its text.
struct Literal {
    /// Where the last closing tag of each name stands.
    closed: HashMap<String, usize>,
    open: Option<String>,
}

impl Literal {
    /// None is open yet; `tags` are all there will be, each with where it stands.
    fn among<'t>(tags: impl Iterator<Item = (HtmlTag<'t>, usize)>) -> Self {
        let closed = tags
            .filter_map(|(tag, at)| tag.closes().then_some((tag.name, at)))
            .collect();
        Self { closed, open: None }
    }

    fn pass(&mut self, tag: &HtmlTag<'_>, at: usize) {
        match &self.open {
            Some(name) if tag.closes() && *name == tag.name => self.open = None,
            None if tag.is_literal() && tag.opens() && self.closed.get(&tag.name) > Some(&at) => {
                self.open = Some(tag.name.clone());
            }
            _ => {}
        }
    }
}

/// The Markdown that is read: CommonMark with GitHub's extensions.
const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_GFM);

/// The one reading of Markdown that quotes and Pages share, so that both lose the same
/// syntax. Each piece comes with the bytes of `body` it was read from, which are empty for
/// what an HTML block holds. `links` is given for the text of an HTML block:
/// the link definitions of the document around it.
fn walk(body: &str, links: Option<&RefDefs<'_>>, on: &mut dyn FnMut(Piece<'_>, Range<usize>)) {
    let mut defined = |link: BrokenLink<'_>| {
        let known = links?.get(&link.reference).is_some();
        known.then_some((CowStr::from(""), CowStr::from("")))
    };
    let mut events =
        Parser::new_with_broken_link_callback(body, OPTIONS, Some(&mut defined)).into_offset_iter();
    let mut code_block = false;
    // An HTML block arrives line by line.
    let mut html = HtmlBlock::default();
    // How far the parser has shown what `body` says.
    let mut shown = 0;
    while let Some((event, at)) = events.next() {
        if matches!(
            event,
            Event::Text(_) | Event::Code(_) | Event::InlineHtml(_) | Event::Html(_)
        ) {
            let skipped = body.get(shown..at.start);
            if skipped.is_some_and(|text| text.contains(COMMENT)) {
                on(Piece::Hidden, shown..at.start);
            }
            shown = at.end;
        }
        match event {
            Event::Text(text) if code_block => on(Piece::Code(&text), at),
            Event::Text(text) => on(Piece::Prose(&text), at),
            Event::Code(text) => on(Piece::Code(&text), at),
            Event::SoftBreak | Event::HardBreak => on(Piece::Prose("\n"), at),
            Event::InlineHtml(raw) => {
                if raw.contains(COMMENT) {
                    on(Piece::Hidden, at.clone());
                }
                if let Some(tag) = HtmlTag::of(&raw) {
                    on(Piece::Tag(tag), at);
                }
            }
            // `without_html_blocks` leaves none; should one remain, it is not read again.
            Event::Html(line) if links.is_some() => on(Piece::Prose(&line), at),
            Event::Html(line) => html.push(&line, at),
            Event::Rule => on(Piece::Boundary, at),
            Event::Start(Tag::BlockQuote(_)) => on(Piece::QuoteStart, at),
            Event::End(TagEnd::BlockQuote(_)) => on(Piece::QuoteEnd, at),
            Event::Start(Tag::Link { title, .. } | Tag::Image { title, .. })
                if !title.is_empty() =>
            {
                on(Piece::Title(one_word(&format!("\"{title}\""))), at);
            }
            Event::Start(tag) if !is_inline(&tag.to_end()) => {
                code_block |= matches!(tag, Tag::CodeBlock(_));
                on(Piece::Boundary, at);
            }
            Event::End(end) if !is_inline(&end) => {
                if end == TagEnd::HtmlBlock && !html.text.is_empty() {
                    let html = std::mem::take(&mut html);
                    let (markdown, hidden) = without_html_blocks(&html.text);
                    for range in hidden {
                        on(Piece::Hidden, html.source(range));
                    }
                    let links = Some(events.reference_definitions());
                    walk(&markdown, links, &mut |piece, _| {
                        // Where in the block this one is cannot be told: none of it is shown.
                        let hidden = matches!(piece, Piece::Hidden);
                        on(piece, if hidden { at.clone() } else { 0..0 });
                    });
                }
                code_block &= end != TagEnd::CodeBlock;
                on(Piece::Boundary, at);
            }
            _ => {}
        }
    }
    if body[shown..].contains(COMMENT) {
        on(Piece::Hidden, shown..body.len());
    }
}

const COMMENT: &str = "<!--";

/// The text of an HTML block, and where each piece of it starts and was read from.
#[derive(Default)]
struct HtmlBlock {
    text: String,
    sources: Vec<(usize, Range<usize>)>,
}

impl HtmlBlock {
    fn push(&mut self, line: &str, source: Range<usize>) {
        self.sources.push((self.text.len(), source));
        self.text.push_str(line);
    }

    /// The bytes that `text[range]`, a tag or a comment, was read from.
    fn source(&self, range: Range<usize>) -> Range<usize> {
        let place = |at: usize| {
            let next = self.sources.partition_point(|(start, _)| *start <= at);
            let (start, source) = &self.sources[next - 1];
            source.start + at - start
        };
        place(range.start)..place(range.end)
    }
}

fn is_inline(end: &TagEnd) -> bool {
    matches!(
        end,
        TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image
    )
}

/// The text of an HTML block as Markdown with the same tags, links and code, but in which no
/// HTML block starts, so that all of it is read. The Markdown parser finds the tags. Comments
/// go, and the text of a literal element is escaped. With it, the ranges of `block` that are
/// not shown and hold a comment mark.
fn without_html_blocks(block: &str) -> (String, Vec<Range<usize>>) {
    let mut hidden = Vec::new();
    let block = &block.replace('\r', " ");
    // On one line, a list or quote marker inside a tag or a comment does not end it. The
    // backticks and backslashes go because a literal element is found before those in it.
    let line = format!("{NOT_INDENTED}{}", block.replace(['\n', '`', '\\'], " "));
    let tags: Vec<Range<usize>> = Parser::new(&line)
        .into_offset_iter()
        .filter(|(event, _)| matches!(event, Event::InlineHtml(_)))
        .map(|(_, at)| at.start - NOT_INDENTED.len()..at.end - NOT_INDENTED.len())
        .collect();
    let mut literal = Literal::among(
        tags.iter()
            .filter_map(|at| Some((HtmlTag::of(&block[at.clone()])?, at.start))),
    );

    let mut code = code_spans(block).into_iter().peekable();
    let mut out = String::with_capacity(block.len());
    // How far `block` is read.
    let mut from = 0;
    for at in tags {
        while let Some(span) = code.next_if(|span| literal.open.is_none() && span.start < at.start)
        {
            if span.start >= from {
                out.push_str(&block[from..span.end]);
                from = span.end;
            }
        }
        if at.start < from {
            continue;
        }
        let text = &block[from..at.start];
        if literal.open.is_some() {
            push_escaped(&mut out, text);
        } else {
            out.push_str(text);
        }
        from = at.end;
        let raw = block[at.clone()].replace('\n', " ");
        if raw.contains(COMMENT) {
            hidden.push(at.clone());
        }
        let Some(tag) = HtmlTag::of(&raw) else {
            continue;
        };
        literal.pass(&tag, at.start);
        if tag.is_block() && tag.name != "br" {
            out.push_str("\n\n");
        }
        if out.trim_end_matches([' ', '\t']).ends_with('\n') {
            out.push_str(NOT_INDENTED);
        }
        out.push_str(&raw);
    }
    out.push_str(&block[from..]);
    (without_shared_indentation(&out), hidden)
}

/// `text` with each run of lines from one tag to the next moved to the left margin as a
/// whole, so that a list or a fence in it keeps its shape. No `<` is left where it could
/// start an HTML block.
fn without_shared_indentation(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let depth = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let lines: Vec<&str> = text.lines().collect();
    for run in lines.chunk_by(|_, line| !line[depth(line)..].starts_with(NOT_INDENTED)) {
        let filled = run[1..].iter().filter(|line| !line.trim().is_empty());
        let shared = filled.map(|line| depth(line)).min().unwrap_or(0);
        for (at, line) in run.iter().enumerate() {
            let cut = if at == 0 { usize::MAX } else { shared };
            let line = format!(" {}\n", &line[depth(line).min(cut)..]);
            let line = line.replace(" <", &format!(" {NOT_INDENTED}<"));
            out.push_str(&line.replace("\t<", &format!("\t{NOT_INDENTED}<")));
        }
    }
    out
}

/// White space that Markdown takes for text, so that a tag behind it starts no HTML block.
const NOT_INDENTED: &str = "\u{a0}";

/// The code spans of `text`, in order: from each run of backticks to the next as long. They
/// overlap; one that starts inside another is none. Three or more tildes are a fence, too.
fn code_spans(text: &str) -> Vec<Range<usize>> {
    let (mut spans, mut next) = (Vec::new(), HashMap::new());
    let mut rest = text;
    while let Some(last) = rest.rfind(['`', '~']) {
        let mark = text.as_bytes()[last];
        rest = rest[..last].trim_end_matches(char::from(mark));
        let run = rest.len()..last + 1;
        if mark == b'~' && run.len() < 3 {
            continue;
        }
        if let Some(end) = next.insert((mark, run.len()), run.end) {
            spans.push(run.start..end);
        }
    }
    spans.reverse();
    spans
}

/// Append `text` so that Markdown reads it as text, on one line. Entities stay entities.
fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '~' | '<') {
            out.push('\\');
        }
        out.push(if c == '\n' { ' ' } else { c });
    }
}

/// `body` without the blank lines of its closed code fences. CommonMark ends an HTML block at
/// the first of them, and then takes the closing fence for an opening one.
///
/// The Markdown parser finds the fences, in a copy where an empty line comes before each line
/// that could be one: that ends an HTML block, so that all of them are seen, and changes no
/// other. Where a fence is indented like the HTML around it, the copy has indented code.
fn with_whole_fences(body: &str) -> String {
    let mut copy = String::with_capacity(body.len());
    // Where the lines of `copy` start that are left out of the result.
    let mut left_out = HashSet::new();
    for line in body.split_inclusive('\n') {
        if line.contains("```") || line.contains("~~~") {
            let text = line.trim_start_matches([' ', '\t', '>']);
            left_out.insert(copy.len());
            // In a block quote, an empty line has the marker of the quote.
            copy.push_str(&line[..line.len() - text.len()]);
            copy.push('\n');
        }
        copy.push_str(line);
    }
    if left_out.is_empty() {
        return copy;
    }

    // Whether this is in a code block with a fence, the blank lines of the block, and where
    // its text ends.
    let (mut fenced, mut blank, mut text_end) = (None, Vec::new(), 0);
    for (event, at) in Parser::new_ext(&copy, OPTIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                fenced = Some(matches!(kind, CodeBlockKind::Fenced(_)));
            }
            Event::Text(_) if fenced.is_some() => {
                text_end = at.end;
                let mut start = at.start;
                for line in copy[at].split_inclusive('\n') {
                    if line.trim().is_empty() {
                        blank.push(start);
                    }
                    start += line.len();
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                let whole = if fenced.take() == Some(false) {
                    let mut read = at.start;
                    code_spans(&copy[at.clone()])
                        .into_iter()
                        .map(|span| at.start + span.start..at.start + span.end)
                        .filter(|span| {
                            let apart = span.start >= read;
                            read = if apart { span.end } else { read };
                            apart
                        })
                        .collect()
                } else if copy[text_end..at.end].contains(['`', '~']) {
                    vec![at]
                } else {
                    Vec::new()
                };
                let mut whole = whole.into_iter().peekable();
                for line in blank.drain(..) {
                    while whole.next_if(|span| span.end <= line).is_some() {}
                    if whole.peek().is_some_and(|span| span.start <= line) {
                        left_out.insert(copy[..line].rfind('\n').map_or(0, |end| end + 1));
                    }
                }
            }
            _ => {}
        }
    }
    let mut start = 0;
    copy.split_inclusive('\n')
        .filter(|line| {
            start += line.len();
            !left_out.contains(&(start - line.len()))
        })
        .collect()
}

/// Whether one of `ranges`, which are sorted and apart, holds `at`.
fn within<T>(ranges: &[(Range<usize>, T)], at: usize) -> bool {
    let next = ranges.partition_point(|(range, _)| range.end <= at);
    ranges.get(next).is_some_and(|(range, _)| range.start <= at)
}

/// The whole answer as one text, with where its blocks end, its code and its quotes.
#[derive(Default)]
struct Answer {
    text: String,
    /// The byte ranges of `text` that are code, sorted and apart.
    code: Vec<(Range<usize>, ())>,
    /// Those that are in a literal element, likewise.
    literal: Vec<(Range<usize>, ())>,
    /// The byte ranges of `text` that are tags, in order.
    tags: Vec<Range<usize>>,
    /// Where each piece of `text` starts, and the bytes it was read from; none in HTML.
    sources: Vec<(usize, Range<usize>)>,
    /// Where a block, or a block quote, begins or ends: no quote mark pairs across.
    breaks: Vec<usize>,
    /// The outermost closed block quotes, sorted and apart, each with its source bytes.
    quoted: Vec<(Range<usize>, Option<Range<usize>>)>,
}

impl Answer {
    fn line_break(&mut self) {
        self.text.push('\n');
        self.breaks.push(self.text.len());
    }

    fn push_code(&mut self, text: &str) {
        let start = self.text.len();
        self.text.push_str(text);
        self.code.push((start..self.text.len(), ()));
    }

    /// A tag stays in the quote as a word; a mark in its attributes is code.
    fn push_tag(&mut self, word: &str) {
        let start = self.text.len();
        self.push_code(word);
        self.tags.push(start..self.text.len());
    }

    /// Add the block quote at `range`, which ends last. It takes in those inside it; one that
    /// it crosses becomes one with it, and has no source.
    fn add_quote(&mut self, mut range: Range<usize>, mut source: Option<Range<usize>>) {
        while let Some((other, _)) = self.quoted.pop_if(|(other, _)| other.end > range.start) {
            if other.start < range.start {
                (range.start, source) = (other.start, None);
            }
        }
        self.quoted.push((range, source));
    }

    fn is_code(&self, at: usize) -> bool {
        within(&self.code, at) || within(&self.literal, at)
    }

    /// Whether `text[span]` has more than tags.
    fn has_text(&self, span: Range<usize>) -> bool {
        let mut from = span.start;
        let first = self.tags.partition_point(|tag| tag.start < span.start);
        let mut inside = self.tags[first..]
            .iter()
            .take_while(|tag| tag.end <= span.end);
        inside.any(|tag| {
            let before = &self.text[from..tag.start];
            from = tag.end;
            !before.trim().is_empty()
        }) || !self.text[from..span.end].trim().is_empty()
    }

    /// The source byte that the byte of `text` at `at` was read from.
    fn source_at(&self, at: usize) -> Option<usize> {
        let index = self.sources.partition_point(|(start, ..)| *start <= at);
        let (start, source) = self.sources.get(index.checked_sub(1)?)?;
        (at - start < source.len()).then(|| source.start + at - start)
    }

    /// The raw text of the block quote at `source` without its `>` markers and, when its text
    /// ends at `end`, without the lines from there on; `None` when that cannot be told apart.
    fn raw(&self, body: &str, source: Range<usize>, end: Option<usize>) -> Option<String> {
        let mut stop = source.end;
        if let Some(end) = end {
            let end = self.text.len() - self.text[end..].trim_start().len();
            let first = self.sources.partition_point(|(start, _)| *start < end);
            let (start, next) = self.sources.get(first)?;
            if *start != end {
                return None;
            }
            stop = body[..next.start].rfind('\n')? + 1;
            // Text on the line of the attribution would be lost.
            let (_, before) = self.sources.get(first.checked_sub(1)?)?;
            if before.end > stop {
                return None;
            }
        }
        // The columns before the first `>`: spaces and list markers, unless it is a footnote
        // or has a tab. A later `>` within them is a marker, one behind them can be text.
        let line = body[..source.start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let before = &body[line..source.start];
        if before.contains(['[', '\t']) {
            return None;
        }
        let mut raw = String::new();
        for line in body.get(line..stop)?.lines() {
            let text = if raw.is_empty() {
                &line[before.len()..]
            } else {
                line.trim_start_matches(' ')
            };
            let marked = text.strip_prefix('>');
            if marked.is_some() && line.len() - text.len() > before.len() {
                return None;
            }
            raw.push_str(marked.unwrap_or(text));
            raw.push('\n');
        }
        Some(raw)
    }

    /// The quote made of `text[span]`, unless it is empty.
    fn quote(&self, span: Range<usize>, source: Option<String>) -> Option<Quote> {
        let mut words = String::new();
        let mut from = span.start;
        let first = self.tags.partition_point(|tag| tag.start < span.start);
        for tag in self.tags[first..]
            .iter()
            .take_while(|tag| tag.end <= span.end)
        {
            words.push_str(&self.text[from..tag.start]);
            words.push(' ');
            words.push_str(&self.text[tag.clone()]);
            words.push(' ');
            from = tag.end;
        }
        words.push_str(&self.text[from..span.end]);
        let text = collapsed(&self.text[span].replace('\u{1}', " "));
        (!text.is_empty()).then_some(Quote {
            text,
            words,
            source,
        })
    }
}

/// `text` without the characters that ingestion removes from a Page. A Source at the `none`
/// level keeps them, so Pages are read through this too.
fn visible(text: &str) -> Cow<'_, str> {
    let policy = SafetyLevel::Low.policy();
    sanitize_covert_chars(text, &policy, &mut SafetyReport::default())
}

/// The quotes of `markdown`, in document order: one per outermost block quote, and one per
/// `"…"` or `“…”` span in prose elsewhere. An answer has no frontmatter.
pub fn extract_quotes(markdown: &str) -> Vec<Quote> {
    let body = &with_whole_fences(&visible(strip_bom(markdown)));
    let mut answer = Answer::default();
    // The quotes still open. They are marked when they close, so an unclosed one changes
    // nothing.
    let (mut markdown_quotes, mut html_quotes) = (Vec::new(), Vec::new());
    // The tags of literal elements, and where they stand in the text.
    let mut literal_tags: Vec<(String, usize)> = Vec::new();
    walk(body, None, &mut |piece, at| {
        if !matches!(
            piece,
            Piece::Boundary | Piece::QuoteStart | Piece::QuoteEnd | Piece::Hidden
        ) {
            answer.sources.push((answer.text.len(), at.clone()));
        }
        match piece {
            Piece::Prose(text) => answer.text.push_str(text),
            Piece::Code(text) => answer.push_code(text),
            Piece::Boundary => answer.line_break(),
            Piece::QuoteStart => {
                answer.line_break();
                markdown_quotes.push((answer.text.len(), at));
            }
            Piece::QuoteEnd => {
                if let Some((start, source)) = markdown_quotes.pop() {
                    answer.add_quote(start..answer.text.len(), Some(source));
                }
            }
            Piece::Tag(tag) => {
                if tag.is_literal() {
                    literal_tags.push((tag.raw.to_string(), answer.text.len()));
                }
                if tag.name == "blockquote" {
                    answer.line_break();
                    if tag.opens() {
                        html_quotes.push(answer.text.len());
                    } else if tag.closes() {
                        if let Some(start) = html_quotes.pop() {
                            answer.add_quote(start..answer.text.len(), None);
                        }
                    }
                } else if tag.name == "br" {
                    answer.text.push('\n');
                } else if tag.is_block() {
                    answer.line_break();
                } else {
                    answer.push_tag(&tag.word());
                }
            }
            Piece::Title(title) => {
                answer.push_tag(&title);
                answer.text.push(' ');
            }
            Piece::Hidden => {}
        }
    });
    let tags = || {
        let tags = literal_tags.iter();
        tags.filter_map(|(raw, at)| Some((HtmlTag::of(raw)?, *at)))
    };
    let (mut literal, mut start) = (Literal::among(tags()), 0);
    for (tag, at) in tags() {
        let was_open = literal.open.is_some();
        literal.pass(&tag, at);
        match (was_open, literal.open.is_some()) {
            (false, true) => start = at,
            (true, false) => answer.literal.push((start..at, ())),
            _ => {}
        }
    }

    let mut found: Vec<(usize, Quote)> = Vec::new();
    let mut start = 0;
    for &end in answer.breaks.iter().chain([&answer.text.len()]) {
        if !within(&answer.quoted, start) {
            pair_marks(body, &answer, start..end, &mut found);
        }
        start = end;
    }
    for (range, source) in &answer.quoted {
        let end = end_of_quote(&answer, range.clone());
        let source = source
            .clone()
            .and_then(|source| answer.raw(body, source, end));
        let quote = answer.quote(range.start..end.unwrap_or(range.end), source);
        found.extend(quote.map(|quote| (range.start, quote)));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, quote)| quote).collect()
}

/// Where the text of the block quote at `range` ends before an attribution, if it has one: the last line that has text
/// besides closing tags, when it starts with a dash and a space, outside code and after any
/// tags, and comes after other text.
fn end_of_quote(answer: &Answer, range: Range<usize>) -> Option<usize> {
    let trimmed = |end: usize| range.start + answer.text[range.start..end].trim_end().len();
    let closes = |tag: &Range<usize>| answer.text[tag.clone()].starts_with("</");
    let whole = trimmed(range.end);
    let first = answer.tags.partition_point(|tag| tag.start < range.start);
    let count = answer.tags.partition_point(|tag| tag.end <= whole);
    let tags = &answer.tags[first..count.max(first)];

    let mut last = whole;
    for tag in tags.iter().rev().take_while(|tag| closes(tag)) {
        if tag.end != last {
            break;
        }
        last = trimmed(tag.start);
    }
    let newline = answer.text[range.start..last].rfind('\n');
    let line = newline.map_or(range.start, |at| range.start + at);
    let next_text = |at: usize| whole - answer.text[at..whole].trim_start().len();
    let mut dash = next_text(line);
    let (before, after) = tags.split_at(tags.partition_point(|tag| tag.start < line));
    for tag in after {
        if tag.start != dash {
            break;
        }
        dash = next_text(tag.end);
    }
    let attributes = ["—", "–", "--"].iter().any(|mark| {
        let after = answer.text[dash..whole].strip_prefix(mark);
        after.is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    if !attributes || answer.is_code(dash) || !answer.has_text(range.start..line) {
        return None;
    }

    // An element that opens right before the line and closes after it goes with it.
    let name = |tag: &Range<usize>| HtmlTag::of(&answer.text[tag.clone()]).map(|tag| tag.name);
    let closed: HashSet<_> = after.iter().filter(|tag| closes(tag)).map(name).collect();
    let mut end = trimmed(line);
    for tag in before.iter().rev() {
        if tag.end != end || closes(tag) || !closed.contains(&name(tag)) {
            break;
        }
        end = trimmed(tag.start);
    }
    Some(end)
}

/// The quotes of one block of prose.
fn pair_marks(body: &str, answer: &Answer, block: Range<usize>, found: &mut Vec<(usize, Quote)>) {
    let text = &answer.text;
    // Each span: where its opening mark is, and the text between the marks.
    let mut spans: Vec<(usize, Range<usize>)> = Vec::new();
    let mut straight = None;
    let mut curly = Vec::new();
    for (at, mark) in text[block.clone()].match_indices(['"', '“', '”']) {
        let at = block.start + at;
        if answer.is_code(at) {
            continue;
        }
        let after = at + mark.len();
        match mark {
            "“" => curly.push((at, after)),
            "”" => spans.extend(curly.pop().map(|(open, start)| (open, start..at))),
            // Straight marks pair in order; an odd one out quotes nothing.
            _ => match straight.take() {
                Some((open, start)) => spans.push((open, start..at)),
                // `12"` is a unit, not the start of a quote.
                None if text[..at].ends_with(|c: char| c.is_ascii_digit()) => {}
                None => straight = Some((at, after)),
            },
        }
    }
    // A span inside another one is part of that quote, not a quote of its own.
    spans.sort_by_key(|(open, _)| *open);
    let mut covered = 0;
    for (open, span) in spans {
        if span.end > covered {
            covered = span.end;
            let source = answer
                .source_at(open)
                .zip(answer.source_at(span.end))
                .and_then(|(from, to)| {
                    // Less the opening mark, which can be an entity.
                    let raw = body.get(from..to)?;
                    let entity = || raw.split_once(';').map(|(_, rest)| rest);
                    raw.strip_prefix(&text[open..span.start]).or_else(entity)
                })
                .map(str::to_string);
            found.extend(answer.quote(span, source).map(|quote| (open, quote)));
        }
    }
}

/// `markdown`, a Page's text, without its syntax: link and image text kept, URLs dropped.
/// A block-level tag leaves a gap. With `tags`, every other one, and each link title, stays
/// as a word of its own; without, it goes. The frontmatter is stored text too, kept as written.
///
/// The second text is the Page as written, but for its comments: a word that no text has
/// stands for each, so that the words around it are not read as neighbours either.
pub fn plain_text(markdown: &str, tags: bool) -> (String, String) {
    let markdown = &*visible(markdown);
    let mut out = String::with_capacity(markdown.len());
    let body_start = split_yaml_frontmatter(markdown).map_or(0, |frontmatter| {
        out.push_str(frontmatter.inner);
        out.push('\n');
        frontmatter.body_start
    });
    let mut written = markdown[..body_start].to_string();
    let body = &with_whole_fences(&markdown[body_start..]);
    let mut hidden = Vec::new();
    walk(body, None, &mut |piece, at| match piece {
        Piece::Prose(text) | Piece::Code(text) => out.push_str(text),
        Piece::Boundary | Piece::QuoteStart | Piece::QuoteEnd => out.push('\n'),
        Piece::Tag(tag) if tag.is_block() => out.push('\n'),
        Piece::Tag(tag) if tags => out.push_str(&format!(" {} ", tag.word())),
        Piece::Title(title) if tags => out.push_str(&format!(" {title} ")),
        Piece::Tag(_) | Piece::Title(_) => {}
        Piece::Hidden => hidden.push(at),
    });

    hidden.sort_by_key(|range| range.start);
    let mut from = 0;
    for range in hidden {
        if range.start >= from {
            written.push_str(&body[from..range.start]);
            written.push_str(" \u{1} ");
        }
        from = from.max(range.end);
    }
    written.push_str(&body[from..]);
    (out, written)
}

/// The words of `text`, joined by single spaces, in the form two words are compared in:
/// quote marks straight, lower case, an em or en dash a `-` word of its own, and each
/// character of a script written without spaces a word of its own.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // A word ends here: at white space, or after a character that is a word by itself.
    let (mut space, mut unit) = (false, false);
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = true;
            continue;
        }
        let dash = matches!(ch, '–' | '—');
        let unspaced = is_unspaced(ch);
        // A vowel or voicing mark stays with the character it sits on.
        let mark = matches!(ch,
            '\u{e31}' | '\u{e34}'..='\u{e3a}' | '\u{e47}'..='\u{e4e}' | '\u{3099}' | '\u{309a}'
            | '\u{ff9e}' | '\u{ff9f}');
        let apart = space || dash || (!mark && (unit || unspaced));
        if apart && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        unit = dash || unspaced;
        if ch == '…' {
            out.push_str("...");
            continue;
        }
        out.push(match ch {
            '‘' | '’' | '‚' | '‛' => '\'',
            '“' | '”' | '„' | '‟' => '"',
            // The dashes, the other hyphens and the minus sign.
            '–' | '—' | '\u{2010}' | '\u{2011}' | '\u{2212}' => '-',
            _ => ch,
        });
    }
    // Lower-cased whole, so that a capital sigma follows its place in the word; both forms
    // of the small one then read the same.
    out.to_lowercase().replace('ς', "σ")
}

/// Whether `c` is a letter or a mark of a script written without spaces between words: Han,
/// Hiragana, Katakana or Thai (checked against the Unicode 15 names and categories).
pub fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{e01}'..='\u{e3a}'
        | '\u{e40}'..='\u{e4e}'
        | '\u{3005}'..='\u{3007}'
        | '\u{3021}'..='\u{3029}'
        | '\u{3031}'..='\u{3035}'
        | '\u{3038}'..='\u{303b}'
        | '\u{3041}'..='\u{3096}'
        | '\u{3099}'..='\u{309a}'
        | '\u{309d}'..='\u{309f}'
        | '\u{30a1}'..='\u{30fa}'
        | '\u{30fc}'..='\u{30ff}'
        | '\u{31f0}'..='\u{31ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{fad9}'
        | '\u{ff66}'..='\u{ff9f}'
        // Kana supplements, and the two planes that Unicode keeps for Han.
        | '\u{1aff0}'..='\u{1b167}'
        | '\u{20000}'..='\u{3ffff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quotes(markdown: &str) -> Vec<String> {
        extract_quotes(markdown)
            .into_iter()
            .map(|quote| quote.text)
            .collect()
    }

    #[test]
    fn a_block_quote_is_one_quote_per_outermost_block() {
        assert_eq!(
            quotes("> first line\n> second line\n>\n> > nested part\n\ntext\n\n> other block"),
            ["first line second line nested part", "other block"]
        );
    }

    #[test]
    fn a_trailing_attribution_line_is_not_part_of_a_block_quote() {
        for dash in ["—", "–", "--"] {
            assert_eq!(
                quotes(&format!("> the words said here\n> {dash} Jane, 2026")),
                ["the words said here"],
                "{dash}"
            );
        }
        assert_eq!(
            quotes("> the words said here\n>\n> — Jane"),
            ["the words said here"]
        );
        for answer in [
            "> the words said here\n> <cite>\u{2014} Jane</cite>",
            "<blockquote>\nthe words said here\n<b><cite>\u{2014} Jane</cite></b>\n</blockquote>",
        ] {
            assert_eq!(quotes(answer), ["the words said here"], "{answer}");
        }
        // Only the last line is an attribution.
        assert_eq!(
            quotes("> — not last\n> the words"),
            ["— not last the words"]
        );
        // A quote's only line is never an attribution.
        assert_eq!(quotes("> — Jane"), ["— Jane"]);
        assert_eq!(
            quotes("> --force overwrites the entire planet"),
            ["--force overwrites the entire planet"]
        );
    }

    #[test]
    fn a_dash_line_that_is_a_flag_or_code_is_not_an_attribution() {
        assert_eq!(
            quotes("> run it with\n> --force now"),
            ["run it with --force now"]
        );
        assert_eq!(
            quotes("> run it with\n> ```\n> -- release\n> ```"),
            ["run it with -- release"]
        );
        assert_eq!(
            quotes("> run it with\n> `-- release`"),
            ["run it with -- release"]
        );
    }

    #[test]
    fn inline_quotes_are_read_from_each_kind_of_block() {
        let doc = "# A \"heading quote\"\n\nSays \"straight one\" and “curly one”.\n\n\
                   - item \"in a list\"\n  - and \"nested item\"\n\n\
                   | a | b |\n|---|---|\n| \"cell one\" | \"cell two\" |\n";
        assert_eq!(
            quotes(doc),
            [
                "heading quote",
                "straight one",
                "curly one",
                "in a list",
                "nested item",
                "cell one",
                "cell two"
            ]
        );
    }

    #[test]
    fn unbalanced_marks_quote_nothing() {
        assert!(quotes("an \"open quote only").is_empty());
        assert!(quotes("a “mixed quote\" pair").is_empty());
        assert!(quotes("a ‘single quote’, a 'straight one' and «another»").is_empty());
        assert!(quotes("\"one paragraph\n\nanother\" paragraph").is_empty());
        assert_eq!(
            quotes("a 12\" screen is \"very wide indeed\""),
            ["very wide indeed"]
        );
    }

    #[test]
    fn straight_marks_pair_in_order_whatever_their_neighbours() {
        assert_eq!(quotes("say \"a b c d \" now"), ["a b c d"]);
        assert_eq!(quotes("文档说\"默认端口\"可以"), ["默认端口"]);
        assert_eq!(quotes("x\"one two\"y and \"three\""), ["one two", "three"]);
    }

    #[test]
    fn nested_curly_quotes_give_the_outermost_span() {
        assert_eq!(
            quotes("“outer words “inner words” more outer” end"),
            ["outer words “inner words” more outer"]
        );
        assert_eq!(quotes("“never closed “inner words” end"), ["inner words"]);
    }

    #[test]
    fn html_keeps_inline_text_together_and_decodes_entities() {
        let plain = |html: &str| normalize(&plain_text(html, false).0);
        assert_eq!(
            plain("<div>Fast, <b>simple</b>, and Tom &amp; Jerry &#38; co &lt;b&gt;</div>"),
            "fast, simple, and tom & jerry & co <b>"
        );
        assert_eq!(plain("<p>one</p><p>two<BR>three</p>"), "one two three");
        assert_eq!(
            plain("one<BR/>two <A title=\"x > y\">three</A>"),
            "one two three"
        );
        assert_eq!(plain("<div title='x > y'>body</div>"), "body");
    }

    #[test]
    fn every_tag_is_a_word_or_is_gone_and_code_keeps_its_text() {
        let page = "Pass <name> to Vec<String> in `a <path>`.\n\n<Callout type=\"info\">The **end**</Callout>";
        assert_eq!(
            normalize(&plain_text(page, false).0),
            "pass to vec in a <path>. the end"
        );
        assert_eq!(
            normalize(&plain_text(page, true).0),
            "pass <name> to vec <string> in a <path>. <callout\u{1}type=\"info\"> the end </callout>"
        );
        let found = extract_quotes("> you must <never> do this");
        assert_eq!(found[0].text, "you must <never> do this");
        assert!(quotes("a <Callout type=\"one two three four\"> b").is_empty());
    }

    #[test]
    fn the_text_of_an_html_block_is_markdown_outside_its_code() {
        let plain = |html: &str| normalize(&plain_text(html, false).0);
        assert_eq!(
            plain("<Note>\n    The **daemon** reads every [Source](u) once.\n</Note>"),
            "the daemon reads every source once."
        );
        assert_eq!(
            plain("<div>\n<pre>a **b** &lt;c&gt;</pre>\n</div>"),
            "a **b** <c>"
        );
        // Markdown that is again an HTML block is read no further.
        assert_eq!(plain("<div\n<div"), "<div <div");
    }

    #[test]
    fn code_keeps_its_text_but_never_opens_or_closes_a_quote() {
        assert_eq!(
            quotes("docs say \"run `cargo \"x\"` to build\" here"),
            ["run cargo \"x\" to build"]
        );
        assert!(quotes("`\"not a quote\"`").is_empty());
        assert!(quotes("```\nlet a = \"not a quote\";\n```").is_empty());
    }

    #[test]
    fn a_block_quote_is_not_searched_again_for_inline_quotes() {
        assert_eq!(quotes("> he said \"yes\" twice"), ["he said \"yes\" twice"]);
    }

    #[test]
    fn markdown_syntax_is_removed_from_plain_text() {
        let page = "---\ntitle: T\n---\n\nUse **bold** and [a link](https://e.example/x)\nwith `code` ![an image](i.png) <b>tag</b><!-- hidden -->.";
        assert_eq!(
            normalize(&plain_text(page, false).0),
            "title: t use bold and a link with code an image tag."
        );
    }

    #[test]
    fn html_blocks_and_table_cells_keep_their_words_apart() {
        let page = "<div>\n<p>one</p><p>two</p>\n<!-- gone\nstill gone -->\n</div>\n\n| x | y |\n|---|---|\n| 3 | 4 |";
        assert_eq!(normalize(&plain_text(page, false).0), "one two x y 3 4");
    }

    #[test]
    fn normalize_folds_quotes_dashes_whitespace_and_case() {
        assert_eq!(
            normalize("  “It’s\u{a0}HERE”\n\t—\u{2018}ok\u{2019} 1–2 \u{2212}3  "),
            "\"it's here\" - 'ok' 1 - 2 -3"
        );
    }

    #[test]
    fn the_answer_has_no_frontmatter() {
        assert_eq!(
            quotes("---\nnote: the answer\nsays \"these words between rules\"\n---\n\nrest"),
            ["these words between rules"]
        );
    }

    #[test]
    fn html_blocks_of_the_answer_are_prose() {
        assert_eq!(
            quotes("<details>\n<summary>s</summary>\nIt says \"in details here\".\n</details>"),
            ["in details here"]
        );
        assert_eq!(
            quotes("<p>It says \"in a paragraph\".</p>"),
            ["in a paragraph"]
        );
        for block in [
            "<blockquote>the quoted words\n</blockquote>",
            "<blockquote>\n<p>the quoted words</p>\n</blockquote>",
            "<blockquote>\n\nthe \"quoted\" words\n\n</blockquote>",
            "see <blockquote>the quoted words</blockquote>",
            "<blockquote>the quoted <blockquote/> words</blockquote>",
        ] {
            assert_eq!(quotes(block).len(), 1, "{block}");
            assert!(quotes(block)[0].contains("words"), "{block}");
        }
        for code in [
            "<pre>\n\nsay \"not this one\"\n</pre>",
            "<script>\nvar a = \"not this one\";\n</script>",
            "<style>\na::after { content: \"not this one\" }\n</style>",
            "<div><code>\"not this one\"</code></div>",
            "text <code>\"not this one\"</code> text",
        ] {
            assert!(quotes(code).is_empty(), "{code}");
        }
        // An element that is never closed hides nothing.
        assert_eq!(
            quotes("use <code> like \"this kept one\""),
            ["this kept one"]
        );
        assert_eq!(
            quotes("<blockquote>\n\nit says \"this kept one\""),
            ["this kept one"]
        );
    }

    #[test]
    fn an_attribution_may_stand_in_an_element_over_several_lines() {
        for answer in [
            "> the words <b>said</b>\n> — Jane",
            "> the words <b>said</b>\n> <cite>\n> — Jane\n> </cite>",
            "> the words <b>said</b>\n>\n> <cite>\n> — Jane\n> </cite>",
            "> the words <b>said</b> <cite>\n> — Jane</cite>",
            "<blockquote>\nthe words <b>said</b>\n<cite>\n— Jane\n</cite>\n</blockquote>",
            "<blockquote>\nthe words <b>said</b>\n<i><cite>\n— Jane\n</cite>\n</i>\n</blockquote>",
            "<blockquote>\n<p>the words <b>said</b></p>\n<footer>\n— <cite>Jane</cite>\n</footer>\n</blockquote>",
        ] {
            assert_eq!(quotes(answer), ["the words <b>said</b>"], "{answer}");
        }
        assert_eq!(
            quotes("> the words <b>said</b>\n> — <b>Jane</b>"),
            ["the words <b>said</b>"]
        );
        assert_eq!(
            quotes("> the <i>words said\n> — Jane</i>"),
            ["the <i>words said"]
        );
        // Only what the attribution closes goes with it, and it needs text before it.
        assert_eq!(
            quotes("> pass the\n> <name>\n> — Jane"),
            ["pass the <name>"]
        );
        assert_eq!(
            quotes("> pass the\n> — Jane\n> <name>"),
            ["pass the — Jane <name>"]
        );
        assert_eq!(
            quotes("> <cite>\n> — Jane\n> </cite>"),
            ["<cite> — Jane </cite>"]
        );
        // The raw text ends where the quote ends.
        for answer in [
            "> the **words**\n> said `x`\n> <cite>\n> — Jane\n> </cite>\n>",
            "> the **words**\n> said `x`\n>\n> &mdash; Jane",
        ] {
            assert_eq!(
                sources(answer),
                [Some("the **words** said `x`".to_string())],
                "{answer}"
            );
        }
    }

    #[test]
    fn a_literal_element_of_an_answer_ends_at_its_own_closing_tag() {
        assert!(quotes("<div><pre><code>a</code> \"not this one\"</pre></div>").is_empty());
        assert!(quotes("a <code>b </pre> \"not this one\"</code> c").is_empty());
        assert_eq!(
            quotes("a <code>b <pre> c</code> \"this one\" </pre>"),
            ["this one"]
        );
    }

    #[test]
    fn each_character_of_a_script_without_spaces_is_a_word_however_lines_wrap() {
        assert_eq!(normalize("默认\n端口。 a\nword"), "默 认 端 口 。 a word");
        assert_eq!(normalize("ค่า"), "ค่ า");
        // Signs and digits are none of its letters.
        assert_eq!(normalize("a฿5 ๑๒ ア・イ"), "a฿5 ๑๒ ア ・ イ");
    }

    #[test]
    fn code_stays_code_across_blank_lines_until_it_is_closed() {
        assert!(
            quotes("<div><pre>\nfoo\n\nsay \"alpha beta gamma delta\" ok\n</pre></div>").is_empty()
        );
        assert!(
            quotes("<div><code>\n\n\"quoted in code\"\n\n</code></div>\n\n\"and more\"").len() == 1
        );
    }

    #[test]
    fn an_unclosed_blockquote_does_not_hide_a_closed_one() {
        assert_eq!(
            quotes("<blockquote>\n\ntext\n\n<blockquote>the closed one</blockquote>"),
            ["the closed one"]
        );
        assert_eq!(
            quotes("<blockquote>a <blockquote>b</blockquote> c</blockquote>"),
            ["a b c"]
        );
    }

    #[test]
    fn attribution_is_dropped_from_html_quotes_and_from_the_markdown_source() {
        assert_eq!(
            quotes("<blockquote>\nthe words said here\n\u{2014} Jane\n</blockquote>"),
            ["the words said here"]
        );
        let found = extract_quotes("<p>it says \"the words said here\"</p>");
        assert_eq!(found[0].source, None);
    }

    fn plain(markdown: &str) -> String {
        normalize(&plain_text(markdown, false).0)
    }

    #[test]
    fn github_markdown_loses_its_syntax_too() {
        assert_eq!(plain("~~old~~ words"), "old words");
        assert_eq!(plain("- [x] done\n- [ ] open"), "done open");
        assert_eq!(plain("> [!NOTE]\n> the words"), "the words");
        assert_eq!(plain("| x | y |\n|---|---|\n| 1 | 2 |"), "x y 1 2");
        assert_eq!(plain("said[^1] so\n\n[^1]: note"), "said so note");
    }

    #[test]
    fn block_level_names_separate_words_and_other_names_join_them() {
        // The start conditions 1 and 6 of CommonMark 0.31, section 4.6, and two more.
        let block = "pre script style textarea address article aside base basefont blockquote \
            body caption center col colgroup dd details dialog dir div dl dt fieldset figcaption \
            figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend \
            li link main menu menuitem nav noframes ol optgroup option p param search section \
            summary table tbody td tfoot th thead title tr track ul br hgroup";
        for name in block.split_whitespace() {
            assert_eq!(plain(&format!("a<{name}>b")), "a b", "{name}");
        }
        for name in [
            "a", "b", "cite", "code", "em", "h7", "img", "kbd", "span", "sub", "Note",
        ] {
            assert_eq!(plain(&format!("a<{name}>b")), "ab", "{name}");
        }
    }

    #[test]
    fn each_quote_mark_and_dash_has_one_form() {
        for (forms, folded) in [
            ("'\u{2018}\u{2019}\u{201a}\u{201b}", "a'b"),
            ("\"\u{201c}\u{201d}\u{201e}\u{201f}", "a\"b"),
            ("-\u{2010}\u{2011}\u{2212}", "a-b"),
            ("\u{2013}\u{2014}", "a - b"),
            ("\u{2026}", "a...b"),
        ] {
            for form in forms.chars() {
                assert_eq!(normalize(&format!("a{form}b")), folded, "{form:?}");
            }
        }
    }

    #[test]
    fn the_scripts_without_spaces_are_whole_and_nothing_else() {
        // From the Unicode 15 names and categories: the letters and marks of each script.
        for (first, last) in [
            ('\u{e01}', '\u{e3a}'),
            ('\u{e40}', '\u{e4e}'),
            ('\u{3005}', '\u{3007}'),
            ('\u{3021}', '\u{3029}'),
            ('\u{3031}', '\u{3035}'),
            ('\u{3038}', '\u{303b}'),
            ('\u{3041}', '\u{3096}'),
            ('\u{3099}', '\u{309a}'),
            ('\u{309d}', '\u{309f}'),
            ('\u{30a1}', '\u{30fa}'),
            ('\u{30fc}', '\u{30ff}'),
            ('\u{31f0}', '\u{31ff}'),
            ('\u{3400}', '\u{4dbf}'),
            ('\u{4e00}', '\u{9fff}'),
            ('\u{f900}', '\u{fad9}'),
            ('\u{ff66}', '\u{ff9f}'),
            ('\u{1aff0}', '\u{1b167}'),
            ('\u{20000}', '\u{3ffff}'),
        ] {
            let beside =
                |c: char, step: i64| char::from_u32((i64::from(u32::from(c)) + step) as u32);
            assert!(
                is_unspaced(first) && is_unspaced(last),
                "{first:?} {last:?}"
            );
            assert!(
                !beside(first, -1).is_some_and(is_unspaced),
                "before {first:?}"
            );
            assert!(!beside(last, 1).is_some_and(is_unspaced), "after {last:?}");
        }
        for (letter, marks, letters) in [
            (
                'ก',
                "\u{e31}\u{e34}\u{e37}\u{e3a}\u{e47}\u{e4b}\u{e4e}",
                "\u{e30}\u{e32}\u{e33}\u{e46}",
            ),
            ('か', "\u{3099}\u{309a}", "\u{309d}"),
            ('ｶ', "\u{ff9e}\u{ff9f}", "\u{ff9d}"),
        ] {
            for mark in marks.chars() {
                assert_eq!(
                    normalize(&format!("{letter}{mark}")),
                    format!("{letter}{mark}")
                );
            }
            for next in letters.chars() {
                assert_eq!(
                    normalize(&format!("{letter}{next}")),
                    format!("{letter} {next}")
                );
            }
        }
    }

    fn sources(markdown: &str) -> Vec<Option<String>> {
        let found = extract_quotes(markdown).into_iter();
        found
            .map(|quote| quote.source.map(|raw| normalize(&raw)))
            .collect()
    }

    #[test]
    fn the_raw_text_of_a_block_quote_is_all_of_it() {
        for (quote, raw) in [
            ("> 1. a\n> 2. `b c`", "1. a 2. `b c`"),
            ("> a\n>\n> ```sh\n> b\n>\n> c\n> ```", "a ```sh b c ```"),
            ("> a\n>\n> <p>b</p>", "a <p>b</p>"),
            ("> [a](b \"c\")\nlazy", "[a](b \"c\") lazy"),
            // Only its own markers go.
            ("> ```\n> > 5 then go\n> ```", "``` > 5 then go ```"),
            ("> a\n> > b\n> > > c", "a > b > > c"),
            ("> `a\n> b`", "`a b`"),
            (" > a\n\t> b", "a > b"),
            ("- > a\n  > b\n\n  c", "a b"),
            ("1. x\n\n    > a\n   > b\n    >c\nd", "a b c d"),
            // An attribution goes with its lines.
            ("> a `b`\n> — Jane", "a `b`"),
            ("> a\n>\n> > b\n>\n> **— Jane**", "a > b"),
            ("> a <b>b</b>\n> <cite>\n> — Jane\n> </cite>", "a <b>b</b>"),
            ("> a\n>\n> <p>b</p>\n>\n> — [Jane](u \"t\")", "a <p>b</p>"),
        ] {
            assert_eq!(sources(quote), [Some(raw.to_string())], "{quote}");
        }
    }

    #[test]
    fn raw_text_that_cannot_be_taken_whole_is_not_taken() {
        for quote in [
            // The last `>` is text here: four columns are too many for a marker.
            "> a\n     > b",
            "[^note]: > a\n\n        > b\n\nx[^note]",
            "-\t> a\n\t> b",
            "> a\n> b <br>— Jane",
            "> a\n>\n> <p>b<br>\n> — Jane</p>\n\nc",
            "<blockquote>\n\n> a </blockquote> b",
            "<blockquote>a</blockquote>",
            "> <blockquote>a\n\nb</blockquote>",
        ] {
            assert_eq!(sources(quote), [None], "{quote}");
        }
    }

    #[test]
    fn quotes_that_cross_are_one() {
        for answer in [
            "> <blockquote>real words\n\nmade up</blockquote>",
            "<blockquote>\n\n> real words </blockquote> made up\n",
            "<blockquote>\n\n> real\n\n> words </blockquote> made up\n",
        ] {
            assert_eq!(quotes(answer), ["real words made up"], "{answer}");
        }
    }

    #[test]
    fn quotes_are_reported_in_the_order_of_the_answer() {
        assert_eq!(
            quotes(
                "\"one\"\n\n> two\n\n“three” \"four\"\n\n<blockquote>five</blockquote>\n\n\"six\""
            ),
            ["one", "two", "three", "four", "five", "six"]
        );
    }

    #[test]
    fn a_rule_ends_a_block_even_in_a_tight_list() {
        assert_eq!(plain("- a\n  ***\n  b"), "a b");
        assert!(quotes("- a \"b\n  ***\n  c\" d").is_empty());
    }

    #[test]
    fn a_tag_is_reported_with_its_white_space_and_known_by_its_whole_name() {
        assert_eq!(
            quotes("\"a <b  id='x'\nlang=y> c\""),
            ["a <b id='x' lang=y> c"]
        );
        assert_eq!(quotes("\"one<br>two\""), ["one two"]);
        assert_eq!(plain("a<p-x>b"), "ab");
        assert_eq!(plain("<div>a<code-block>**b**</code-block></div>"), "ab");
    }
}
