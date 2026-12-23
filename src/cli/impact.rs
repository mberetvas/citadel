//! The text and JSON output of `citadel impact`.

use std::io::Write;

use crate::impact::Report;

use super::escape::format_terminal_escaped;
use super::plural;

/// Print `report` as pretty JSON, or as text: one block per affected Page, then the counts
/// and the warnings. In text, remote strings and file names are escaped for the terminal.
pub(super) fn write_report<W: Write>(
    out: &mut W,
    report: &Report,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, report)?;
        writeln!(out)?;
    } else {
        write_text(out, report)?;
    }
    Ok(())
}

fn write_text<W: Write>(out: &mut W, report: &Report) -> std::io::Result<()> {
    for page in &report.pages {
        write!(
            out,
            "{:<8} {}  {}",
            page.verdict.as_str(),
            format_terminal_escaped(&page.source),
            format_terminal_escaped(&page.uri)
        )?;
        if let Some(changed_at) = &page.changed_at {
            write!(out, "  ({}", format_terminal_escaped(changed_at))?;
            if let (Some(added), Some(removed)) = (page.lines_added, page.lines_removed) {
                // A `+` after a count marks a diff that was cut: there is more.
                let more = if page.diff_truncated { "+" } else { "" };
                write!(out, ", {added}{more} added, {removed}{more} removed")?;
            }
            write!(out, ")")?;
        }
        writeln!(out)?;
        for citation in &page.cited_at {
            writeln!(
                out,
                "           {}:{}",
                format_terminal_escaped(&citation.file),
                citation.line
            )?;
        }
    }
    if !report.pages.is_empty() {
        writeln!(out)?;
    }
    let s = &report.summary;
    writeln!(
        out,
        "Scanned {} file{}, {} distinct URL{}. Pages: {} gone, {} failing, {} changed, \
         {} current. URLs not in the vault: {}.",
        s.files_scanned,
        plural(s.files_scanned),
        s.urls,
        plural(s.urls),
        s.gone,
        s.failing,
        s.changed,
        s.current,
        s.not_in_vault
    )?;
    for warning in &report.warnings {
        writeln!(out, "Warning: {}", format_terminal_escaped(warning))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::impact::{AffectedPage, Citation, Summary, Verdict};

    use super::*;

    fn page(verdict: Verdict, path: &str) -> AffectedPage {
        AffectedPage {
            source: "docs".into(),
            uri: format!("https://ex.com/{path}"),
            verdict,
            changed_at: None,
            lines_added: None,
            lines_removed: None,
            diff_truncated: false,
            cited_at: vec![Citation {
                file: "a.md".into(),
                line: 3,
            }],
        }
    }

    fn written(report: &Report, json: bool) -> String {
        let mut out = Vec::new();
        write_report(&mut out, report, json).expect("write");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn prints_each_page_with_its_places_then_the_counts_and_warnings() {
        let changed = |path: &str, counts: Option<(u64, u64)>, diff_truncated| AffectedPage {
            changed_at: Some("2026-12-01T00:00:00Z".into()),
            lines_added: counts.map(|c| c.0),
            lines_removed: counts.map(|c| c.1),
            diff_truncated,
            ..page(Verdict::Changed, path)
        };
        let report = Report {
            pages: vec![
                page(Verdict::Gone, "g"),
                page(Verdict::Failing, "f"),
                changed("c", Some((2, 1)), false),
                changed("t", Some((5, 0)), true),
                changed("o", None, false),
            ],
            summary: Summary {
                files_scanned: 2,
                urls: 3,
                gone: 4,
                failing: 5,
                changed: 6,
                current: 7,
                not_in_vault: 8,
            },
            warnings: vec!["first".into(), "second".into()],
        };
        assert_eq!(
            written(&report, false),
            "gone     docs  https://ex.com/g\n           a.md:3\n\
             failing  docs  https://ex.com/f\n           a.md:3\n\
             changed  docs  https://ex.com/c  (2026-12-01T00:00:00Z, 2 added, 1 removed)\n\
             \x20          a.md:3\n\
             changed  docs  https://ex.com/t  (2026-12-01T00:00:00Z, 5+ added, 0+ removed)\n\
             \x20          a.md:3\n\
             changed  docs  https://ex.com/o  (2026-12-01T00:00:00Z)\n\
             \x20          a.md:3\n\
             \n\
             Scanned 2 files, 3 distinct URLs. Pages: 4 gone, 5 failing, 6 changed, \
             7 current. URLs not in the vault: 8.\n\
             Warning: first\n\
             Warning: second\n"
        );
    }

    #[test]
    fn prints_json_under_these_names() {
        let report = Report {
            pages: vec![AffectedPage {
                changed_at: Some("t".into()),
                lines_added: Some(2),
                lines_removed: Some(1),
                diff_truncated: true,
                ..page(Verdict::Changed, "c")
            }],
            summary: Summary {
                files_scanned: 1,
                urls: 2,
                gone: 3,
                failing: 4,
                changed: 5,
                current: 6,
                not_in_vault: 7,
            },
            warnings: vec!["w\u{1b}".into()],
        };
        let json: serde_json::Value = serde_json::from_str(&written(&report, true)).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "pages": [{
                    "source": "docs", "uri": "https://ex.com/c", "verdict": "changed",
                    "changed_at": "t", "lines_added": 2, "lines_removed": 1,
                    "diff_truncated": true, "cited_at": [{"file": "a.md", "line": 3}]
                }],
                "summary": {
                    "files_scanned": 1, "urls": 2, "gone": 3, "failing": 4, "changed": 5,
                    "current": 6, "not_in_vault": 7
                },
                "warnings": ["w\u{1b}"]
            })
        );
    }

    #[test]
    fn prints_only_the_counts_when_nothing_is_affected() {
        let report = Report {
            pages: Vec::new(),
            summary: Summary {
                files_scanned: 1,
                urls: 1,
                ..Summary::default()
            },
            warnings: Vec::new(),
        };
        assert_eq!(
            written(&report, false),
            "Scanned 1 file, 1 distinct URL. Pages: 0 gone, 0 failing, 0 changed, 0 current. \
             URLs not in the vault: 0.\n"
        );
        let json = written(&report, true);
        assert!(json.starts_with("{\n") && json.ends_with("}\n"), "{json:?}");
    }

    #[test]
    fn escapes_every_stored_string_and_file_name() {
        let mut hostile = page(Verdict::Changed, "u\u{202e}");
        hostile.source = "s\u{1b}".into();
        hostile.changed_at = Some("t\u{7}".into());
        hostile.cited_at[0].file = "f\u{8}".into();
        let report = Report {
            pages: vec![hostile],
            summary: Summary::default(),
            warnings: vec!["w\u{c}".into()],
        };
        let text = written(&report, false);
        for escaped in ["u\\u{202E}", "s\\x1b", "(t\\x07", "f\\x08:3", "w\\x0c"] {
            assert!(text.contains(escaped), "{escaped}: {text}");
        }
    }
}
