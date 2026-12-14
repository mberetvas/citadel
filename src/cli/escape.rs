//! Terminal-safe rendering of untrusted text: control, ANSI, BiDi, zero-width, variation
//! selector and tag characters become visible escape tokens.

use std::fmt::Write as _;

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

/// Display width, in chars, of `text` once escaped.
pub fn escaped_width(text: &str) -> usize {
    format_terminal_escaped(text).chars().count()
}

/// Table column widths measured on escaped `headers` and `rows`.
pub fn escaped_column_widths(headers: &[String], rows: &[Vec<String>]) -> Vec<usize> {
    let mut widths: Vec<usize> = headers.iter().map(|h| escaped_width(h)).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(escaped_width(cell));
        }
    }
    widths
}

fn needs_escape(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{e0000}'..='\u{e007f}'
                | '\u{e0100}'..='\u{e01ef}'
        )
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

    #[test]
    fn widths_are_measured_on_escaped_text() {
        assert_eq!(escaped_width("ab\u{1b}"), 6);
        assert_eq!(escaped_width("\u{202e}"), 8);
        let headers = vec!["name".to_string(), "t".to_string()];
        let rows = vec![
            vec!["x\u{202e}".to_string(), "ok".to_string()],
            vec!["short".to_string()],
        ];
        assert_eq!(escaped_column_widths(&headers, &rows), vec![9, 2]);
    }
}
