//! Terminal-safe rendering of untrusted text: control, ANSI, BiDi, zero-width, variation
//! selector and tag characters become visible escape tokens.

use std::fmt::Write as _;

use crate::ingest::safety::covert::is_covert_candidate;

/// Render `text` with every covert or control character replaced by a visible token:
/// ASCII controls (including `ESC` and `DEL`) as `\xNN`, the rest as `\u{XXXX}`.
pub fn format_terminal_escaped(text: &str) -> String {
    if !text.chars().any(needs_escape) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        if !needs_escape(ch) {
            out.push(ch);
        } else if ch.is_ascii() {
            let _ = write!(out, "\\x{:02x}", u32::from(ch));
        } else {
            let _ = write!(out, "\\u{{{:04X}}}", u32::from(ch));
        }
    }
    out
}

/// `json` with every char [`format_terminal_escaped`] would replace written as a `\u`
/// escape instead, so it prints safely and reads back as the same values. Line feeds stay:
/// in serialized JSON they are layout, never part of a string.
pub fn escape_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch == '\n' || !needs_escape(ch) {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Every char the sanitizer treats as covert, every control char (`\t`, `\n`, `\r`
/// included), and the U+2028/U+2029 line separators.
fn needs_escape(ch: char) -> bool {
    ch.is_control() || is_covert_candidate(ch) || matches!(ch, '\u{2028}' | '\u{2029}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_ascii_controls_and_esc() {
        assert_eq!(
            format_terminal_escaped("a\u{1b}[31mb\u{7}c\u{0}d\u{7f}"),
            "a\\x1b[31mb\\x07c\\x00d\\x7f"
        );
        assert_eq!(
            format_terminal_escaped("tab\there\nline\r"),
            "tab\\x09here\\x0aline\\x0d"
        );
    }

    #[test]
    fn escapes_unicode_covert_characters() {
        assert_eq!(format_terminal_escaped("x\u{85}y"), "x\\u{0085}y");
        assert_eq!(
            format_terminal_escaped("\u{202e}evil\u{2066}"),
            "\\u{202E}evil\\u{2066}"
        );
        assert_eq!(
            format_terminal_escaped("a\u{200b}b\u{200d}c\u{feff}d\u{ad}"),
            "a\\u{200B}b\\u{200D}c\\u{FEFF}d\\u{00AD}"
        );
        assert_eq!(
            format_terminal_escaped("v\u{fe0f}\u{e0100}t\u{e0041}"),
            "v\\u{FE0F}\\u{E0100}t\\u{E0041}"
        );
    }

    #[test]
    fn leaves_visible_text_alone() {
        let text = "Café 日本語 🦀 \\ path/to {braces}";
        assert_eq!(format_terminal_escaped(text), text);
    }
}
