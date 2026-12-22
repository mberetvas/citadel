//! Pull quotes out of a Markdown document, and reduce both a quote and a Page to the same
//! plain text so that they can be compared literally.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use crate::ingest::normalize::{split_yaml_frontmatter, strip_bom};

/// Plain, comparable text: see [`normalize`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Normalized {
    pub text: String,
    /// Byte offsets (sorted) of the `-` that stand for an en or em dash. A dash separates
    /// words, while a typed hyphen joins them.
    pub dashes: Vec<usize>,
}

/// One step through a Markdown document with its syntax removed.
enum Piece<'a> {
    Prose(&'a str),
    /// A code span: its text counts, the quote marks in it do not.
    Code(&'a str),
    /// The body of a code block: text, but not prose.
    Literal(&'a str),
    /// The text of an HTML block, its markup already dropped: text, but not prose.
    Html(&'a str),
    Boundary,
    QuoteStart,
    QuoteEnd,
}

/// The one reading of Markdown that quotes and Pages share, so that both lose the same syntax.
fn walk(markdown: &str, mut on: impl FnMut(Piece<'_>)) {
    let body = match split_yaml_frontmatter(markdown) {
        Some(frontmatter) => &markdown[frontmatter.body_start..],
        None => strip_bom(markdown),
    };
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let mut code_block = false;
    // An HTML block arrives line by line, and a comment can span lines.
    let mut html = String::new();
    for event in Parser::new_ext(body, options) {
        match event {
            Event::Text(text) if code_block => on(Piece::Literal(&text)),
            Event::Text(text) => on(Piece::Prose(&text)),
            Event::Code(text) => on(Piece::Code(&text)),
            Event::SoftBreak | Event::HardBreak => on(Piece::Prose("\n")),
            // One whole tag. What stays of it (`Vec<String>`) is not prose a quote mark can
            // open in, so it counts as code.
            Event::InlineHtml(tag) => on(Piece::Code(&strip_tags(&tag))),
            Event::Html(line) => html.push_str(&line),
            Event::Rule => on(Piece::Boundary),
            Event::Start(Tag::BlockQuote(_)) => on(Piece::QuoteStart),
            Event::End(TagEnd::BlockQuote(_)) => on(Piece::QuoteEnd),
            Event::Start(tag) if !is_inline(&tag.to_end()) => {
                code_block |= matches!(tag, Tag::CodeBlock(_));
                on(Piece::Boundary);
            }
            Event::End(end) if !is_inline(&end) => {
                if end == TagEnd::HtmlBlock {
                    on(Piece::Html(&strip_tags(&html)));
                    html.clear();
                }
                code_block &= end != TagEnd::CodeBlock;
                on(Piece::Boundary);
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

/// Drop HTML comments and tags and decode the entities between them. A `<…>` that names no
/// HTML element (`<name>`, `Vec<String>`) is text and stays.
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        push_decoded(&mut out, &rest[..start]);
        rest = &rest[start..];
        match markup(rest) {
            Some((length, gap)) => {
                out.push_str(gap);
                rest = &rest[length..];
            }
            None => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    push_decoded(&mut out, rest);
    out
}

/// The comment, declaration or tag that `text` starts with: its length, and what stands in
/// for it in plain text.
fn markup(text: &str) -> Option<(usize, &'static str)> {
    if let Some(comment) = text.strip_prefix("<!--") {
        return comment.find("-->").map(|end| (end + 7, ""));
    }
    if text.starts_with("<!") || text.starts_with("<?") {
        return text.find('>').map(|end| (end + 1, " "));
    }
    let start = if text.starts_with("</") { 2 } else { 1 };
    let length = text[start..]
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .unwrap_or(text.len() - start);
    let after = &text[start + length..];
    if !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
        return None;
    }
    let name = text[start..start + length].to_ascii_lowercase();
    let gap = match name.as_str() {
        "br" => "\n",
        name if BLOCK_ELEMENTS.contains(&name) => " ",
        name if INLINE_ELEMENTS.contains(&name) => "",
        _ => return None,
    };
    // A `>` inside a quoted attribute value does not end the tag.
    let (mut quote, mut value_next) = (None, false);
    for (at, c) in after.char_indices() {
        match quote {
            Some(open) => quote = (c != open).then_some(open),
            None if c == '>' => return Some((start + length + at + 1, gap)),
            None if value_next && matches!(c, '"' | '\'') => {
                quote = Some(c);
                value_next = false;
            }
            None if !c.is_whitespace() => value_next = c == '=',
            None => {}
        }
    }
    None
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

/// The text of the block being read, and which byte ranges of it are code spans.
#[derive(Default)]
struct Block {
    text: String,
    code: Vec<Range<usize>>,
}

/// The quotes of `markdown`, in document order, as plain text: one per outermost block
/// quote, and one per `"…"` or `“…”` span in prose elsewhere.
pub fn extract_quotes(markdown: &str) -> Vec<String> {
    let mut quotes = Vec::new();
    let mut block = Block::default();
    let mut depth = 0usize;
    walk(markdown, |piece| match piece {
        Piece::Prose(text) => block.text.push_str(text),
        Piece::Code(text) => {
            let start = block.text.len();
            block.text.push_str(text);
            block.code.push(start..block.text.len());
        }
        Piece::Literal(text) if depth > 0 => {
            let start = block.text.len();
            block.text.push_str(text);
            block.code.push(start..block.text.len());
        }
        Piece::Html(text) if depth > 0 => block.text.push_str(text),
        Piece::Literal(_) | Piece::Html(_) => {}
        Piece::Boundary if depth > 0 => block.text.push('\n'),
        Piece::Boundary => push_inline_quotes(&std::mem::take(&mut block), &mut quotes),
        Piece::QuoteStart => {
            if depth == 0 {
                push_inline_quotes(&std::mem::take(&mut block), &mut quotes);
            } else {
                block.text.push('\n');
            }
            depth += 1;
        }
        Piece::QuoteEnd => {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                push_quote(without_attribution(&block), &mut quotes);
                block = Block::default();
            }
        }
    });
    push_inline_quotes(&block, &mut quotes);
    quotes
}

fn push_quote(text: &str, quotes: &mut Vec<String>) {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.is_empty() {
        quotes.push(text);
    }
}

/// The block quote without a last line that names its source: a dash and a space, outside
/// code, below at least one other line.
fn without_attribution(block: &Block) -> &str {
    let quote = block.text.trim_end();
    let Some(newline) = quote.rfind('\n') else {
        return quote;
    };
    let line = quote[newline..].trim_start();
    let dash_at = quote.len() - line.len();
    let attributes = ["—", "–", "--"].iter().any(|dash| {
        line.strip_prefix(dash)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let other_text = !quote[..newline].trim().is_empty();
    if attributes && other_text && !block.code.iter().any(|range| range.contains(&dash_at)) {
        &quote[..newline]
    } else {
        quote
    }
}

fn push_inline_quotes(block: &Block, quotes: &mut Vec<String>) {
    let text = block.text.as_str();
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut straight = None;
    let mut curly = Vec::new();
    for (at, mark) in text.match_indices(['"', '“', '”']) {
        if block.code.iter().any(|range| range.contains(&at)) {
            continue;
        }
        let after = at + mark.len();
        match mark {
            "“" => curly.push(after),
            "”" => spans.extend(curly.pop().map(|start| start..at)),
            // Straight marks pair in order; an odd one out quotes nothing.
            _ => match straight.take() {
                Some(start) => spans.push(start..at),
                // `12"` is a unit, not the start of a quote.
                None if text[..at].ends_with(|c: char| c.is_ascii_digit()) => {}
                None => straight = Some(after),
            },
        }
    }
    // A span inside another one is part of that quote, not a quote of its own.
    spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    let mut covered = 0;
    for span in spans {
        if span.end > covered {
            covered = span.end;
            push_quote(&text[span], quotes);
        }
    }
}

/// `markdown` without its syntax: link and image text kept, URLs and tags dropped. The
/// frontmatter is stored text too, and is kept as written.
pub fn plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    if let Some(frontmatter) = split_yaml_frontmatter(markdown) {
        out.push_str(frontmatter.inner);
        out.push('\n');
    }
    walk(markdown, |piece| match piece {
        Piece::Prose(text) | Piece::Code(text) | Piece::Literal(text) | Piece::Html(text) => {
            out.push_str(text);
        }
        Piece::Boundary | Piece::QuoteStart | Piece::QuoteEnd => out.push('\n'),
    });
    out
}

/// Straight quotes, `-` for en and em dashes, single spaces, lower case.
pub fn normalize(text: &str) -> Normalized {
    let mut out = Normalized {
        text: String::with_capacity(text.len()),
        dashes: Vec::new(),
    };
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !out.text.is_empty();
            continue;
        }
        if std::mem::take(&mut space) {
            out.text.push(' ');
        }
        match ch {
            '‘' | '’' | '‚' | '‛' => out.text.push('\''),
            '“' | '”' | '„' | '‟' => out.text.push('"'),
            '–' | '—' => {
                out.dashes.push(out.text.len());
                out.text.push('-');
            }
            _ => out.text.extend(ch.to_lowercase()),
        }
    }
    out
}

/// Whether `c` belongs to a script written without spaces between words (Han, Hiragana,
/// Katakana, Thai), where every character stands as a word of its own.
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
        let plain = |html: &str| normalize(&plain_text(html)).text;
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
        let plain = |markdown: &str| normalize(&plain_text(markdown)).text;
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
            normalize(&plain_text(page)).text,
            "title: t use bold and a link with code an image tag."
        );
    }

    #[test]
    fn html_blocks_and_table_cells_keep_their_words_apart() {
        let page = "<div>\n<p>one</p><p>two</p>\n<!-- gone\nstill gone -->\n</div>\n\n| x | y |\n|---|---|\n| 3 | 4 |";
        assert_eq!(normalize(&plain_text(page)).text, "one two x y 3 4");
    }

    #[test]
    fn normalize_folds_quotes_dashes_whitespace_and_case() {
        let out = normalize("  “It’s\u{a0}HERE”\n\t—\u{2018}ok\u{2019} 1–2  ");
        assert_eq!(out.text, "\"it's here\" -'ok' 1-2");
        assert_eq!(out.dashes, [12, 19]);
    }
}
