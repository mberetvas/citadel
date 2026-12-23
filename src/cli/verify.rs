//! The text report of `citadel verify`.

use std::io::Write;

use super::escape::format_terminal_escaped;
use crate::verify::{Report, Verdict};

/// How much of a quote one report line shows.
const SHOWN_QUOTE_CHARS: usize = 60;

fn label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Verified => "verified",
        Verdict::Outdated => "outdated",
        Verdict::Removed => "removed",
        Verdict::Missing => "missing",
    }
}

/// One line per quote and a summary line. Quote and Page text is remote: all of it is escaped.
pub(super) fn write_report<W: Write>(out: &mut W, report: &Report) -> std::io::Result<()> {
    for quote in &report.quotes {
        let mut shown: String = quote.text.chars().take(SHOWN_QUOTE_CHARS).collect();
        if shown.len() < quote.text.len() {
            shown.truncate(shown.trim_end().len());
            shown.push('…');
        }
        write!(
            out,
            "{:<8}  \"{}\"",
            label(quote.verdict),
            format_terminal_escaped(&shown)
        )?;
        if let (Some(source), Some(uri), Some(status), Some(changed_at), Some(pages)) = (
            &quote.source,
            &quote.uri,
            &quote.page_status,
            &quote.changed_at,
            quote.matching_pages,
        ) {
            write!(
                out,
                "  {} {} ({status}, changed {changed_at}",
                format_terminal_escaped(source),
                format_terminal_escaped(uri)
            )?;
            if pages > 1 {
                write!(out, "; {pages} pages match")?;
            }
            write!(out, ")")?;
        }
        writeln!(out)?;
    }
    let tally = &report.summary;
    writeln!(
        out,
        "{} checked: {} verified, {} outdated, {} removed, {} missing; {} skipped",
        tally.checked, tally.verified, tally.outdated, tally.removed, tally.missing, tally.skipped
    )
}
