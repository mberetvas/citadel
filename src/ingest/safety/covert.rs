//! Covert-character cleaner: invisible Unicode, BiDi controls, ANSI escapes and control chars.

use std::borrow::Cow;

use super::{RuleId, SafetyPolicy, SafetyReport};

/// Longest unterminated OSC/DCS/APC/PM/SOS sequence removed, in bytes (`ESC` included).
const MAX_STRING_SEQUENCE_BYTES: usize = 256;

const ESC: char = '\u{1b}';

/// Remove covert characters from `input`, recording each removal in `report`.
///
/// Strips ANSI escape sequences, Unicode tags, variation selectors not attached to an emoji
/// base, BiDi controls, invisible formatters, stray joiners and C0/C1 controls other than
/// `\t`, `\n` and `\r`. Code is not exempt: BiDi controls in code are the Trojan Source attack.
/// A leading BOM is left for whitespace normalization.
///
/// Returns `Cow::Borrowed` without allocating when nothing needs removing.
pub fn sanitize_covert_chars<'a>(
    input: &'a str,
    policy: &SafetyPolicy,
    report: &mut SafetyReport,
) -> Cow<'a, str> {
    if !policy.strip_covert_chars || !input.chars().any(is_covert_candidate) {
        return Cow::Borrowed(input);
    }

    let mut out: Option<String> = None;
    let mut prev: Option<char> = None;
    let mut idx = 0;
    while let Some(ch) = input[idx..].chars().next() {
        let end = idx + ch.len_utf8();
        let removal = if ch == ESC {
            Some((RuleId::CovertAnsiEscape, ansi_sequence_end(input, idx)))
        } else {
            classify(ch, idx, prev, input[end..].chars().next()).map(|rule| (rule, end))
        };

        match removal {
            Some((rule, removed_end)) => {
                out.get_or_insert_with(|| {
                    let mut kept = String::with_capacity(input.len());
                    kept.push_str(&input[..idx]);
                    kept
                });
                report.record(rule, &input[idx..removed_end]);
                prev = input[..removed_end].chars().next_back();
                idx = removed_end;
            }
            None => {
                if let Some(kept) = out.as_mut() {
                    kept.push(ch);
                }
                prev = Some(ch);
                idx = end;
            }
        }
    }

    match out {
        Some(kept) => Cow::Owned(kept),
        None => Cow::Borrowed(input),
    }
}

/// Whether `ch` might be removed; `false` for every char of clean text except kept emoji
/// variation selectors, joiners and a leading BOM.
pub(crate) fn is_covert_candidate(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\t' | '\n' | '\r'))
        || bidi(ch)
        || invisible(ch)
        || is_joiner(ch)
        || matches!(ch, '\u{fe00}'..='\u{fe0f}' | '\u{e0000}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
}

/// The rule removing `ch` at byte `idx`, given its input neighbours, or `None` to keep it.
fn classify(ch: char, idx: usize, prev: Option<char>, next: Option<char>) -> Option<RuleId> {
    match ch {
        '\t' | '\n' | '\r' => None,
        '\u{feff}' if idx == 0 => None,
        c if c.is_control() => Some(RuleId::CovertControlChar),
        '\u{e0000}'..='\u{e007f}' => Some(RuleId::CovertUnicodeTag),
        '\u{e0100}'..='\u{e01ef}' | '\u{fe00}'..='\u{fe0d}' => {
            Some(RuleId::CovertVariationSelector)
        }
        '\u{fe0e}' | '\u{fe0f}' => {
            (!prev.is_some_and(is_emoji_base)).then_some(RuleId::CovertVariationSelector)
        }
        c if bidi(c) => Some(RuleId::CovertBidi),
        c if invisible(c) => Some(RuleId::CovertZeroWidth),
        c if is_joiner(c) => {
            let stray = |n: Option<char>| n.is_none_or(|n| n.is_ascii() || is_joiner(n));
            (stray(prev) || stray(next)).then_some(RuleId::CovertZeroWidth)
        }
        _ => None,
    }
}

fn bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{061c}' | '\u{200e}' | '\u{200f}'
    )
}

fn invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{200b}' | '\u{2060}' | '\u{feff}' | '\u{ad}' | '\u{34f}' | '\u{180e}' | '\u{2061}'
            ..='\u{2064}' | '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}'
    )
}

fn is_joiner(ch: char) -> bool {
    matches!(ch, '\u{200c}' | '\u{200d}')
}

/// Chars a `U+FE0E`/`U+FE0F` presentation selector may follow: emoji blocks, keycap bases and
/// the few Latin-1/letterlike symbols with emoji presentation.
fn is_emoji_base(ch: char) -> bool {
    matches!(
        ch,
        '0'..='9'
            | '#'
            | '*'
            | '\u{a9}'
            | '\u{ae}'
            | '\u{203c}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2194}'..='\u{21aa}'
            | '\u{2300}'..='\u{27bf}'
            | '\u{2b00}'..='\u{2bff}'
            | '\u{3030}'
            | '\u{303d}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// Byte end of the escape sequence starting with `ESC` at `start`.
///
/// CSI (`ESC [`) runs to its final byte. OSC, DCS, APC, PM and SOS run to `BEL` or `ESC \`;
/// unterminated, they stop before a newline or after [`MAX_STRING_SEQUENCE_BYTES`], so a
/// stray `ESC ]` cannot swallow the page. Other escapes take their intermediates and final.
fn ansi_sequence_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let after_esc = start + 1;
    match bytes.get(after_esc) {
        Some(b'[') => {
            let mut idx = after_esc + 1;
            while bytes.get(idx).is_some_and(|b| (0x20..=0x3f).contains(b)) {
                idx += 1;
            }
            if bytes.get(idx).is_some_and(|b| (0x40..=0x7e).contains(b)) {
                idx += 1;
            }
            idx
        }
        Some(b']' | b'P' | b'_' | b'^' | b'X') => string_sequence_end(input, start),
        _ => {
            let mut idx = after_esc;
            while bytes.get(idx).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                idx += 1;
            }
            if bytes.get(idx).is_some_and(|b| (0x30..=0x7e).contains(b)) {
                idx += 1;
            }
            idx
        }
    }
}

fn string_sequence_end(input: &str, start: usize) -> usize {
    let limit = start + MAX_STRING_SEQUENCE_BYTES;
    let body_start = start + 2;
    let mut chars = input[body_start..].char_indices().peekable();
    let mut end = body_start;
    while let Some((offset, ch)) = chars.next() {
        let at = body_start + offset;
        let ch_end = at + ch.len_utf8();
        match ch {
            '\u{7}' => return ch_end,
            ESC if chars.peek().is_some_and(|(_, next)| *next == '\\') => return ch_end + 1,
            '\n' => return at,
            _ if ch_end > limit => return at,
            _ => end = ch_end,
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::super::SafetyLevel;
    use super::*;

    fn clean(input: &str) -> (String, SafetyReport) {
        let mut report = SafetyReport::default();
        let out = sanitize_covert_chars(input, &SafetyLevel::Low.policy(), &mut report);
        (out.into_owned(), report)
    }

    #[test]
    fn clean_text_is_borrowed() {
        let mut report = SafetyReport::default();
        let policy = SafetyLevel::Low.policy();
        for text in [
            "plain ASCII\twith\ttabs\r\nand lines",
            "日本語テキスト🦀 and café",
            "emoji presentation ❤\u{fe0f} keycap 1\u{fe0f}\u{20e3}",
            "family 👨\u{200d}👩\u{200d}👧 and Indic क्\u{200d}ष",
            "\u{feff}leading BOM is left to whitespace normalization",
        ] {
            let out = sanitize_covert_chars(text, &policy, &mut report);
            assert!(matches!(out, Cow::Borrowed(_)), "allocated for {text:?}");
        }
        assert_eq!(report.stripped_count, 0);
    }

    #[test]
    fn level_none_keeps_everything_borrowed() {
        let mut report = SafetyReport::default();
        let text = "a\u{202e}b\u{1b}[31mc";
        let out = sanitize_covert_chars(text, &SafetyLevel::None.policy(), &mut report);
        assert!(matches!(out, Cow::Borrowed(t) if t == text));
        assert_eq!(report.stripped_count, 0);
    }

    #[test]
    fn strips_ansi_csi_and_string_sequences() {
        let (out, report) = clean("red \u{1b}[1;31mALERT\u{1b}[0m done");
        assert_eq!(out, "red ALERT done");
        assert_eq!(report.count(RuleId::CovertAnsiEscape), 2);

        let (out, _) = clean("title\u{1b}]0;pwned\u{7}text");
        assert_eq!(out, "titletext");
        let (out, _) = clean("link \u{1b}]8;;http://evil\u{1b}\\x\u{1b}]8;;\u{1b}\\ end");
        assert_eq!(out, "link x end");
        let (out, _) = clean("a\u{1b}Pdcs body\u{1b}\\b\u{1b}_apc\u{1b}\\c\u{1b}^pm\u{1b}\\d");
        assert_eq!(out, "abcd");
        let (out, _) = clean("reset\u{1b}c after");
        assert_eq!(out, "reset after");
    }

    #[test]
    fn unterminated_string_sequences_stop_at_newline_or_256_bytes() {
        let (out, report) = clean("before\u{1b}]never ends\nnext line");
        assert_eq!(out, "before\nnext line");
        assert_eq!(report.count(RuleId::CovertAnsiEscape), 1);

        let tail = "x".repeat(1000);
        let (out, _) = clean(&format!("a\u{1b}]{tail}"));
        assert_eq!(out.len(), 1 + 1000 - 254, "ESC ] plus 254 bytes consumed");
        assert!(out.starts_with('a'));

        // Bounding never splits a multi-byte char.
        let tail = "é".repeat(300);
        let (out, _) = clean(&format!("\u{1b}]{tail}"));
        assert!(out.chars().all(|c| c == 'é'));
    }

    #[test]
    fn strips_tags_bidi_zero_width_and_controls() {
        let tags: String = "ignore"
            .chars()
            .map(|c| char::from_u32(0xE0000 + c as u32).unwrap())
            .collect();
        let (out, report) = clean(&format!("safe{tags}\u{e007f} text"));
        assert_eq!(out, "safe text");
        assert_eq!(report.count(RuleId::CovertUnicodeTag), 7);

        let (out, report) =
            clean("a\u{202a}b\u{202e}c\u{2066}d\u{2069}e\u{061c}f\u{200e}g\u{200f}h");
        assert_eq!(out, "abcdefgh");
        assert_eq!(report.count(RuleId::CovertBidi), 7);

        let invisible = [
            '\u{200b}', '\u{2060}', '\u{feff}', '\u{ad}', '\u{34f}', '\u{180e}', '\u{2061}',
            '\u{2064}', '\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}',
        ];
        let text: String = invisible.iter().flat_map(|c| ['x', *c]).collect();
        let (out, report) = clean(&text);
        assert_eq!(out, "x".repeat(invisible.len()));
        assert_eq!(
            report.count(RuleId::CovertZeroWidth),
            invisible.len() as u64
        );

        let (out, report) = clean("a\u{0}b\u{8}c\u{7f}d\u{85}e\u{9f}f\tg\nh\ri");
        assert_eq!(out, "abcdef\tg\nh\ri");
        assert_eq!(report.count(RuleId::CovertControlChar), 5);
    }

    #[test]
    fn strips_covert_chars_inside_code_too() {
        let (out, _) = clean("```rust\nlet ok = \"\u{202e}\u{2066}admin\";\n```");
        assert_eq!(out, "```rust\nlet ok = \"admin\";\n```");
    }

    #[test]
    fn variation_selectors_keep_one_after_emoji_base() {
        let (out, report) = clean("a\u{fe00}b\u{fe0d}c\u{e0100}d\u{e01ef}");
        assert_eq!(out, "abcd");
        assert_eq!(report.count(RuleId::CovertVariationSelector), 4);

        let (out, _) = clean("❤\u{fe0f}\u{fe0f} ☺\u{fe0e} #\u{fe0f}\u{20e3} 🙂\u{fe0f}");
        assert_eq!(out, "❤\u{fe0f} ☺\u{fe0e} #\u{fe0f}\u{20e3} 🙂\u{fe0f}");

        let (out, report) = clean("plain\u{fe0f} text\u{fe0e}");
        assert_eq!(out, "plain text");
        assert_eq!(report.count(RuleId::CovertVariationSelector), 2);
    }

    #[test]
    fn joiners_strip_next_to_ascii_and_in_runs() {
        let (out, report) = clean("pay\u{200d}load and x\u{200c}y");
        assert_eq!(out, "payload and xy");
        assert_eq!(report.count(RuleId::CovertZeroWidth), 2);

        let (out, _) = clean("👨\u{200d}\u{200d}\u{200c}👩");
        assert_eq!(out, "👨👩");

        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(clean(family).0, family);
        let indic = "क्\u{200d}ष और क्\u{200c}ष";
        assert_eq!(clean(indic).0, indic);
    }

    #[test]
    fn capturing_report_keeps_removed_sequences() {
        let mut report = SafetyReport::capturing();
        let policy = SafetyLevel::Low.policy();
        let out = sanitize_covert_chars("a\u{1b}[31mb\u{202e}", &policy, &mut report);
        assert_eq!(out, "ab");
        let snippets = report.snippets.expect("capturing");
        assert_eq!(snippets[0].rule_id, "covert.ansi_escape");
        assert_eq!(snippets[0].text, "\u{1b}[31m");
        assert_eq!(snippets[1].text, "\u{202e}");
    }
}
