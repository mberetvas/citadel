//! Pull quotes out of a Markdown document, and reduce both a quote and a Page to the same
//! plain text so that they can be compared literally.

use std::collections::HashMap;
use std::ops::Range;

use pulldown_cmark::{BrokenLink, CowStr, Event, Options, Parser, RefDefs, Tag, TagEnd};

use crate::ingest::normalize::{split_yaml_frontmatter, strip_bom};

/// One quote of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// The quoted words, without their Markdown syntax.
    pub text: String,
    /// `text` with its tags set apart as words of their own: what is compared.
    pub words: String,
    /// The Markdown they were written as, block-quote markers removed. A quote inside HTML
    /// has none.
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
        self.raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\u{1}")
    }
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

/// The one reading of Markdown that quotes and Pages share, so that both lose the same
/// syntax. Each piece comes with the bytes of `body` it was read from, which are empty for
/// tags and for what an HTML block holds. `links` is given for the text of an HTML block:
/// the link definitions of the document around it.
fn walk(body: &str, links: Option<&RefDefs<'_>>, on: &mut dyn FnMut(Piece<'_>, Range<usize>)) {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let mut defined = |link: BrokenLink<'_>| {
        let known = links?.get(&link.reference).is_some();
        known.then_some((CowStr::from(""), CowStr::from("")))
    };
    let mut events =
        Parser::new_with_broken_link_callback(body, options, Some(&mut defined)).into_offset_iter();
    let mut code_block = false;
    // An HTML block arrives line by line.
    let mut html = String::new();
    while let Some((event, at)) = events.next() {
        let at = if links.is_some() { 0..0 } else { at };
        match event {
            Event::Text(text) if code_block => on(Piece::Code(&text), at),
            Event::Text(text) => on(Piece::Prose(&text), at),
            Event::Code(text) => on(Piece::Code(&text), at),
            Event::SoftBreak | Event::HardBreak => on(Piece::Prose("\n"), at),
            Event::InlineHtml(raw) => {
                if let Some(tag) = HtmlTag::of(&raw) {
                    on(Piece::Tag(tag), 0..0);
                }
            }
            // `without_html_blocks` leaves none; should one remain, it is not read again.
            Event::Html(line) if links.is_some() => on(Piece::Prose(&line), at),
            Event::Html(line) => html.push_str(&line),
            Event::Rule => on(Piece::Boundary, at),
            Event::Start(Tag::BlockQuote(_)) => on(Piece::QuoteStart, at),
            Event::End(TagEnd::BlockQuote(_)) => on(Piece::QuoteEnd, at),
            Event::Start(tag) if !is_inline(&tag.to_end()) => {
                code_block |= matches!(tag, Tag::CodeBlock(_));
                on(Piece::Boundary, at);
            }
            Event::End(end) if !is_inline(&end) => {
                if end == TagEnd::HtmlBlock && !html.is_empty() {
                    let markdown = without_html_blocks(&std::mem::take(&mut html));
                    walk(&markdown, Some(events.reference_definitions()), on);
                }
                code_block &= end != TagEnd::CodeBlock;
                on(Piece::Boundary, at);
            }
            _ => {}
        }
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
/// go, and the text of a literal element is escaped.
fn without_html_blocks(block: &str) -> String {
    let block = &block.replace(['\t', '\r'], " ");
    // On one line, a list or quote marker inside a tag or a comment does not end it. The
    // backticks and backslashes go because a literal element is found before those in it.
    let line = format!("{NOT_INDENTED}{}", block.replace(['\n', '`', '\\'], " "));
    let tags: Vec<Range<usize>> = Parser::new(&line)
        .into_offset_iter()
        .filter(|(event, _)| matches!(event, Event::InlineHtml(_)))
        .map(|(_, at)| at.start - NOT_INDENTED.len()..at.end - NOT_INDENTED.len())
        .collect();
    let last_closed: HashMap<String, usize> = tags
        .iter()
        .filter_map(|at| Some((HtmlTag::of(&block[at.clone()])?, at.start)))
        .filter_map(|(tag, start)| tag.closes().then_some((tag.name, start)))
        .collect();

    let mut code = code_spans(block).into_iter().peekable();
    let mut out = String::with_capacity(block.len());
    // How far `block` is read, and the name of the literal element this is in.
    let (mut from, mut literal) = (0, None);
    for at in tags {
        while let Some(span) = code.next_if(|span| literal.is_none() && span.start < at.start) {
            if span.start >= from {
                out.push_str(&block[from..span.end]);
                from = span.end;
            }
        }
        if at.start < from {
            continue;
        }
        let text = &block[from..at.start];
        match literal {
            Some(_) => push_escaped(&mut out, text),
            None => out.push_str(text),
        }
        from = at.end;
        let raw = block[at.clone()].replace('\n', " ");
        let Some(tag) = HtmlTag::of(&raw) else {
            continue;
        };
        if literal.is_some() {
            literal = literal.filter(|name| !tag.closes() || *name != tag.name);
        } else {
            if tag.is_block() && tag.name != "br" {
                out.push_str("\n\n");
            }
            if tag.is_literal() && tag.opens() && last_closed.get(&tag.name) > Some(&at.start) {
                literal = Some(tag.name.clone());
            }
        }
        out.push_str(&raw);
    }
    out.push_str(&block[from..]);
    out.lines()
        .map(|line| {
            // A tag can start an HTML block on a new line and after a list marker.
            let line = format!(" {}\n", line.trim_start_matches(' '));
            line.replace(" <", &format!(" {NOT_INDENTED}<"))
        })
        .collect()
}

/// White space that Markdown takes for text, so that a tag behind it starts no HTML block.
const NOT_INDENTED: &str = "\u{a0}";

/// The code spans of `text`, in order: from each run of backticks to the next as long. They
/// overlap; one that starts inside another is none.
fn code_spans(text: &str) -> Vec<Range<usize>> {
    let (mut spans, mut next) = (Vec::new(), HashMap::new());
    let mut rest = text;
    while let Some(last) = rest.rfind('`') {
        rest = rest[..last].trim_end_matches('`');
        let run = rest.len()..last + 1;
        if let Some(end) = next.insert(run.len(), run.end) {
            spans.push(run.start..end);
        }
    }
    spans.reverse();
    spans
}

/// Append `text` so that Markdown reads it as text, on one line. Entities stay entities.
fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '~' | '|' | '<') {
            out.push('\\');
        }
        out.push(if c == '\n' { ' ' } else { c });
    }
}

/// `body` without the blank lines of each closed code fence in an HTML block. CommonMark
/// ends the block at the first of them, and then takes the closing fence for an opening one.
fn with_whole_fences(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_html = false;
    // The marks of the open fence, and where it starts in `out`.
    let mut fence: Option<(&str, usize)> = None;
    for line in body.split_inclusive('\n') {
        let text = line.trim();
        let marks = &text[..text.len() - text.trim_start_matches(['`', '~']).len()];
        match fence {
            Some((open, start)) if marks == text && marks.starts_with(open) => {
                if in_html {
                    let code = out.split_off(start);
                    let lines = code.split_inclusive('\n');
                    out.extend(lines.filter(|line| !line.trim().is_empty()));
                }
                fence = None;
            }
            Some(_) => {}
            None if marks.starts_with("~~~")
                || (marks.starts_with("```") && !text[marks.len()..].contains('`')) =>
            {
                fence = Some((marks, out.len()));
            }
            None => in_html = !text.is_empty() && (in_html || text.starts_with('<')),
        }
        out.push_str(line);
    }
    out
}

/// Add `range`, which ends last, to sorted ranges that are apart, taking in those inside it.
fn nest<T>(ranges: &mut Vec<(Range<usize>, T)>, range: Range<usize>, value: T) {
    while ranges
        .last()
        .is_some_and(|(inner, _)| inner.start >= range.start)
    {
        ranges.pop();
    }
    ranges.push((range, value));
}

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
    /// The byte ranges of `text` that are tags, in order.
    tags: Vec<Range<usize>>,
    /// Where each run of prose in `text` starts, and the source bytes it was read from.
    sources: Vec<(usize, usize, Range<usize>)>,
    /// Where a block, or a block quote, begins or ends: no quote mark pairs across.
    breaks: Vec<usize>,
    /// The outermost closed block quotes, sorted and apart, each with its Markdown source.
    quoted: Vec<(Range<usize>, Option<Range<usize>>)>,
}

impl Answer {
    fn line_break(&mut self) {
        self.text.push('\n');
        self.breaks.push(self.text.len());
    }

    fn mark_code(&mut self, start: usize) {
        nest(&mut self.code, start..self.text.len(), ());
    }

    fn push_code(&mut self, text: &str) {
        let start = self.text.len();
        self.text.push_str(text);
        self.mark_code(start);
    }

    /// The source byte that the byte of `text` at `at` was read from.
    fn source_at(&self, at: usize) -> Option<usize> {
        let index = self.sources.partition_point(|(start, ..)| *start <= at);
        let (start, length, source) = self.sources.get(index.checked_sub(1)?)?;
        (at - start < *length).then(|| source.start + (at - start).min(source.len()))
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
        let text = self.text[span]
            .replace('\u{1}', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        (!text.is_empty()).then_some(Quote {
            text,
            words,
            source,
        })
    }
}

/// The quotes of `markdown`, in document order: one per outermost block quote, and one per
/// `"…"` or `“…”` span in prose elsewhere. An answer has no frontmatter.
pub fn extract_quotes(markdown: &str) -> Vec<Quote> {
    let body = &with_whole_fences(strip_bom(markdown));
    let mut answer = Answer::default();
    // What is still open: Markdown block quotes, `<blockquote>`s and code elements. Code
    // and quotes are marked only when they close, so an unclosed one changes nothing.
    let (mut markdown_quotes, mut html_quotes, mut code) = (Vec::new(), Vec::new(), Vec::new());
    walk(body, None, &mut |piece, at| match piece {
        Piece::Prose(text) => {
            if !at.is_empty() {
                answer.sources.push((answer.text.len(), text.len(), at));
            }
            answer.text.push_str(text);
        }
        Piece::Code(text) => answer.push_code(text),
        Piece::Boundary => answer.line_break(),
        Piece::QuoteStart => {
            answer.line_break();
            markdown_quotes.push((answer.text.len(), at));
        }
        Piece::QuoteEnd => {
            if let Some((start, source)) = markdown_quotes.pop() {
                nest(&mut answer.quoted, start..answer.text.len(), Some(source));
                answer.line_break();
            }
        }
        Piece::Tag(tag) => {
            if tag.is_literal() && tag.closes() {
                if let Some(start) = code.pop() {
                    answer.mark_code(start);
                }
            }
            if tag.name == "blockquote" {
                answer.line_break();
                if tag.opens() {
                    html_quotes.push(answer.text.len());
                } else if tag.closes() {
                    if let Some(start) = html_quotes.pop() {
                        nest(&mut answer.quoted, start..answer.text.len(), None);
                        answer.line_break();
                    }
                }
            } else if tag.name == "br" {
                answer.text.push('\n');
            } else if tag.is_block() {
                answer.line_break();
            } else {
                // A tag stays in the quote as a word; a mark in its attributes is code.
                let start = answer.text.len();
                answer.push_code(&tag.word());
                answer.tags.push(start..answer.text.len());
            }
            if tag.is_literal() && tag.opens() {
                code.push(answer.text.len());
            }
        }
    });

    let mut found: Vec<(usize, Quote)> = Vec::new();
    let mut start = 0;
    for &end in answer.breaks.iter().chain([&answer.text.len()]) {
        if !within(&answer.quoted, start) {
            pair_marks(body, &answer, start..end, &mut found);
        }
        start = end;
    }
    for (range, source) in &answer.quoted {
        let (length, attributed) = without_attribution(&answer, range.clone());
        let source = source
            .clone()
            .map(|source| unquoted(&body[source], attributed));
        let quote = answer.quote(range.start..range.start + length, source);
        found.extend(quote.map(|quote| (range.start, quote)));
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, quote)| quote).collect()
}

/// A block quote's source without its `>` markers, and without its last line when that was
/// an attribution.
fn unquoted(source: &str, attributed: bool) -> String {
    let mut lines: Vec<&str> = source
        .lines()
        .map(|mut line| {
            while let Some(inner) = line.trim_start().strip_prefix('>') {
                line = inner.strip_prefix(' ').unwrap_or(inner);
            }
            line
        })
        .collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if attributed {
        lines.pop();
    }
    lines.join("\n")
}

/// How much of the block quote at `range` comes before a last line that names its source (a
/// dash and a space, outside code and after any tags, below at least one other line), and
/// whether it had one.
fn without_attribution(answer: &Answer, range: Range<usize>) -> (usize, bool) {
    let quote = answer.text[range.clone()].trim_end();
    let Some(newline) = quote.rfind('\n') else {
        return (quote.len(), false);
    };
    let end = range.start + quote.len();
    let mut line = quote[newline..].trim_start();
    let first = answer
        .tags
        .partition_point(|tag| tag.start < end - line.len());
    for tag in &answer.tags[first..] {
        if tag.start != end - line.len() {
            break;
        }
        line = answer.text[tag.end..end].trim_start();
    }
    let attributes = ["—", "–", "--"].iter().any(|dash| {
        line.strip_prefix(dash)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let other_text = !quote[..newline].trim().is_empty();
    if attributes && other_text && !within(&answer.code, end - line.len()) {
        (newline, true)
    } else {
        (quote.len(), false)
    }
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
        if within(&answer.code, at) {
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
    spans.sort_by_key(|(_, span)| (span.start, std::cmp::Reverse(span.end)));
    let mut covered = 0;
    for (open, span) in spans {
        if span.end > covered {
            covered = span.end;
            let source = answer
                .source_at(open)
                .zip(answer.source_at(span.end))
                .and_then(|(from, to)| body.get(from..to))
                .map(str::to_string);
            found.extend(answer.quote(span, source).map(|quote| (open, quote)));
        }
    }
}

/// `markdown`, a Page's text, without its syntax: link and image text kept, URLs dropped.
/// With `tags`, each tag outside code stays as a word of its own; without, it goes, and
/// only a block element leaves a gap. The frontmatter is stored text too, kept as written.
pub fn plain_text(markdown: &str, tags: bool) -> String {
    let mut out = String::with_capacity(markdown.len());
    let body = match split_yaml_frontmatter(markdown) {
        Some(frontmatter) => {
            out.push_str(frontmatter.inner);
            out.push('\n');
            &markdown[frontmatter.body_start..]
        }
        None => strip_bom(markdown),
    };
    walk(
        &with_whole_fences(body),
        None,
        &mut |piece, _| match piece {
            Piece::Prose(text) | Piece::Code(text) => out.push_str(text),
            Piece::Boundary | Piece::QuoteStart | Piece::QuoteEnd => out.push('\n'),
            Piece::Tag(tag) if tags => {
                out.push(' ');
                out.push_str(&tag.word());
                out.push(' ');
            }
            Piece::Tag(tag) if tag.is_block() => out.push('\n'),
            Piece::Tag(_) => {}
        },
    );
    out
}

/// `markdown` as written, but for its comments: a word that no text has stands for each, so
/// that the words around it are not read as neighbours either.
pub fn written_text(markdown: &str) -> String {
    let Some((closed, rest)) = markdown.rsplit_once("-->") else {
        return markdown.to_string();
    };
    let mut out: String = closed
        .split("-->")
        .map(|part| match part.split_once("<!--") {
            Some((before, _)) => format!("{before} \u{1} "),
            None => format!("{part}-->"),
        })
        .collect();
    out.push_str(rest);
    out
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

/// Whether `c` belongs to a script written without spaces between words (Han, Hiragana,
/// Katakana, Thai).
pub fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{e00}'..='\u{e7f}'
        | '\u{3005}'..='\u{3007}'
        | '\u{3040}'..='\u{30ff}'
        | '\u{31f0}'..='\u{31ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{ff66}'..='\u{ff9f}'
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
        let plain = |html: &str| normalize(&plain_text(html, false));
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
            normalize(&plain_text(page, false)),
            "pass to vec in a <path>. the end"
        );
        assert_eq!(
            normalize(&plain_text(page, true)),
            "pass <name> to vec <string> in a <path>. <callout\u{1}type=\"info\"> the end </callout>"
        );
        let found = extract_quotes("> you must <never> do this");
        assert_eq!(found[0].text, "you must <never> do this");
        assert!(quotes("a <Callout type=\"one two three four\"> b").is_empty());
    }

    #[test]
    fn the_text_of_an_html_block_is_markdown_outside_its_code() {
        let plain = |html: &str| normalize(&plain_text(html, false));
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
            normalize(&plain_text(page, false)),
            "title: t use bold and a link with code an image tag."
        );
    }

    #[test]
    fn html_blocks_and_table_cells_keep_their_words_apart() {
        let page = "<div>\n<p>one</p><p>two</p>\n<!-- gone\nstill gone -->\n</div>\n\n| x | y |\n|---|---|\n| 3 | 4 |";
        assert_eq!(normalize(&plain_text(page, false)), "one two x y 3 4");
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
    fn each_character_of_a_script_without_spaces_is_a_word_however_lines_wrap() {
        assert_eq!(normalize("默认\n端口。 a\nword"), "默 认 端 口 。 a word");
        assert_eq!(normalize("ค่า"), "ค่ า");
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
        let found = extract_quotes("> the words said here\n> \u{2014} Jane\n>\n");
        assert_eq!(found[0].source.as_deref(), Some("the words said here"));
    }
}
