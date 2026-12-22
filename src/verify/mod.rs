//! Check the quotes of an answer against the stored Pages (`citadel verify`).

pub mod text;

use std::io::{Read, Write};

use serde::Serialize;

use self::text::{extract_quotes, normalize, plain_text, Normalized};
use crate::cli::escape::format_terminal_escaped;
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::{all_sources, read_vault};

/// Pages (or revisions) read in one timed read.
const BATCH_PAGES: usize = 200;
/// A batch also ends once its text reaches this many bytes.
const BATCH_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Verified,
    Outdated,
    Removed,
    Missing,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Outdated => "outdated",
            Self::Removed => "removed",
            Self::Missing => "missing",
        }
    }
}

/// One checked quote; the location fields are `None` when it is `missing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuoteCheck {
    pub text: String,
    pub verdict: Verdict,
    pub source: Option<String>,
    pub uri: Option<String>,
    pub page_status: Option<String>,
    pub changed_at: Option<String>,
    pub matching_pages: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub checked: usize,
    pub verified: usize,
    pub outdated: usize,
    pub removed: usize,
    pub missing: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub quotes: Vec<QuoteCheck>,
    pub summary: Tally,
}

/// Most bytes of an answer that are read.
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// How much of a quote one report line shows.
const SHOWN_QUOTE_CHARS: usize = 60;

/// The answer to check. A stream that holds more than 1 MiB is refused after one byte past
/// the limit; bytes that are not UTF-8 are replaced.
pub fn read_document<R: Read>(reader: R) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(VaultError::Validation(
            "input is larger than 1 MiB".to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// One line per quote and a summary line. Quote and Page text is remote: all of it is escaped.
pub fn write_report<W: Write>(out: &mut W, report: &Report) -> std::io::Result<()> {
    for quote in &report.quotes {
        let mut shown: String = quote.text.chars().take(SHOWN_QUOTE_CHARS).collect();
        if shown.len() < quote.text.len() {
            shown.truncate(shown.trim_end().len());
            shown.push('…');
        }
        write!(
            out,
            "{:<8}  \"{}\"",
            quote.verdict.as_str(),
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

/// Check every quote of `markdown` with at least `min_words` words against the Pages of
/// `sources` (every Source when empty). Reads only; a missing vault is not created.
pub fn verify(
    config: &VaultConfig,
    markdown: &str,
    sources: &[String],
    min_words: usize,
) -> Result<Report> {
    let scope = source_scope(config, sources)?;
    let mut report = Report::default();
    let mut quotes = Vec::new();
    for text in extract_quotes(markdown) {
        let fragments = fragments(&text);
        let words = fragments
            .iter()
            .flat_map(|f| f.split(' '))
            .filter(|w| w.chars().any(char::is_alphanumeric))
            .count();
        if words < min_words.max(1) {
            report.summary.skipped += 1;
        } else {
            quotes.push(Search {
                text,
                fragments,
                active: None,
                inactive: None,
                removed: None,
            });
        }
    }
    if !quotes.is_empty() {
        for_each_stored(config, PAGES_SQL, scope.as_deref(), |page| {
            let body = normalize(&plain_text(&page.body));
            for quote in &mut quotes {
                if contains(&body, &quote.fragments) {
                    let slot = if page.status == "active" {
                        &mut quote.active
                    } else {
                        &mut quote.inactive
                    };
                    Found::add(slot, page);
                }
            }
        })?;
    }
    // Deleted text only matters for a quote that no stored content has.
    if quotes.iter().any(Search::unstored) {
        for_each_stored(config, REVISIONS_SQL, scope.as_deref(), |revision| {
            let runs: Vec<Normalized> = deleted_runs(&revision.body)
                .iter()
                .map(|run| normalize(&plain_text(run)))
                .collect();
            for quote in quotes.iter_mut().filter(|q| q.unstored()) {
                if runs.iter().any(|run| contains(run, &quote.fragments)) {
                    Found::add(&mut quote.removed, revision);
                }
            }
        })?;
    }

    for quote in quotes {
        let check = quote.into_check();
        report.summary.checked += 1;
        *match check.verdict {
            Verdict::Verified => &mut report.summary.verified,
            Verdict::Outdated => &mut report.summary.outdated,
            Verdict::Removed => &mut report.summary.removed,
            Verdict::Missing => &mut report.summary.missing,
        } += 1;
        report.quotes.push(check);
    }
    Ok(report)
}

/// The ids of the named Sources as a JSON array, or `None` for every Source.
fn source_scope(config: &VaultConfig, names: &[String]) -> Result<Option<String>> {
    if names.is_empty() {
        return Ok(None);
    }
    let known = all_sources(config)?;
    let ids = names
        .iter()
        .map(|name| {
            known
                .iter()
                .find(|source| source.name == *name)
                .map(|source| source.id.to_string())
                .ok_or_else(|| VaultError::NotFound(format!("source '{name}' not found")))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(format!("[{}]", ids.join(","))))
}

// Both reads page by row id. `CROSS JOIN` keeps the id table outermost and `+` keeps the
// Source index out, so a batch stops at its last row instead of sorting the whole vault.
const PAGES_SQL: &str = "SELECT p.id, s.name, p.uri, p.status, p.last_changed_at, p.content_md
     FROM pages p CROSS JOIN sources s ON s.id = p.source_id
     WHERE p.id > ?1 AND (?2 IS NULL OR +p.source_id IN (SELECT value FROM json_each(?2)))
     ORDER BY p.id";

const REVISIONS_SQL: &str =
    "SELECT r.page_id, s.name, p.uri, p.status, r.changed_at, r.unified_diff
     FROM page_revisions r
     CROSS JOIN pages p ON p.id = r.page_id
     CROSS JOIN sources s ON s.id = p.source_id
     WHERE r.page_id > ?1 AND (?2 IS NULL OR +p.source_id IN (SELECT value FROM json_each(?2)))
     ORDER BY r.page_id";

/// One Page, or its last change, as read from the vault.
struct Stored {
    id: i64,
    source: String,
    uri: String,
    status: String,
    changed_at: String,
    body: String,
}

/// Hand every row of `sql` to `on`, one batch per timed read, so that neither memory nor the
/// read timeout grows with the vault; `on` runs outside the read.
fn for_each_stored(
    config: &VaultConfig,
    sql: &str,
    scope: Option<&str>,
    mut on: impl FnMut(&Stored),
) -> Result<()> {
    let mut after = i64::MIN;
    loop {
        let batch = read_vault(
            config,
            || Ok(Vec::new()),
            |conn| {
                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query(rusqlite::params![after, scope])?;
                let (mut batch, mut bytes) = (Vec::new(), 0);
                while batch.len() < BATCH_PAGES && bytes < BATCH_BYTES {
                    let Some(row) = rows.next()? else {
                        break;
                    };
                    let body: String = row.get(5)?;
                    bytes += body.len();
                    batch.push(Stored {
                        id: row.get(0)?,
                        source: row.get(1)?,
                        uri: row.get(2)?,
                        status: row.get(3)?,
                        changed_at: row.get(4)?,
                        body,
                    });
                }
                Ok(batch)
            },
        )?;
        let Some(last) = batch.last() else {
            return Ok(());
        };
        after = last.id;
        batch.iter().for_each(&mut on);
    }
}

/// The Page a verdict names, and how many Pages of its tier matched.
struct Found {
    source: String,
    uri: String,
    status: String,
    changed_at: String,
    pages: usize,
}

impl Found {
    /// Count `stored`, and name it when it sorts first by Source name, then URI.
    fn add(slot: &mut Option<Self>, stored: &Stored) {
        let named = |pages| Self {
            source: stored.source.clone(),
            uri: stored.uri.clone(),
            status: stored.status.clone(),
            changed_at: stored.changed_at.clone(),
            pages,
        };
        match slot {
            None => *slot = Some(named(1)),
            Some(found) if (&stored.source, &stored.uri) < (&found.source, &found.uri) => {
                *found = named(found.pages + 1);
            }
            Some(found) => found.pages += 1,
        }
    }
}

/// A quote being looked for.
struct Search {
    text: String,
    fragments: Vec<String>,
    active: Option<Found>,
    inactive: Option<Found>,
    removed: Option<Found>,
}

impl Search {
    fn unstored(&self) -> bool {
        self.active.is_none() && self.inactive.is_none()
    }

    fn into_check(self) -> QuoteCheck {
        let (verdict, found) = match (self.active, self.inactive, self.removed) {
            (Some(found), ..) => (Verdict::Verified, Some(found)),
            (None, Some(found), _) => (Verdict::Outdated, Some(found)),
            (None, None, Some(found)) => (Verdict::Removed, Some(found)),
            (None, None, None) => (Verdict::Missing, None),
        };
        let mut check = QuoteCheck {
            text: self.text,
            verdict,
            source: None,
            uri: None,
            page_status: None,
            changed_at: None,
            matching_pages: None,
        };
        if let Some(found) = found {
            check.source = Some(found.source);
            check.uri = Some(found.uri);
            check.page_status = Some(found.status);
            check.changed_at = Some(found.changed_at);
            check.matching_pages = Some(found.pages);
        }
        check
    }
}

/// The quote as the pieces to find in order: split at `...`, `…`, `[...]` and `[…]`, with the
/// punctuation at each end dropped.
fn fragments(quote: &str) -> Vec<String> {
    normalize(quote)
        .text
        .replace("[...]", "...")
        .replace("[…]", "...")
        .replace('…', "...")
        .split("...")
        .map(trim_punctuation)
        .filter(|fragment| !fragment.is_empty())
        .map(str::to_string)
        .collect()
}

/// Signs that change a value (`-1`, `c++`, `$HOME`, `50%`) stay.
fn trim_punctuation(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim_matches([
            ' ', '.', ',', ';', ':', '!', '?', '"', '\'', '(', ')', '[', ']',
        ]);
        // A free-standing dash is punctuation; an attached one is part of `-1` or `--force`.
        let trimmed = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        let trimmed = trimmed.strip_suffix(" -").unwrap_or(trimmed);
        if trimmed == "-" {
            return "";
        }
        if trimmed == text {
            return text;
        }
        text = trimmed;
    }
}

/// Whether every fragment occurs in `body`, in order, each on word boundaries.
fn contains(body: &Normalized, fragments: &[String]) -> bool {
    let mut from = 0;
    !fragments.is_empty()
        && fragments.iter().all(|fragment| {
            while let Some(at) = body.text[from..].find(fragment.as_str()) {
                let start = from + at;
                let end = start + fragment.len();
                if is_boundary(body, start) && is_boundary(body, end) {
                    from = end;
                    return true;
                }
                from = start + body.text[start..].chars().next().map_or(1, char::len_utf8);
            }
            false
        })
}

/// Whether the byte offset `at` does not cut a word. An apostrophe or a typed hyphen between
/// letters joins them (`can't`, `read-only`), as `.` and `,` join digits (`1.5`): a quote
/// that stops there would say something else than the Page.
fn is_boundary(body: &Normalized, at: usize) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut before = body.text[..at].char_indices().rev();
    let mut after = body.text[at..].char_indices();
    let (Some((prev_at, prev)), Some((_, next))) = (before.next(), after.next()) else {
        return true;
    };
    if word(prev) && word(next) {
        return false;
    }
    let joins = |mark_at: usize, mark: char, left: char, right: char| match mark {
        '\'' => word(left) && word(right),
        '-' => word(left) && word(right) && body.dashes.binary_search(&mark_at).is_err(),
        '.' | ',' => left.is_ascii_digit() && right.is_ascii_digit(),
        _ => false,
    };
    let cut_after_mark = before
        .next()
        .is_some_and(|(_, left)| joins(prev_at, prev, left, next));
    let cut_before_mark = after
        .next()
        .is_some_and(|(_, right)| joins(at, next, prev, right));
    !cut_after_mark && !cut_before_mark
}

/// The consecutive `-` lines of each hunk, each run as one text.
fn deleted_runs(diff: &str) -> Vec<String> {
    let mut runs = Vec::new();
    let mut run = String::new();
    let mut in_hunk = false;
    // The sentinel closes a run that reaches the end of the diff.
    for line in diff.lines().chain(["@@"]) {
        match line.strip_prefix('-') {
            Some(deleted) if in_hunk => {
                run.push_str(deleted);
                run.push('\n');
            }
            _ => {
                in_hunk |= line.starts_with("@@");
                if !run.is_empty() {
                    runs.push(std::mem::take(&mut run));
                }
            }
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_rw_db;
    use crate::error::VaultError;
    use crate::sources::{AddSourceParams, MutationPolicy, SourceLifecycle};
    use tempfile::{tempdir, TempDir};

    fn vault(pages: &[(&str, &str, &str, &str)]) -> (TempDir, VaultConfig) {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES
                 (1, 'alpha', 'web', 'https://alpha.example.com/'),
                 (2, 'beta', 'local', '/tmp/beta');",
        )
        .expect("seed sources");
        for (source, uri, status, body) in pages {
            conn.execute(
                "INSERT INTO pages (source_id, uri, content_md, content_hash, status, last_changed_at)
                 VALUES ((SELECT id FROM sources WHERE name = ?1), ?2, ?4, ?2, ?3,
                         '2026-11-01T00:00:00Z')",
                [source, uri, status, body],
            )
            .expect("seed page");
        }
        (dir, config)
    }

    fn check(config: &VaultConfig, answer: &str) -> Report {
        verify(config, answer, &[], 4).expect("verify")
    }

    fn verdicts(config: &VaultConfig, quotes: &[&str]) -> Vec<Verdict> {
        let answer: String = quotes
            .iter()
            .map(|q| format!("> {q}\n\ntext\n\n"))
            .collect();
        check(config, &answer)
            .quotes
            .iter()
            .map(|q| q.verdict)
            .collect()
    }

    fn one(config: &VaultConfig, quote: &str) -> Verdict {
        verdicts(config, &[quote])[0]
    }

    #[test]
    fn markdown_inside_the_page_text_does_not_hide_a_quote() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "The **daemon** reads [the vault](https://e.example/) with `SQLite`\nand \u{201c}never\u{201d} writes\u{2014}ever.",
        )]);
        assert_eq!(
            one(
                &config,
                "the daemon reads the vault with sqlite and \"never\" writes—ever"
            ),
            Verdict::Verified
        );
    }

    #[test]
    fn a_match_is_literal_and_ends_on_word_boundaries() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "You can't run the read-only server on port 4317.5 today\u{2014}not yet.",
        )]);
        for present in [
            "run the read-only server on port",
            "\u{2026}read-only server on port 4317.5!",
            "port 4317.5 today\u{2014}not yet",
            "server on port 4317.5 today",
        ] {
            assert_eq!(one(&config, present), Verdict::Verified, "{present}");
        }
        for absent in [
            "You can run the read",
            "You can run the read-only",
            "un the read-only server on",
            "can't run the read",
            "server on port 4317",
            "run the writable server on",
        ] {
            assert_eq!(one(&config, absent), Verdict::Missing, "{absent}");
        }
    }

    #[test]
    fn ellipses_split_a_quote_into_ordered_fragments_of_one_page() {
        let (_dir, config) = vault(&[
            (
                "alpha",
                "a",
                "active",
                "First install the tool, then run it twice.",
            ),
            ("alpha", "b", "active", "Then remove the cache."),
        ]);
        for elision in ["...", "…", "[...]", "[…]"] {
            assert_eq!(
                one(&config, &format!("First install {elision} run it twice.")),
                Verdict::Verified,
                "{elision}"
            );
        }
        assert_eq!(
            verdicts(
                &config,
                &[
                    "run it twice ... First install",
                    "First install the tool ... remove the cache",
                ]
            ),
            [Verdict::Missing, Verdict::Missing]
        );
    }

    #[test]
    fn short_quotes_are_counted_as_skipped() {
        let (_dir, config) = vault(&[]);
        let answer = "\"one two three\" and \"one two three four\" and \"... - ...\"";
        let report = check(&config, answer);
        assert_eq!(report.summary.skipped, 2);
        assert_eq!(report.summary.checked, 1);
        assert_eq!(
            verify(&config, answer, &[], 1)
                .expect("verify")
                .summary
                .checked,
            2
        );
    }

    #[test]
    fn a_stale_or_error_page_gives_outdated_and_an_active_page_wins() {
        let (_dir, config) = vault(&[
            ("alpha", "a", "stale", "only the stale page says this"),
            ("alpha", "b", "error", "only the broken page says this"),
            ("alpha", "c", "stale", "both of them say this thing"),
            ("beta", "d", "active", "both of them say this thing"),
        ]);
        let report = check(
            &config,
            "\"only the stale page says this\" \"only the broken page says this\" \"both of them say this thing\"",
        );
        let summary: Vec<_> = report
            .quotes
            .iter()
            .map(|q| {
                (
                    q.verdict,
                    q.uri.clone().unwrap_or_default(),
                    q.matching_pages,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (Verdict::Outdated, "a".to_string(), Some(1)),
                (Verdict::Outdated, "b".to_string(), Some(1)),
                (Verdict::Verified, "d".to_string(), Some(1)),
            ]
        );
        assert_eq!(report.quotes[1].page_status.as_deref(), Some("error"));
        assert_eq!(report.summary.outdated, 2);
        assert_eq!(report.summary.verified, 1);
    }

    #[test]
    fn the_first_page_by_source_then_uri_is_named() {
        let text = "the same words live here";
        let (_dir, config) = vault(&[
            ("beta", "a", "active", text),
            ("alpha", "z", "active", text),
            ("alpha", "m", "active", text),
        ]);
        let quote = check(&config, "> the same words live here")
            .quotes
            .remove(0);
        assert_eq!(quote.source.as_deref(), Some("alpha"));
        assert_eq!(quote.uri.as_deref(), Some("m"));
        assert_eq!(quote.matching_pages, Some(3));
        assert_eq!(quote.changed_at.as_deref(), Some("2026-11-01T00:00:00Z"));
    }

    #[test]
    fn source_scope_limits_the_search_and_refuses_unknown_names() {
        let (_dir, config) = vault(&[("alpha", "a", "active", "alpha alone says these words")]);
        let answer = "> alpha alone says these words";
        let scoped = |name: &str| verify(&config, answer, &[name.to_string()], 4);
        assert_eq!(
            scoped("alpha").expect("alpha").quotes[0].verdict,
            Verdict::Verified
        );
        assert_eq!(
            scoped("beta").expect("beta").quotes[0].verdict,
            Verdict::Missing
        );
        assert!(matches!(scoped("nope"), Err(VaultError::NotFound(_))));
    }

    #[test]
    fn the_last_page_of_more_than_one_batch_is_searched() {
        let bodies: Vec<String> = (0..BATCH_PAGES * 2 + 1)
            .map(|i| format!("page{i:05}"))
            .collect();
        let mut pages: Vec<(&str, &str, &str, &str)> = bodies
            .iter()
            .map(|b| ("alpha", b.as_str(), "active", "filler"))
            .collect();
        pages.push(("alpha", "last", "active", "only the last page says this"));
        let (_dir, config) = vault(&pages);
        assert_eq!(
            one(&config, "only the last page says this"),
            Verdict::Verified
        );
    }

    #[test]
    fn a_missing_vault_is_not_created_and_every_quote_is_missing() {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path().join("none"));
        assert_eq!(one(&config, "nothing stored says this"), Verdict::Missing);
        assert!(!config.db_path().exists());
    }

    #[test]
    fn a_run_leaves_the_vault_unchanged() {
        let (_dir, config) = vault(&[("alpha", "a", "active", "some words are stored here")]);
        let before = std::fs::read(config.db_path()).expect("read vault");
        check(
            &config,
            "> some words are stored here\n\n> and these are not",
        );
        assert_eq!(std::fs::read(config.db_path()).expect("read vault"), before);
    }

    #[tokio::test]
    async fn a_sentence_replaced_by_a_sync_is_removed_with_the_change_time() {
        let dir = tempdir().expect("tempdir");
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).expect("docs");
        let note = docs.join("note.md");
        std::fs::write(&note, "# Note\n\nThe default port is **4317** today.\n").expect("write");
        let config = VaultConfig::new(dir.path().join("vault"));
        let lifecycle = SourceLifecycle::new(config.clone());
        let params = AddSourceParams {
            origin: docs.display().to_string(),
            name: Some("notes".to_string()),
            tags: Vec::new(),
            refresh_interval_secs: None,
            max_pages: None,
            max_depth: None,
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            render_js: false,
            safety_level: None,
        };
        lifecycle
            .add(params, true, MutationPolicy::TrustedHuman)
            .await
            .expect("add");
        let answer = "> The default port is 4317 today.";
        assert_eq!(one(&config, &answer[2..]), Verdict::Verified);

        std::fs::write(&note, "# Note\n\nThe default port is **9000** today.\n").expect("write");
        lifecycle.sync("notes", false).await.expect("sync");

        let quote = check(&config, answer).quotes.remove(0);
        assert_eq!(quote.verdict, Verdict::Removed);
        assert_eq!(quote.uri.as_deref(), Some("note.md"));
        assert_eq!(quote.matching_pages, Some(1));
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        let changed: String = conn
            .query_row("SELECT changed_at FROM page_revisions", [], |r| r.get(0))
            .expect("revision");
        assert_eq!(quote.changed_at, Some(changed));
    }

    #[test]
    fn deleted_runs_are_the_consecutive_removed_lines_of_a_hunk() {
        let diff = "--- previous\n+++ current\n@@ -1,4 +1,2 @@\n-one\n-two\n kept\n-three\n+new\n@@ -9 +7 @@\n-four\n";
        assert_eq!(deleted_runs(diff), ["one\ntwo\n", "three\n", "four\n"]);
    }
}
