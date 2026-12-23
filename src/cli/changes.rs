//! The text and JSON output of `citadel changes`.

use std::io::Write;

use crate::changes::{DiffState, Rank, Report, SignalKind, Summary};
use crate::cli::escape::format_terminal_escaped;

/// Write the report as JSON, or as text with every remote string escaped for the terminal.
pub(super) fn write_report<W: Write>(
    report: &Report,
    json: bool,
    out: &mut W,
) -> anyhow::Result<()> {
    if json {
        serde_json::to_writer_pretty(&mut *out, report)?;
        writeln!(out)?;
    } else {
        write_text(report, out)?;
    }
    Ok(())
}

/// The report as text.
fn write_text<W: Write>(report: &Report, out: &mut W) -> std::io::Result<()> {
    let esc = format_terminal_escaped;
    for change in &report.changes {
        writeln!(
            out,
            "{}  {}  {}",
            label(change.rank),
            esc(&change.source),
            esc(&change.uri)
        )?;
        let counts = match (change.lines_added, change.lines_removed) {
            (Some(added), Some(removed)) => format!(", +{added}/-{removed}"),
            _ => String::new(),
        };
        writeln!(
            out,
            "  {} (changed {}{counts})",
            esc(&change.title),
            esc(&change.changed_at)
        )?;
        for signal in &change.signals {
            let items: Vec<String> = signal.evidence.iter().map(|e| esc(e)).collect();
            let (label, join) = match signal.kind {
                SignalKind::RemovedCode => ("removed code", ", "),
                SignalKind::RemovedHeading => ("removed heading", " | "),
                SignalKind::Deprecation => ("deprecation", " | "),
            };
            write!(out, "  {label}: {}", items.join(join))?;
            let more = signal.total - signal.evidence.len();
            if more > 0 {
                write!(out, " (+{more} more)")?;
            }
            writeln!(out)?;
        }
        let gap = match change.diff {
            DiffState::Complete => None,
            DiffState::Truncated => {
                Some("diff cut at 64 KB, counts and signals cover only that part")
            }
            DiffState::Omitted => Some("diff omitted by a safety policy change, may miss signals"),
            DiffState::Unmatched => Some("diff does not match the stored page, may miss signals"),
        };
        if let Some(gap) = gap {
            writeln!(out, "  {gap}")?;
        }
    }
    let Summary {
        likely_breaking,
        routine,
        incomplete,
        omitted,
    } = report.summary;
    writeln!(out, "{likely_breaking} likely breaking, {routine} routine")?;
    if incomplete > 0 {
        writeln!(
            out,
            "{incomplete} with an incomplete diff, may miss signals"
        )?;
    }
    if omitted > 0 {
        writeln!(out, "{omitted} left out by --limit")?;
    }
    Ok(())
}

fn label(rank: Rank) -> &'static str {
    match rank {
        Rank::LikelyBreaking => "likely breaking",
        Rank::Routine => "routine",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{Change, Signal};

    fn change(diff: DiffState) -> Change {
        Change {
            source: "s\u{1b}".into(),
            uri: "u\u{1b}".into(),
            title: "t\u{1b}".into(),
            page_status: "active".into(),
            changed_at: "now\u{1b}".into(),
            rank: Rank::LikelyBreaking,
            lines_added: matches!(diff, DiffState::Complete | DiffState::Truncated).then_some(1),
            lines_removed: matches!(diff, DiffState::Complete | DiffState::Truncated).then_some(2),
            diff,
            signals: Vec::new(),
        }
    }

    fn signal(kind: SignalKind, evidence: &[&str], total: usize) -> Signal {
        Signal {
            kind,
            total,
            evidence: evidence.iter().map(|e| e.to_string()).collect(),
        }
    }

    fn text(report: &Report, json: bool) -> String {
        let mut out = Vec::new();
        write_report(report, json, &mut out).expect("write");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn text_shows_every_part_of_a_change_and_the_summary() {
        let mut first = change(DiffState::Complete);
        first.signals = vec![
            signal(SignalKind::RemovedCode, &["a\u{1b}", "b"], 2),
            signal(SignalKind::RemovedHeading, &["c", "d"], 5),
            signal(SignalKind::Deprecation, &["e", "f"], 3),
        ];
        let mut second = change(DiffState::Truncated);
        second.rank = Rank::Routine;
        let report = Report {
            changes: vec![
                first,
                second,
                change(DiffState::Omitted),
                change(DiffState::Unmatched),
            ],
            summary: Summary {
                likely_breaking: 3,
                routine: 1,
                incomplete: 3,
                omitted: 7,
            },
        };
        let at = |rank: &str, counts: &str| {
            format!("{rank}  s\\x1b  u\\x1b\n  t\\x1b (changed now\\x1b{counts})\n")
        };
        let head = |rank: &str| at(rank, ", +1/-2");
        let expected = [
            head("likely breaking"),
            "  removed code: a\\x1b, b\n".into(),
            "  removed heading: c | d (+3 more)\n".into(),
            "  deprecation: e | f (+1 more)\n".into(),
            head("routine"),
            "  diff cut at 64 KB, counts and signals cover only that part\n".into(),
            at("likely breaking", ""),
            "  diff omitted by a safety policy change, may miss signals\n".into(),
            at("likely breaking", ""),
            "  diff does not match the stored page, may miss signals\n".into(),
            "3 likely breaking, 1 routine\n".into(),
            "3 with an incomplete diff, may miss signals\n".into(),
            "7 left out by --limit\n".into(),
        ]
        .concat();
        assert_eq!(text(&report, false), expected);
    }

    #[test]
    fn nothing_to_add_prints_only_the_counts_and_json_ends_with_a_newline() {
        let report = Report::default();
        assert_eq!(text(&report, false), "0 likely breaking, 0 routine\n");
        let one_each = Report {
            changes: Vec::new(),
            summary: Summary {
                incomplete: 1,
                omitted: 1,
                ..Summary::default()
            },
        };
        assert_eq!(
            text(&one_each, false),
            "0 likely breaking, 0 routine\n\
             1 with an incomplete diff, may miss signals\n1 left out by --limit\n"
        );
        let json = text(&report, true);
        assert!(json.starts_with("{\n") && json.ends_with("}\n"), "{json}");
    }
}
