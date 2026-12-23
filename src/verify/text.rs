//! Pull quotes out of a Markdown document, and reduce both a quote and a Page to the same
//! plain text so that they can be compared literally.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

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
    /// An HTML tag, or one that only looks like it (`<Note>`, `Vec<String>`).
    Tag {
        raw: &'a str,
        /// In lower case.
        name: &'a str,
        closing: bool,
    },
}

/// What was taken out of an HTML block before the rest of it was read as Markdown.
enum Cut {
    Tag {
        raw: String,
        name: String,
        closing: bool,
    },
    /// Text inside `<pre>`, `<code>`, `<script>` or `<style>`, which is not Markdown.
    Code(String),
}

/// A character of a private-use plane stands for each cut, so that the Markdown around it,
/// a link across a tag included, is read as one.
const FIRST_PLACEHOLDER: u32 = 0xF0000;

/// The one reading of Markdown that quotes and Pages share, so that both lose the same
/// syntax. Each piece comes with the bytes of `body` it was read from. `cuts` is given for
/// the text of an HTML block, which has no positions of its own.
fn walk(body: &str, cuts: Option<&[Cut]>, on: &mut dyn FnMut(Piece<'_>, Range<usize>)) {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let mut code_block = false;
    // An HTML block arrives line by line, and a comment can span lines.
    let mut html = String::new();
    for (event, at) in Parser::new_ext(body, options).into_offset_iter() {
        let at = if cuts.is_some() { 0..0 } else { at };
        match event {
            Event::Text(text) => emit(&text, code_block, at, cuts, on),
            Event::Code(text) => emit(&text, true, at, cuts, on),
            Event::SoftBreak | Event::HardBreak => on(Piece::Prose("\n"), at),
            // One whole tag, or a comment.
            Event::InlineHtml(tag) => scan(&tag, &mut |markup| match markup {
                Markup::Text(text) => on(Piece::Prose(text), 0..0),
                Markup::Tag { raw, name, closing } => on(
                    Piece::Tag {
                        raw,
                        name: &name,
                        closing,
                    },
                    0..0,
                ),
            }),
            // Read once only: an unfinished `<div` is an HTML block again inside itself.
            Event::Html(line) if cuts.is_some() => on(Piece::Prose(&line), at),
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
                    walk_html(&html, on);
                    html.clear();
                }
                code_block &= end != TagEnd::CodeBlock;
                on(Piece::Boundary, at);
            }
            _ => {}
        }
    }
}

/// The pieces of one HTML block: its tags, and the text between them read as Markdown.
fn walk_html(html: &str, on: &mut dyn FnMut(Piece<'_>, Range<usize>)) {
    let (mut markdown, mut cuts) = (String::new(), Vec::new());
    let mut verbatim = 0usize;
    scan(html, &mut |markup| {
        let cut = match markup {
            Markup::Text(text) if verbatim == 0 => {
                for line in text.split_inclusive('\n') {
                    // Indented HTML is not an indented code block.
                    if markdown.is_empty() || markdown.ends_with('\n') {
                        markdown.push_str(line.trim_start_matches([' ', '\t']));
                    } else {
                        markdown.push_str(line);
                    }
                }
                return;
            }
            Markup::Text(text) => {
                let mut decoded = String::new();
                push_decoded(&mut decoded, text);
                Cut::Code(decoded)
            }
            Markup::Tag { raw, name, closing } => {
                if matches!(name.as_str(), "pre" | "code" | "script" | "style") {
                    verbatim = if closing {
                        verbatim.saturating_sub(1)
                    } else {
                        verbatim + 1
                    };
                }
                Cut::Tag {
                    raw: raw.to_string(),
                    name,
                    closing,
                }
            }
        };
        // Past the end of the plane (65k tags in one block) a tag is just dropped.
        if let Some(mark) = u32::try_from(cuts.len())
            .ok()
            .and_then(|index| char::from_u32(FIRST_PLACEHOLDER + index))
        {
            markdown.push(mark);
            cuts.push(cut);
        }
    });
    walk(&markdown, Some(&cuts), on);
}

/// `text` as prose or code, with what was cut from it put back.
fn emit(
    text: &str,
    code: bool,
    at: Range<usize>,
    cuts: Option<&[Cut]>,
    on: &mut dyn FnMut(Piece<'_>, Range<usize>),
) {
    let piece = |text| {
        if code {
            Piece::Code(text)
        } else {
            Piece::Prose(text)
        }
    };
    let Some(cuts) = cuts else {
        return on(piece(text), at);
    };
    for chunk in text.split_inclusive(|c| u32::from(c) >= FIRST_PLACEHOLDER) {
        let mut before = chunk.chars();
        let cut = before
            .next_back()
            .and_then(|c| u32::from(c).checked_sub(FIRST_PLACEHOLDER))
            .and_then(|index| cuts.get(index as usize));
        let words = if cut.is_some() {
            before.as_str()
        } else {
            chunk
        };
        if !words.is_empty() {
            on(piece(words), 0..0);
        }
        match cut {
            Some(Cut::Code(text)) => on(Piece::Code(text), 0..0),
            Some(Cut::Tag { raw, name, closing }) => on(
                Piece::Tag {
                    raw,
                    name,
                    closing: *closing,
                },
                0..0,
            ),
            None => {}
        }
    }
}

fn is_inline(end: &TagEnd) -> bool {
    matches!(
        end,
        TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image
    )
}

/// The elements that separate the words on either side of them: CommonMark's HTML-block
/// names, `br` and `hgroup`. Every other tag joins them.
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

enum Markup<'a> {
    Text(&'a str),
    Tag {
        raw: &'a str,
        name: String,
        closing: bool,
    },
}

/// `html` as its tags and the text between them, comments and declarations dropped. Linear:
/// a closer that is missing once is not looked for again.
fn scan<'a>(html: &'a str, on: &mut dyn FnMut(Markup<'a>)) {
    let (mut comment_ends, mut angle_ends) = (true, true);
    let (mut text_from, mut at) = (0, 0);
    while let Some(found) = html[at..].find('<') {
        let start = at + found;
        let rest = &html[start..];
        at = start + 1;
        let (length, tag) = if rest.starts_with("<!--") {
            let end = comment_ends.then(|| rest[4..].find("-->")).flatten();
            comment_ends = end.is_some();
            match end {
                Some(end) => (end + 7, None),
                None => continue,
            }
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            let end = angle_ends.then(|| rest.find('>')).flatten();
            angle_ends = end.is_some();
            match end {
                Some(end) => (end + 1, None),
                None => continue,
            }
        } else {
            match tag_at(rest) {
                Some((length, name, closing)) => (length, Some((name, closing))),
                None => continue,
            }
        };
        if start > text_from {
            on(Markup::Text(&html[text_from..start]));
        }
        if let Some((name, closing)) = tag {
            on(Markup::Tag {
                raw: &rest[..length],
                name,
                closing,
            });
        }
        at = start + length;
        text_from = at;
    }
    if html.len() > text_from {
        on(Markup::Text(&html[text_from..]));
    }
}

/// The tag `text` starts with: its length, its name and whether it closes.
fn tag_at(text: &str) -> Option<(usize, String, bool)> {
    let closing = text.starts_with("</");
    let start = if closing { 2 } else { 1 };
    let length = text[start..]
        .find(|c: char| !c.is_ascii_alphanumeric() && !"-.:_".contains(c))
        .unwrap_or(text.len() - start);
    let after = &text[start + length..];
    if !text[start..].starts_with(|c: char| c.is_ascii_alphabetic())
        || !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>')
    {
        return None;
    }
    // A `>` inside a quoted attribute value does not end the tag; a `<` outside one means
    // this was no tag, and ends the search.
    let (mut quote, mut value_next) = (None, false);
    let end = after.char_indices().find_map(|(at, c)| {
        match quote {
            Some(open) => quote = (c != open).then_some(open),
            None if c == '>' => return Some(Some(at)),
            None if c == '<' => return Some(None),
            None if value_next && matches!(c, '"' | '\'') => {
                quote = Some(c);
                value_next = false;
            }
            None if !c.is_whitespace() => value_next = c == '=',
            None => {}
        }
        None
    })??;
    let name = text[start..start + length].to_ascii_lowercase();
    Some((start + length + end + 1, name, closing))
}

/// A tag as one word: its white space held together by a character that is not white space.
fn tag_word(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join("\u{1}")
}

/// Append `text` with its HTML entities decoded, by the Markdown parser's own entity table.
fn push_decoded(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let name = rest[1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '#')
            .filter(|&end| rest[1 + end..].starts_with(';'));
        let Some(end) = name else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        for event in Parser::new(&rest[..end + 2]) {
            if let Event::Text(decoded) = event {
                out.push_str(&decoded);
            }
        }
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
}

/// The whole answer as one text, with where its blocks end, its code and its quotes.
#[derive(Default)]
struct Answer {
    text: String,
    /// The byte ranges of `text` that are code, sorted and apart.
    code: Vec<Range<usize>>,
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

    /// Mark `text[start..]` as code, taking in the ranges inside it.
    fn mark_code(&mut self, start: usize) {
        while self.code.last().is_some_and(|range| range.start >= start) {
            self.code.pop();
        }
        self.code.push(start..self.text.len());
    }

    fn push_code(&mut self, text: &str) {
        let start = self.text.len();
        self.text.push_str(text);
        self.mark_code(start);
    }

    /// Mark `text[start..]` as a block quote, taking in the ones inside it.
    fn mark_quoted(&mut self, start: usize, source: Option<Range<usize>>) {
        while self
            .quoted
            .last()
            .is_some_and(|(range, _)| range.start >= start)
        {
            self.quoted.pop();
        }
        self.quoted.push((start..self.text.len(), source));
    }

    fn is_code(&self, at: usize) -> bool {
        let next = self.code.partition_point(|range| range.end <= at);
        self.code.get(next).is_some_and(|range| range.start <= at)
    }

    fn is_quoted(&self, at: usize) -> bool {
        let next = self.quoted.partition_point(|(range, _)| range.end <= at);
        self.quoted
            .get(next)
            .is_some_and(|(range, _)| range.start <= at)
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
    let body = strip_bom(markdown);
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
                answer.mark_quoted(start, Some(source));
                answer.line_break();
            }
        }
        Piece::Tag { raw, name, closing } => {
            let is_code = matches!(name, "pre" | "code" | "script" | "style");
            if closing && is_code {
                if let Some(start) = code.pop() {
                    answer.mark_code(start);
                }
            }
            if name == "blockquote" {
                answer.line_break();
                if !closing {
                    html_quotes.push(answer.text.len());
                } else if let Some(start) = html_quotes.pop() {
                    answer.mark_quoted(start, None);
                    answer.line_break();
                }
            } else if name == "br" {
                answer.text.push('\n');
            } else if BLOCK_ELEMENTS.contains(&name) {
                answer.line_break();
            } else {
                // A tag stays in the quote as a word; a mark in its attributes is code.
                let start = answer.text.len();
                answer.push_code(&tag_word(raw));
                answer.tags.push(start..answer.text.len());
            }
            if !closing && is_code {
                code.push(answer.text.len());
            }
        }
    });

    let mut found: Vec<(usize, Quote)> = Vec::new();
    let mut start = 0;
    for &end in answer.breaks.iter().chain([&answer.text.len()]) {
        if !answer.is_quoted(start) {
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
/// dash and a space, outside code, below at least one other line), and whether it had one.
fn without_attribution(answer: &Answer, range: Range<usize>) -> (usize, bool) {
    let quote = answer.text[range.clone()].trim_end();
    let Some(newline) = quote.rfind('\n') else {
        return (quote.len(), false);
    };
    let line = quote[newline..].trim_start();
    let attributes = ["—", "–", "--"].iter().any(|dash| {
        line.strip_prefix(dash)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let other_text = !quote[..newline].trim().is_empty();
    if attributes && other_text && !answer.is_code(range.start + quote.len() - line.len()) {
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
    walk(body, None, &mut |piece, _| match piece {
        Piece::Prose(text) | Piece::Code(text) => out.push_str(text),
        Piece::Boundary | Piece::QuoteStart | Piece::QuoteEnd => out.push('\n'),
        Piece::Tag { raw, .. } if tags => {
            out.push(' ');
            out.push_str(&tag_word(raw));
            out.push(' ');
        }
        Piece::Tag { name, .. } if BLOCK_ELEMENTS.contains(&name) => out.push('\n'),
        Piece::Tag { .. } => {}
    });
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
        let found = extract_quotes("> the words said here\n> \u{2014} Jane\n>\n");
        assert_eq!(found[0].source.as_deref(), Some("the words said here"));
    }
}
