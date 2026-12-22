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
    /// The body of a code block or an HTML block: text, but not prose.
    Literal(&'a str),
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
            Event::InlineHtml(tag) if tag.starts_with("<br") => on(Piece::Prose("\n")),
            Event::InlineHtml(tag) => on(Piece::Prose(&strip_tags(&tag, ""))),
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
                    on(Piece::Literal(&strip_tags(&html, " ")));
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

/// Drop HTML comments and tags, putting `gap` where a tag was. A `<` that starts no tag stays.
fn strip_tags(html: &str, gap: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let opens_tag = rest[1..]
            .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        let close = if rest.starts_with("<!--") { "-->" } else { ">" };
        match rest.find(close) {
            Some(end) if opens_tag => {
                out.push_str(gap);
                rest = &rest[end + close.len()..];
            }
            _ => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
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
        Piece::Literal(text) if depth > 0 => block.text.push_str(text),
        Piece::Literal(_) => {}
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
                push_quote(without_attribution(&block.text), &mut quotes);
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

fn without_attribution(quote: &str) -> &str {
    let quote = quote.trim_end();
    let last = quote.rfind('\n').map_or(0, |newline| newline + 1);
    let line = quote[last..].trim_start();
    if line.starts_with('—') || line.starts_with('–') || line.starts_with("--") {
        &quote[..last]
    } else {
        quote
    }
}

fn push_inline_quotes(block: &Block, quotes: &mut Vec<String>) {
    let text = block.text.as_str();
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut straight = None;
    let mut curly = None;
    for (at, mark) in text.match_indices(['"', '“', '”']) {
        if block.code.iter().any(|range| range.contains(&at)) {
            continue;
        }
        let after = at + mark.len();
        match mark {
            "“" => curly = Some(after),
            "”" => spans.extend(curly.take().map(|start| start..at)),
            _ => {
                // A straight mark says by its neighbours which way it faces; `12"` opens nothing.
                let prev = text[..at].chars().next_back();
                let next = text[after..].chars().next();
                let can_close = prev.is_some_and(|c| !c.is_whitespace())
                    && next.is_none_or(|c| !c.is_alphanumeric());
                let can_open = next.is_some_and(|c| !c.is_whitespace())
                    && prev.is_none_or(|c| !c.is_alphanumeric());
                if let Some(start) = straight.filter(|_| can_close) {
                    spans.push(start..at);
                    straight = None;
                } else if can_open {
                    straight = Some(after);
                }
            }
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

/// `markdown` without its syntax: link and image text kept, URLs and tags dropped.
pub fn plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    walk(markdown, |piece| match piece {
        Piece::Prose(text) | Piece::Code(text) | Piece::Literal(text) => out.push_str(text),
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
        assert!(quotes("> — Jane").is_empty());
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
            "use bold and a link with code an image tag."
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
