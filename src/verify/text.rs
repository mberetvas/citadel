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
    /// The Markdown they were written as, block-quote markers removed. A quote inside HTML
    /// has none.
    pub source: Option<String>,
}

/// One step through a Markdown document with its syntax removed.
enum Piece<'a> {
    Prose(&'a str),
    /// Code, or a tag that stays text: it counts, the quote marks in it do not.
    Code(&'a str),
    Boundary,
    QuoteStart,
    QuoteEnd,
    /// `<blockquote>`, `</blockquote>`.
    HtmlQuoteStart,
    HtmlQuoteEnd,
    /// `<code>`, `<pre>`, `<script>`, `<style>` and their end tags.
    CodeStart,
    CodeEnd,
}

/// The one reading of Markdown that quotes and Pages share, so that both lose the same
/// syntax. Each piece comes with the bytes of `body` it was read from; a piece of HTML has
/// no position of its own to map back to, and comes with none.
fn walk(body: &str, mut on: impl FnMut(Piece<'_>, Range<usize>)) {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let mut code_block = false;
    // An HTML block arrives line by line, and a comment can span lines.
    let mut html = String::new();
    for (event, at) in Parser::new_ext(body, options).into_offset_iter() {
        match event {
            Event::Text(text) if code_block => on(Piece::Code(&text), at),
            Event::Text(text) => on(Piece::Prose(&text), at),
            Event::Code(text) => on(Piece::Code(&text), at),
            Event::SoftBreak | Event::HardBreak => on(Piece::Prose("\n"), at),
            // One whole tag.
            Event::InlineHtml(tag) => html_pieces(&tag, &mut |piece| on(piece, 0..0)),
            Event::Html(line) => html.push_str(&line),
            Event::Rule => on(Piece::Boundary, at),
            Event::Start(Tag::BlockQuote(_)) => on(Piece::QuoteStart, at),
            Event::End(TagEnd::BlockQuote(_)) => on(Piece::QuoteEnd, at),
            Event::Start(tag) if !is_inline(&tag.to_end()) => {
                code_block |= matches!(tag, Tag::CodeBlock(_));
                on(Piece::Boundary, at);
            }
            Event::End(end) if !is_inline(&end) => {
                if end == TagEnd::HtmlBlock {
                    html_pieces(&html, &mut |piece| on(piece, 0..0));
                    html.clear();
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

/// The HTML elements that separate the words on either side of them.
#[rustfmt::skip]
const BLOCK_ELEMENTS: &[&str] = &[
    "address", "article", "aside", "audio", "blockquote", "body", "canvas", "caption", "center",
    "col", "colgroup", "dd", "details", "dialog", "dir", "div", "dl", "dt", "fieldset",
    "figcaption", "figure", "footer", "form", "frame", "frameset", "h1", "h2", "h3", "h4", "h5",
    "h6", "head", "header", "hr", "html", "iframe", "legend", "li", "link", "main", "menu",
    "meta", "nav", "noframes", "noscript", "ol", "optgroup", "option", "p", "pre", "script",
    "search", "section", "style", "summary", "table", "tbody", "td", "template", "tfoot", "th",
    "thead", "title", "tr", "ul", "video",
];

/// The HTML elements that sit inside a line of text.
#[rustfmt::skip]
const INLINE_ELEMENTS: &[&str] = &[
    "a", "abbr", "acronym", "area", "b", "base", "bdi", "bdo", "big", "button", "circle", "cite",
    "code", "data", "datalist", "del", "dfn", "em", "embed", "font", "g", "i", "img", "input",
    "ins", "kbd", "label", "map", "mark", "math", "meter", "nobr", "object", "output", "param",
    "path", "picture", "progress", "q", "rect", "rp", "rt", "ruby", "s", "samp", "select",
    "slot", "small", "source", "span", "strike", "strong", "sub", "sup", "svg", "textarea",
    "time", "track", "tt", "u", "var", "wbr",
];

/// The pieces of a run of HTML: comments and tags dropped, the entities between them
/// decoded. A `<…>` that names no HTML element (`<name>`, `Vec<String>`) is text and stays.
fn html_pieces(html: &str, on: &mut dyn FnMut(Piece<'_>)) {
    let mut scanner = Scanner::default();
    let mut decoded = String::new();
    // Inside `<pre>`, `<script>` or `<style>` a tag does not end the block being read.
    let mut raw = 0usize;
    let mut rest = html;
    let mut emit_text = |text: &str, on: &mut dyn FnMut(Piece<'_>)| {
        decoded.clear();
        push_decoded(&mut decoded, text);
        if !decoded.is_empty() {
            on(Piece::Prose(&decoded));
        }
    };
    while let Some(start) = rest.find('<') {
        emit_text(&rest[..start], on);
        rest = &rest[start..];
        let Some((length, markup)) = scanner.markup(rest) else {
            on(Piece::Prose("<"));
            rest = &rest[1..];
            continue;
        };
        match markup {
            Markup::Comment => {}
            Markup::Unknown => on(Piece::Code(&rest[..length])),
            Markup::Declaration => on(Piece::Prose(" ")),
            Markup::Tag { name, closing } => {
                let is_raw = matches!(name.as_str(), "pre" | "script" | "style");
                if closing && is_raw {
                    raw = raw.saturating_sub(1);
                    on(Piece::CodeEnd);
                } else if closing && name == "code" {
                    on(Piece::CodeEnd);
                }
                match name.as_str() {
                    "br" => on(Piece::Prose("\n")),
                    name if !BLOCK_ELEMENTS.contains(&name) => {}
                    _ if raw > 0 => on(Piece::Prose("\n")),
                    "blockquote" if closing => on(Piece::HtmlQuoteEnd),
                    "blockquote" => on(Piece::HtmlQuoteStart),
                    _ => on(Piece::Boundary),
                }
                if !closing && is_raw {
                    raw += 1;
                    on(Piece::CodeStart);
                } else if !closing && name == "code" {
                    on(Piece::CodeStart);
                }
            }
        }
        rest = &rest[length..];
    }
    emit_text(rest, on);
}

enum Markup {
    Comment,
    /// `<!DOCTYPE …>`, `<?…>`.
    Declaration,
    /// An element HTML does not have.
    Unknown,
    Tag {
        name: String,
        closing: bool,
    },
}

/// Remembers which closers are not there, so that many unclosed openers cost one search.
#[derive(Default)]
struct Scanner {
    no_comment_end: bool,
    no_angle_end: bool,
}

impl Scanner {
    /// The comment, declaration or tag that `text` starts with, and its length.
    fn markup(&mut self, text: &str) -> Option<(usize, Markup)> {
        if let Some(comment) = text.strip_prefix("<!--") {
            if self.no_comment_end {
                return None;
            }
            let end = comment.find("-->");
            self.no_comment_end = end.is_none();
            return end.map(|end| (end + 7, Markup::Comment));
        }
        if text.starts_with("<!") || text.starts_with("<?") {
            if self.no_angle_end {
                return None;
            }
            let end = text.find('>');
            self.no_angle_end = end.is_none();
            return end.map(|end| (end + 1, Markup::Declaration));
        }
        let closing = text.starts_with("</");
        let start = if closing { 2 } else { 1 };
        let length = text[start..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .unwrap_or(text.len() - start);
        let after = &text[start + length..];
        if !text[start..].starts_with(|c: char| c.is_ascii_alphabetic())
            || !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>')
        {
            return None;
        }
        // A `>` inside a quoted attribute value does not end the tag; a `<` outside one
        // means this was no tag, and ends the search.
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
        let known = BLOCK_ELEMENTS.contains(&name.as_str())
            || INLINE_ELEMENTS.contains(&name.as_str())
            || name == "br";
        let markup = if known {
            Markup::Tag { name, closing }
        } else {
            Markup::Unknown
        };
        Some((start + length + end + 1, markup))
    }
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

/// Whether HTML has an element of this (lower case) name.
pub(super) fn is_html_element(name: &str) -> bool {
    BLOCK_ELEMENTS.contains(&name) || INLINE_ELEMENTS.contains(&name) || name == "br"
}

/// The whole answer as one text, with where its blocks end, its code and its quotes.
#[derive(Default)]
struct Answer {
    text: String,
    /// The byte ranges of `text` that are code, sorted and apart.
    code: Vec<Range<usize>>,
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
}

/// The quotes of `markdown`, in document order: one per outermost block quote, and one per
/// `"…"` or `“…”` span in prose elsewhere. An answer has no frontmatter.
pub fn extract_quotes(markdown: &str) -> Vec<Quote> {
    let body = strip_bom(markdown);
    let mut answer = Answer::default();
    // What is still open: Markdown block quotes, `<blockquote>`s and code elements. Code
    // and quotes are marked only when they close, so an unclosed one changes nothing.
    let (mut markdown_quotes, mut html_quotes, mut code) = (Vec::new(), Vec::new(), Vec::new());
    walk(body, |piece, at| match piece {
        Piece::Prose(text) => {
            if !at.is_empty() {
                answer.sources.push((answer.text.len(), text.len(), at));
            }
            answer.text.push_str(text);
        }
        Piece::Code(text) => {
            let start = answer.text.len();
            answer.text.push_str(text);
            answer.mark_code(start);
        }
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
        Piece::HtmlQuoteStart => {
            answer.line_break();
            html_quotes.push(answer.text.len());
        }
        Piece::HtmlQuoteEnd => {
            if let Some(start) = html_quotes.pop() {
                answer.mark_quoted(start, None);
            }
            answer.line_break();
        }
        Piece::CodeStart => code.push(answer.text.len()),
        Piece::CodeEnd => {
            if let Some(start) = code.pop() {
                answer.mark_code(start);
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
        let (text, attributed) = without_attribution(&answer, range.clone());
        let source = source
            .clone()
            .map(|source| unquoted(&body[source], attributed));
        push_quote(range.start, text, source, &mut found);
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, quote)| quote).collect()
}

fn push_quote(at: usize, text: &str, source: Option<String>, found: &mut Vec<(usize, Quote)>) {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.is_empty() {
        found.push((at, Quote { text, source }));
    }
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

/// The block quote at `range` without a last line that names its source (a dash and a space,
/// outside code, below at least one other line), and whether it had one.
fn without_attribution(answer: &Answer, range: Range<usize>) -> (&str, bool) {
    let quote = answer.text[range.clone()].trim_end();
    let Some(newline) = quote.rfind('\n') else {
        return (quote, false);
    };
    let line = quote[newline..].trim_start();
    let attributes = ["—", "–", "--"].iter().any(|dash| {
        line.strip_prefix(dash)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let other_text = !quote[..newline].trim().is_empty();
    if attributes && other_text && !answer.is_code(range.start + quote.len() - line.len()) {
        (&quote[..newline], true)
    } else {
        (quote, false)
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
            push_quote(open, &text[span], source, found);
        }
    }
}

/// `markdown`, a Page's text, without its syntax: link and image text kept, URLs and tags
/// dropped. The frontmatter is stored text too, and is kept as written.
pub fn plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let body = match split_yaml_frontmatter(markdown) {
        Some(frontmatter) => {
            out.push_str(frontmatter.inner);
            out.push('\n');
            &markdown[frontmatter.body_start..]
        }
        None => strip_bom(markdown),
    };
    walk(body, |piece, _| match piece {
        Piece::Prose(text) | Piece::Code(text) => out.push_str(text),
        Piece::Boundary
        | Piece::QuoteStart
        | Piece::QuoteEnd
        | Piece::HtmlQuoteStart
        | Piece::HtmlQuoteEnd => out.push('\n'),
        Piece::CodeStart | Piece::CodeEnd => {}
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
            '\u{e31}' | '\u{e34}'..='\u{e3a}' | '\u{e47}'..='\u{e4e}' | '\u{3099}' | '\u{309a}');
        let apart = space || dash || (!mark && (unit || unspaced));
        if apart && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        unit = dash || unspaced;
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
        let plain = |html: &str| normalize(&plain_text(html));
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
    fn angle_brackets_that_name_no_html_element_stay_text() {
        let plain = |markdown: &str| normalize(&plain_text(markdown));
        assert_eq!(
            plain("Pass <name> and a Vec<String> here."),
            "pass <name> and a vec<string> here."
        );
        assert_eq!(plain("<never>\nrun this"), "<never> run this");
        assert_eq!(
            quotes("> you must <never> do this"),
            ["you must <never> do this"]
        );
        assert!(quotes("a <Callout type=\"one two three four\"> b").is_empty());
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
            normalize(&plain_text(page)),
            "title: t use bold and a link with code an image tag."
        );
    }

    #[test]
    fn html_blocks_and_table_cells_keep_their_words_apart() {
        let page = "<div>\n<p>one</p><p>two</p>\n<!-- gone\nstill gone -->\n</div>\n\n| x | y |\n|---|---|\n| 3 | 4 |";
        assert_eq!(normalize(&plain_text(page)), "one two x y 3 4");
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
