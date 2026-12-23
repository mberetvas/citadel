//! Check the quotes of an answer against the stored Pages (`citadel verify`).

pub mod text;

use std::cell::LazyCell;
use std::io::Read;
use std::ops::Range;
use std::slice::from_ref;

use rusqlite::OptionalExtension;
use serde::Serialize;

use self::text::{Quote, collapsed, extract_quotes, normalize, plain_text};
use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::normalize::DIFF_TRUNCATION_SUFFIX;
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

/// One checked quote; the location fields are `None` when it is `missing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuoteCheck {
    /// Without its Markdown syntax, or as typed where the named Page has it only so.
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
    for quote in extract_quotes(markdown) {
        let quote = Search::of(quote);
        if quote.words.count() < min_words {
            report.summary.skipped += 1;
        } else {
            quotes.push(quote);
        }
    }
    if !quotes.is_empty() {
        for_each_stored(config, PAGES_SQL, &scope, |page| {
            let body = Readings::of(&page.body);
            for quote in &mut quotes {
                if let Some(text) = quote.found_in(from_ref(&body)) {
                    let found = Found::new(page, text);
                    let slot = if page.status == "active" {
                        &mut quote.active
                    } else {
                        &mut quote.inactive
                    };
                    Found::add(slot, found);
                }
            }
        })?;
    }
    // The previous version only matters for a quote that no stored content has.
    if quotes.iter().any(Search::unstored) {
        for_each_stored(config, REVISIONS_SQL, &scope, |revision| {
            let texts = previous_texts(&revision.current, &revision.body);
            let previous: Vec<Readings<'_>> = texts.iter().map(|text| Readings::of(text)).collect();
            for quote in quotes.iter_mut().filter(|q| q.unstored()) {
                if let Some(text) = quote.found_in(&previous) {
                    let found = Found::new(revision, text);
                    Found::add(&mut quote.removed, found);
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

/// The ids of the named Sources, or of every Source when none is named.
fn source_scope(config: &VaultConfig, names: &[String]) -> Result<Vec<i64>> {
    let known = all_sources(config)?;
    if names.is_empty() {
        return Ok(known.iter().map(|source| source.id).collect());
    }
    let mut ids = names
        .iter()
        .map(|name| {
            known
                .iter()
                .find(|source| source.name == *name)
                .map(|source| source.id)
                .ok_or_else(|| VaultError::NotFound(format!("source '{name}' not found")))
        })
        .collect::<Result<Vec<_>>>()?;
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

// The ids of the Pages in scope are listed first and then read by id, so that a Page that
// changes while the vault is being read is neither lost nor read twice.
const IDS_SQL: &str = "SELECT id FROM pages WHERE source_id = ?1";

const PAGES_SQL: &str = "SELECT p.id, s.name, p.uri, p.status, p.last_changed_at, p.content_md, ''
     FROM pages p CROSS JOIN sources s ON s.id = p.source_id
     WHERE p.id = ?1";

const REVISIONS_SQL: &str =
    "SELECT p.id, s.name, p.uri, p.status, r.changed_at, r.unified_diff, p.content_md
     FROM pages p
     CROSS JOIN page_revisions r ON r.page_id = p.id
     CROSS JOIN sources s ON s.id = p.source_id
     WHERE p.id = ?1";

/// One Page, or its last change, as read from the vault.
struct Stored {
    source: String,
    uri: String,
    status: String,
    changed_at: String,
    /// The Page's content, or for a revision its diff.
    body: String,
    /// A revision's Page content; empty for a Page.
    current: String,
}

/// Hand every row of `sql` for the Sources in `scope` to `on`, one batch per timed read, so
/// that neither memory nor the read timeout grows with the vault; `on` runs outside it.
fn for_each_stored(
    config: &VaultConfig,
    sql: &str,
    scope: &[i64],
    mut on: impl FnMut(&Stored),
) -> Result<()> {
    let mut ids: Vec<i64> = Vec::new();
    for source in scope {
        ids.extend(read_vault(
            config,
            || Ok(Vec::new()),
            |conn| {
                let mut stmt = conn.prepare(IDS_SQL)?;
                let rows = stmt.query_map([source], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
            },
        )?);
    }
    ids.sort_unstable();
    let mut rest = ids.as_slice();
    while !rest.is_empty() {
        let (batch, read) = read_batch(config, sql, rest)?;
        batch.iter().for_each(&mut on);
        rest = &rest[read..];
    }
    Ok(())
}

/// The rows of `sql` for the first of `ids`, up to the batch limits, and how many ids that
/// took. An id can have no row: the Page was removed, or has no recorded change.
fn read_batch(config: &VaultConfig, sql: &str, ids: &[i64]) -> Result<(Vec<Stored>, usize)> {
    read_vault(
        config,
        || Ok((Vec::new(), ids.len())),
        |conn| {
            let mut stmt = conn.prepare(sql)?;
            let (mut batch, mut read, mut bytes) = (Vec::new(), 0, 0);
            while read < ids.len() && batch.len() < BATCH_PAGES && bytes < BATCH_BYTES {
                let row = stmt
                    .query_row([ids[read]], |row| {
                        Ok(Stored {
                            source: row.get(1)?,
                            uri: row.get(2)?,
                            status: row.get(3)?,
                            changed_at: row.get(4)?,
                            body: row.get(5)?,
                            current: row.get(6)?,
                        })
                    })
                    .optional()?;
                read += 1;
                if let Some(stored) = row {
                    bytes += stored.body.len() + stored.current.len();
                    batch.push(stored);
                }
            }
            Ok((batch, read))
        },
    )
}

/// The Page a verdict names, and how many Pages of its tier matched.
struct Found {
    source: String,
    uri: String,
    status: String,
    changed_at: String,
    /// The quote as this Page has it.
    text: String,
    pages: usize,
}

impl Found {
    fn new(stored: &Stored, text: &str) -> Self {
        Self {
            source: stored.source.clone(),
            uri: stored.uri.clone(),
            status: stored.status.clone(),
            changed_at: stored.changed_at.clone(),
            text: text.to_string(),
            pages: 1,
        }
    }

    /// Count `new`, and name it when it sorts first by Source name, then URI.
    fn add(slot: &mut Option<Self>, mut new: Self) {
        match slot {
            None => *slot = Some(new),
            Some(found) if (&new.source, &new.uri) < (&found.source, &found.uri) => {
                new.pages += found.pages;
                *found = new;
            }
            Some(found) => found.pages += 1,
        }
    }
}

/// The words of stored Markdown: without its syntax and tags, with its tags, and as written
/// (without comments).
struct Readings<'a> {
    plain: Vec<String>,
    /// Only a quote that `plain` did not have needs these two.
    tagged: LazyCell<Vec<String>, Box<dyn FnOnce() -> Vec<String> + 'a>>,
    written: LazyCell<Vec<String>, Box<dyn FnOnce() -> Vec<String> + 'a>>,
}

impl<'a> Readings<'a> {
    fn of(markdown: &'a str) -> Self {
        let (plain, written) = plain_text(markdown, false);
        Self {
            plain: words(&plain),
            tagged: LazyCell::new(Box::new(move || words(&plain_text(markdown, true).0))),
            written: LazyCell::new(Box::new(move || words(&written))),
        }
    }
}

/// A quote being looked for.
struct Search {
    text: String,
    /// The quote's words as read.
    words: Wanted,
    /// Its words as typed: syntax that needs the rest of its Page (a footnote mark, a table
    /// row without its header), or code that lost its backticks, reads the same only there.
    source_words: Option<Wanted>,
    /// The quote as typed; empty when it has no source.
    source: String,
    active: Option<Found>,
    inactive: Option<Found>,
    removed: Option<Found>,
}

impl Search {
    fn of(quote: Quote) -> Self {
        Self {
            words: Wanted::of(&quote.words),
            source_words: quote.source.as_deref().map(Wanted::of),
            source: collapsed(&quote.source.unwrap_or_default()),
            text: quote.text,
            active: None,
            inactive: None,
            removed: None,
        }
    }

    /// The quote as one of the `stored` texts has it: as read, else as typed. The answer shows
    /// the characters of the raw text, and the Page shows its plain text.
    fn found_in(&self, stored: &[Readings<'_>]) -> Option<&str> {
        let read = |stored: &Readings<'_>| {
            self.words.is_in(&stored.plain) || self.words.is_in(&stored.tagged)
        };
        let typed = |stored: &Readings<'_>| {
            let raw = self.source_words.as_ref();
            raw.is_some_and(|raw| raw.is_in(&stored.written) || raw.is_in(&stored.plain))
        };
        if stored.iter().any(read) {
            return Some(&self.text);
        }
        stored.iter().any(typed).then_some(&self.source)
    }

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
            check.text = found.text;
            check.source = Some(found.source);
            check.uri = Some(found.uri);
            check.page_status = Some(found.status);
            check.changed_at = Some(found.changed_at);
            check.matching_pages = Some(found.pages);
        }
        check
    }
}

/// The words of `text`, as they are compared.
fn words(text: &str) -> Vec<String> {
    normalize(text)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// What to look for: the quote's words, in the parts its elisions leave. Three dots are an
/// elision where they stand alone or start or end a word, quote marks and the like on their
/// outer side aside. Inside a word (`wait...then`), and in brackets right after one
/// (`a[...]`), they belong to it.
struct Wanted {
    parts: Vec<Vec<String>>,
}

impl Wanted {
    fn of(quote: &str) -> Self {
        let mut parts = vec![Vec::new()];
        for word in words(quote) {
            if word.contains("...") && word.trim_matches(is_punctuation).is_empty() {
                parts.push(Vec::new());
                continue;
            }
            // Behind punctuation the dots must touch the word: `'...'.join(x)` is code.
            let inner = word.trim_start_matches(is_outer);
            let after = inner.strip_prefix("[...]").or(inner.strip_prefix("..."));
            let after = after.filter(|rest| inner == word || !rest.starts_with(is_outer));
            let word = after.unwrap_or(&word);
            let inner = word.trim_end_matches(is_outer);
            let closes = inner
                .strip_suffix("...")
                .is_some_and(|rest| inner == word || !rest.ends_with(is_outer));
            if after.is_some() {
                parts.push(Vec::new());
            }
            // Dots left at its end are ignored there like any punctuation.
            if let Some(part) = parts.last_mut() {
                part.push(word.to_string());
            }
            if closes {
                parts.push(Vec::new());
            }
        }
        Self {
            parts: parts.into_iter().filter_map(trim_part).collect(),
        }
    }

    /// How many words there are: those with a letter or a digit.
    fn count(&self) -> usize {
        let words = self.parts.iter().flatten();
        words
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .count()
    }

    /// Whether `page` has the parts, in order.
    fn is_in(&self, page: &[String]) -> bool {
        let mut from = 0;
        !self.parts.is_empty()
            && self.parts.iter().all(|part| match find(page, part, from) {
                Some(end) => {
                    from = end;
                    true
                }
                None => false,
            })
    }
}

/// `words` less those at its ends that are only punctuation or a free-standing `-`; `None`
/// when nothing is left.
fn trim_part(mut words: Vec<String>) -> Option<Vec<String>> {
    let droppable = |word: &String| matches!(word.trim_matches(is_punctuation), "" | "-");
    let first = words.iter().position(|word| !droppable(word))?;
    let last = words.iter().rposition(|word| !droppable(word))?;
    words.truncate(last + 1);
    words.drain(..first);
    Some(words)
}

/// Sentence punctuation, quote marks and brackets: what a word may wear at the outer end of
/// a quote. Every other sign (`-`, `%`, `$`, `+`, `/`, `*`, `<`, …) is part of the word.
fn is_punctuation(c: char) -> bool {
    matches!(
        c,
        '.' | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '"'
            | '\''
            | '«'
            | '»'
            | '‹'
            | '›'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '。'
            | '，'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '．'
            | '＂'
            | '＇'
            | '（'
            | '）'
            | '［'
            | '］'
            | '｛'
            | '｝'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '〔'
            | '〕'
            | '〈'
            | '〉'
            | '《'
            | '》'
            | '｡'
            | '､'
            | '｢'
            | '｣'
    )
}

/// Whether `c` may stand on the outer side of an elision: quote marks and sentence
/// punctuation. A bracket (`[...items]`) makes it code, and a point is one more dot.
fn is_outer(c: char) -> bool {
    is_punctuation(c) && !"()[]{}（）［］｛｝【】〔〕〈〉《》.".contains(c)
}

/// `word` without the punctuation before it; the point of `.5` belongs to the number, the
/// three of `...5` do not.
fn trim_front(mut word: &str) -> &str {
    loop {
        word = word.trim_start_matches("...");
        let mut chars = word.chars();
        match chars.next() {
            Some('.') if chars.next().is_some_and(|c| c.is_ascii_digit()) => return word,
            Some(c) if is_punctuation(c) => word = &word[c.len_utf8()..],
            _ => return word,
        }
    }
}

/// `word` without the punctuation at the outer ends it has in the quote.
fn loosened(word: &str, front: bool, back: bool) -> &str {
    let word = if front { trim_front(word) } else { word };
    if back {
        word.trim_end_matches(is_punctuation)
    } else {
        word
    }
}

/// Where the first run of words equal to `quote`, at or after word `from`, ends. Its inner
/// words are equal as they are; only its two outer ends are looser. Linear in the page.
fn find(page: &[String], quote: &[String], from: usize) -> Option<usize> {
    let (first, rest) = quote.split_first()?;
    let Some((last, inner)) = rest.split_last() else {
        let word = loosened(first, true, true);
        let at = page
            .get(from..)?
            .iter()
            .position(|candidate| loosened(candidate, true, true) == word)?;
        return Some(from + at + 1);
    };
    let (first, last) = (loosened(first, true, false), loosened(last, false, true));
    // Whether the quote's ends fit around inner words that start at word `at`.
    let ends_fit = |at: usize| {
        loosened(&page[at - 1], true, false) == first
            && loosened(&page[at + inner.len()], false, true) == last
    };
    // Inner words need one word of the page before them and one after.
    let (start, stop) = (from + 1, page.len().checked_sub(1)?);
    if inner.is_empty() {
        // Here `at` is where the last word sits.
        return (start..page.len())
            .find(|&at| ends_fit(at))
            .map(|at| at + 1);
    }
    // Knuth-Morris-Pratt over words, so that repetitive text costs one pass too.
    let mut fallback = vec![0; inner.len()];
    let mut matched = 0;
    for at in 1..inner.len() {
        while matched > 0 && inner[at] != inner[matched] {
            matched = fallback[matched - 1];
        }
        matched += usize::from(inner[at] == inner[matched]);
        fallback[at] = matched;
    }
    matched = 0;
    for (at, word) in page.iter().enumerate().take(stop).skip(start) {
        while matched > 0 && *word != inner[matched] {
            matched = fallback[matched - 1];
        }
        matched += usize::from(*word == inner[matched]);
        if matched == inner.len() {
            let inner_at = at + 1 - inner.len();
            if ends_fit(inner_at) {
                return Some(at + 2);
            }
            matched = fallback[matched - 1];
        }
    }
    None
}

/// What a Page's last change took away, as texts to search: the previous version, rebuilt
/// by applying `diff` in reverse to `current`, and the deleted lines of every hunk that
/// could not be applied (cut by the size cap, or the Page was rewritten without a new diff).
fn previous_texts(current: &str, diff: &str) -> Vec<String> {
    // The cap cuts mid-line, and half a line says something the Page never said.
    let diff = match diff.strip_suffix(DIFF_TRUNCATION_SUFFIX) {
        Some(cut) => &cut[..cut.rfind('\n').map_or(0, |newline| newline + 1)],
        None => diff,
    };
    let current: Vec<&str> = current.lines().collect();
    let mut previous: Vec<&str> = Vec::new();
    let mut unplaced = Vec::new();
    // Lines of `current` already carried over into `previous`.
    let mut taken = 0;
    let mut placed = false;
    for hunk in hunks(diff) {
        let fits = hunk.old.len() == hunk.old_range.len()
            && hunk.new_range.start >= taken
            && current
                .get(hunk.new_range.clone())
                .is_some_and(|lines| lines == hunk.new);
        if fits {
            previous.extend_from_slice(&current[taken..hunk.new_range.start]);
            previous.extend_from_slice(&hunk.old);
            taken = hunk.new_range.end;
            placed = true;
        } else {
            unplaced.extend(hunk.deleted);
        }
    }
    if placed {
        previous.extend_from_slice(&current[taken..]);
        unplaced.push(previous.join("\n"));
    }
    unplaced
}

#[derive(Default)]
struct Hunk<'a> {
    /// The lines of the old and the new text the header names, counted from 0.
    old_range: Range<usize>,
    new_range: Range<usize>,
    old: Vec<&'a str>,
    new: Vec<&'a str>,
    /// The consecutive `-` lines, each run as one text.
    deleted: Vec<String>,
}

fn hunks(diff: &str) -> Vec<Hunk<'_>> {
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    let mut deleting = false;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("@@ -") {
            let mut ranges = header.split([' ', '+']).filter_map(|range| {
                let (start, length) = range.split_once(',').unwrap_or((range, "1"));
                let (start, length): (usize, usize) = (start.parse().ok()?, length.parse().ok()?);
                let start = start.saturating_sub(1);
                Some(start..start.checked_add(length)?)
            });
            let (Some(old_range), Some(new_range)) = (ranges.next(), ranges.next()) else {
                continue;
            };
            hunks.push(Hunk {
                old_range,
                new_range,
                ..Hunk::default()
            });
            deleting = false;
        } else if let Some(hunk) = hunks.last_mut() {
            if hunk.old.is_empty() && hunk.new.is_empty() && !line.starts_with(' ') {
                // Context comes before every change but one on the first line. `similar` can
                // write a later start there; the end it writes is right.
                (hunk.old_range.start, hunk.new_range.start) = (0, 0);
            }
            let was_deleting = std::mem::replace(&mut deleting, line.starts_with('-'));
            if let Some(text) = line.strip_prefix('-') {
                hunk.old.push(text);
                if !was_deleting {
                    hunk.deleted.push(String::new());
                }
                if let Some(run) = hunk.deleted.last_mut() {
                    run.push_str(text);
                    run.push('\n');
                }
            } else if let Some(text) = line.strip_prefix('+') {
                hunk.new.push(text);
            } else if let Some(text) = line.strip_prefix(' ') {
                hunk.old.push(text);
                hunk.new.push(text);
            }
        }
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_rw_db;
    use crate::error::VaultError;
    use crate::sources::{AddSourceParams, MutationPolicy, SourceLifecycle};
    use tempfile::{TempDir, tempdir};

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

    /// A vault whose one Page `u` holds `current` and records `diff` as its last change.
    fn revised(current: &str, diff: &str) -> (TempDir, VaultConfig) {
        let (dir, config) = vault(&[("alpha", "u", "active", current)]);
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute(
            "INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff)
             SELECT id, 'a', 'b', ?1 FROM pages",
            [diff],
        )
        .expect("revision");
        (dir, config)
    }

    fn changed(old: &str, new: &str) -> (TempDir, VaultConfig) {
        revised(new, &crate::ingest::unified_diff(old, new))
    }

    #[test]
    fn removed_reads_deleted_lines_in_the_context_of_the_previous_version() {
        let filler = "\n\nkeep\n\nkeep\n\nkeep\n\nkeep\n\n";
        let cases = [
            (
                format!("Read [the full guide][g] before you start.{filler}[g]: https://e.example/g\n"),
                format!("Nothing to read.{filler}[g]: https://e.example/g\n"),
                "read the full guide before you start",
            ),
            (
                format!("The port is fixed[^1] for every user.{filler}[^1]: note\n"),
                format!("Changed.{filler}[^1]: note\n"),
                "the port is fixed for every user",
            ),
            (
                "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n| 5 | 6 |\n| 7 | 8 |\n| retries | **three** times only |\n".to_string(),
                "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n| 5 | 6 |\n| 7 | 8 |\n| retries | none |\n".to_string(),
                "retries three times only",
            ),
            (
                "```\na\nb\nc\nd\nlet port = **the_default** + 1;\n```\n".to_string(),
                "```\na\nb\nc\nd\nlet port = 2;\n```\n".to_string(),
                "`let port = **the_default** + 1`",
            ),
            (
                "The daemon wakes once a day\nand checks every Source\nfor changes.\n".to_string(),
                "The daemon wakes once a day\nand checks each Source\nfor changes.\n".to_string(),
                "wakes once a day and checks every Source for changes",
            ),
        ];
        for (old, new, quote) in cases {
            let (_dir, config) = changed(&old, &new);
            assert_eq!(one(&config, quote), Verdict::Removed, "{quote}");
        }
    }

    #[test]
    fn a_diff_that_does_not_fit_the_page_still_shows_its_deleted_lines() {
        let diff = crate::ingest::unified_diff(
            "start of it\nthe old line said this\n",
            "start of it\nsomething new\n",
        );
        let (_dir, config) = revised("rewritten since then\n", &diff);
        assert_eq!(
            verdicts(
                &config,
                &["the old line said this", "start of it the old line"]
            ),
            [Verdict::Removed, Verdict::Missing]
        );
    }

    #[test]
    fn the_line_a_capped_diff_cut_is_not_read() {
        let diff = "--- previous\n+++ current\n@@ -1,3 +1 @@\n-first whole removed line here\n\
                    -the limit is set to 43\n... [truncated at 64 KB]";
        let (_dir, config) = revised("new\n", diff);
        assert_eq!(
            verdicts(
                &config,
                &["first whole removed line here", "the limit is set to 43"]
            ),
            [Verdict::Removed, Verdict::Missing]
        );
    }

    #[test]
    fn source_scope_limits_removed_text_too() {
        let (_dir, config) = changed("these words were once here\n", "gone\n");
        let answer = "> these words were once here";
        let scoped = |name: &str| {
            verify(&config, answer, &[name.to_string()], 4)
                .expect("verify")
                .quotes[0]
                .verdict
        };
        assert_eq!(scoped("alpha"), Verdict::Removed);
        assert_eq!(scoped("beta"), Verdict::Missing);
    }

    #[test]
    fn punctuation_at_the_ends_of_a_quote_is_ignored_and_signs_are_not() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "Always store it in the vault today. The offset is 1 by default in c++ code.",
        )]);
        for quote in [
            "store it in the vault\u{2014}",
            "\u{2014}store it in the vault",
            "store it in the vault\u{3002}",
            "\u{bb}store it in the vault\u{ab}",
            "store it in the vault\u{ff0c}",
            "{store it in the vault}",
            "store it in the vault \u{2014}",
            "(by default in c++)",
        ] {
            assert_eq!(one(&config, quote), Verdict::Verified, "{quote}");
        }
        for quote in [
            "the offset is -1",
            "--by default in c",
            "by default in c# code",
        ] {
            assert_eq!(one(&config, quote), Verdict::Missing, "{quote}");
        }
    }

    #[test]
    fn scripts_without_spaces_count_and_bound_each_character() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "默认端口是四三一七。使用React构建。ค่าเริ่มต้น",
        )]);
        for quote in [
            "\"默认端口是四三一七\"",
            "\"端口是四三\"",
            "\"使用React构\"",
            "\"เริ่มต้น\"",
        ] {
            let report = check(&config, quote);
            assert_eq!(report.summary.verified, 1, "{quote}: {report:?}");
        }
        assert_eq!(check(&config, "\"默认端\"").summary.skipped, 1);
    }

    #[test]
    fn page_frontmatter_is_searched() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "---\ndescription: only the frontmatter says this\n---\n\nBody.\n",
        )]);
        assert_eq!(
            one(&config, "only the frontmatter says this"),
            Verdict::Verified
        );
    }

    /// Counts the bytes taken from an endless stream.
    struct Endless(usize);

    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'a');
            self.0 += buf.len();
            Ok(buf.len())
        }
    }

    #[test]
    fn input_is_read_one_byte_past_the_limit_and_no_further() {
        let mut stream = Endless(0);
        assert!(matches!(
            read_document(&mut stream),
            Err(VaultError::Validation(_))
        ));
        assert_eq!(stream.0, MAX_DOCUMENT_BYTES + 1);
    }

    #[test]
    fn a_batch_ends_at_the_byte_limit_and_the_next_one_goes_on() {
        let body = "word ".repeat(BATCH_BYTES / 8);
        let (_dir, config) = vault(&[
            ("alpha", "a", "active", &body),
            ("alpha", "b", "active", &body),
            ("alpha", "c", "active", "only the third page says this"),
        ]);
        let (batch, read) = read_batch(&config, PAGES_SQL, &[1, 2, 3]).expect("batch");
        assert_eq!((batch.len(), read), (2, 2));
        // A change is read with the Page it belongs to, whose size counts, too.
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute_batch(
            "INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff)
             SELECT id, 'x', 'y', '-gone' FROM pages;",
        )
        .expect("seed revisions");
        let (batch, read) = read_batch(&config, REVISIONS_SQL, &[1, 2, 3]).expect("batch");
        assert_eq!((batch.len(), read), (2, 2));
        assert_eq!(
            one(&config, "only the third page says this"),
            Verdict::Verified
        );
    }

    #[test]
    fn a_sign_next_to_the_match_on_the_page_changes_the_value() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "Costs are -1 by default for all users. The limit is 50% of memory. Fast code in \
             c++ is fun. Use --force to overwrite the files. Set $HOME to the right place. \
             Fixes are in issue #23 and nowhere else. It takes .5 seconds to start up. \
             Always open the file.rs before lunch. The offset is \u{2212}4 bytes from here.",
        )]);
        for absent in [
            "1 by default for all users",
            "The limit is 50",
            "Fast code in c",
            "-force to overwrite the files",
            "force to overwrite the files",
            "HOME to the right place",
            "23 and nowhere else",
            "5 seconds to start up",
            "Always open the file",
            "4 bytes from here",
        ] {
            assert_eq!(one(&config, absent), Verdict::Missing, "{absent}");
        }
        for present in [
            "-1 by default for all users",
            "The limit is 50%",
            "Fast code in c++",
            "--force to overwrite the files",
            "Set $HOME to the right place.",
            "It takes .5 seconds to start",
            "The offset is -4 bytes",
        ] {
            assert_eq!(one(&config, present), Verdict::Verified, "{present}");
        }
    }

    #[test]
    fn a_dash_separates_words_and_a_hyphen_joins_them() {
        let (_dir, config) = vault(&[]);
        assert_eq!(
            check(&config, "\"stop\u{2014}go now please\"")
                .summary
                .checked,
            1
        );
        assert_eq!(check(&config, "\"stop-go now please\"").summary.skipped, 1);
    }

    #[test]
    fn markdown_copied_from_a_page_matches_its_source() {
        let page = "The port is fixed[^1] for every user.\n\n| key | value |\n|---|---|\n\
                    | retries | three attempts only |\n\nRead [the guide][g] before you go.\n\n\
                    [^1]: a note\n[g]: https://e.example/g\n";
        let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
        for answer in [
            "> The port is fixed[^1] for every user.",
            "> | retries | three attempts only |",
            "> Read [the guide][g] before you go.",
            "It says \"The port is fixed[^1] for every user\".",
            "It says \u{201c}| retries | three attempts only |\u{201d}.",
        ] {
            let report = check(&config, answer);
            assert_eq!(report.summary.verified, 1, "{answer}: {report:?}");
        }
    }

    #[test]
    fn markdown_copied_from_a_previous_version_is_removed_not_missing() {
        let filler = "\n\nkeep\n\nkeep\n\nkeep\n\nkeep\n\n";
        let (_dir, config) = changed(
            &format!("The port is fixed[^1] for every user.{filler}[^1]: a note\n"),
            &format!("Changed.{filler}[^1]: a note\n"),
        );
        assert_eq!(
            one(&config, "The port is fixed[^1] for every user."),
            Verdict::Removed
        );
    }

    #[test]
    fn adversarial_pages_and_answers_stay_fast() {
        let unclosed = format!("<div>\n{}", "<a <!-- <! <a x=\" & ".repeat(20_000));
        let repeated = "-a ".repeat(300_000);
        let marked = "`x` \" y \" ".repeat(20_000);
        let (_dir, config) = vault(&[
            ("alpha", "a", "active", &unclosed),
            ("alpha", "b", "active", &repeated),
        ]);
        let answer = format!(
            "> {}\n\n> {}\n\n{marked}\n\n{unclosed}\n</div>",
            "a -a ".repeat(20_000),
            "word ".repeat(5),
        );
        // Linear work takes seconds even unoptimized; quadratic work takes many minutes.
        let started = std::time::Instant::now();
        check(&config, &answer);
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    #[test]
    fn a_hunk_the_cap_cut_short_is_not_applied() {
        // The header promises more new lines, or more old ones, than the cap left.
        for header in ["@@ -1,3 +1,2 @@", "@@ -1,3 +1 @@"] {
            let diff = format!(
                "--- previous\n+++ current\n{header}\n keep one\n-this was deleted here\n\n\
                 ... [truncated at 64 KB]"
            );
            let (_dir, config) = revised("keep one\nthe following line stays\n", &diff);
            assert_eq!(
                verdicts(
                    &config,
                    &[
                        "this was deleted here",
                        "this was deleted here the following line stays"
                    ]
                ),
                [Verdict::Removed, Verdict::Missing],
                "{header}"
            );
        }
    }

    #[test]
    fn every_named_source_is_searched() {
        let (_dir, config) = vault(&[("beta", "b", "active", "only beta says these words")]);
        for names in [["alpha", "beta"], ["beta", "alpha"]] {
            let report = verify(
                &config,
                "> only beta says these words",
                &names.map(str::to_string),
                4,
            )
            .expect("verify");
            assert_eq!(report.summary.verified, 1, "{names:?}");
        }
    }

    #[test]
    fn a_stale_page_that_has_the_words_outranks_a_page_that_dropped_them() {
        let (_dir, config) = changed("these words were once here\n", "gone\n");
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute(
            "INSERT INTO pages (source_id, uri, content_md, content_hash, status)
             VALUES (2, 's', 'these words were once here', 's', 'stale')",
            [],
        )
        .expect("stale page");
        assert_eq!(
            one(&config, "these words were once here"),
            Verdict::Outdated
        );
    }

    #[test]
    fn a_thousands_separator_keeps_a_number_whole() {
        let (_dir, config) = vault(&[("alpha", "u", "active", "The limit is 1,000 requests.")]);
        assert_eq!(one(&config, "The limit is 1"), Verdict::Missing);
        assert_eq!(one(&config, "The limit is 1,000"), Verdict::Verified);
    }

    #[test]
    fn a_pure_deletion_in_the_middle_of_a_page_is_put_back_where_it_was() {
        let head = "one\n\ntwo\n\nthree\n\nfour\n\nthe line above it\n";
        let tail = "the line below it\n\nfive\n\nsix\n";
        let quote = "the line above it the deleted line the line below it";
        let (_dir, config) = changed(
            &format!("{head}the deleted line\n{tail}"),
            &format!("{head}{tail}"),
        );
        assert_eq!(one(&config, quote), Verdict::Removed);
    }

    /// Each case: what the Page says, and a quote that says something else.
    #[test]
    fn a_word_is_whole_or_it_does_not_match() {
        for (page, quote) in [
            (
                "The essay got an A- from the examiner.",
                "The essay got an A",
            ),
            (
                "Then the loop does i-- on every pass.",
                "Then the loop does i",
            ),
            ("It takes (.5 seconds) to start up.", "It takes 5 seconds"),
            (
                "Shift the box by -.7 pixels to the left.",
                ".7 pixels to the left",
            ),
            (
                "That mode is un[supported on every host.",
                "supported on every host",
            ),
            (
                "It falls to &minus;9 degrees at night.",
                "9 degrees at night",
            ),
            (
                "Meet at the cafe\u{301} near the station.",
                "Meet at the cafe",
            ),
            (
                "Read the input/output guide before lunch.",
                "output guide before lunch",
            ),
            ("We pay $5 for each of them.", "5 for each of them"),
            ("Match it with a.*b in the filter.", "Match it with a."),
        ] {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            assert_eq!(one(&config, quote), Verdict::Missing, "{page} / {quote}");
        }
    }

    #[test]
    fn brackets_tags_dashes_and_case_do_not_hide_a_quote() {
        for (page, quote) in [
            ("It takes (.5 seconds) to start up.", ".5 seconds) to start"),
            (
                "It falls to &minus;9 degrees at night.",
                "falls to -9 degrees",
            ),
            (
                "<Note>The port is 4317 today.</Note>",
                "The port is 4317 today.",
            ),
            (
                "Intro <Tip>the port is fixed</Tip>, always.",
                "the port is fixed",
            ),
            (
                "They said: \u{ab}[{(the port is fixed)}]\u{bb}!?;",
                "the port is fixed",
            ),
            (
                "\u{300c}the port is fixed\u{300d}\u{3002}",
                "the port is fixed",
            ),
            ("The vault\u{2014}then the rest.", "vault \u{2013} then the"),
            (
                "\u{39f}\u{394}\u{39f}\u{3a3} \u{39a}\u{391}\u{399} \u{3a4}\u{395}\u{39b}\u{39f}\u{3a3}",
                "\u{3bf}\u{3b4}\u{3bf}\u{3c3} \u{3ba}\u{3b1}\u{3b9} \u{3c4}\u{3b5}\u{3bb}\u{3bf}\u{3c2}",
            ),
        ] {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            let report = verify(&config, &format!("> {quote}"), &[], 3).expect("verify");
            assert_eq!(report.summary.verified, 1, "{page} / {quote}");
        }
    }

    /// The verdict on the answer's only quote, and the quote as reported.
    fn reported(config: &VaultConfig, answer: &str) -> (Verdict, String) {
        let mut report = verify(config, answer, &[], 2).expect("verify");
        assert_eq!(report.quotes.len(), 1, "{answer}: {report:?}");
        let quote = report.quotes.remove(0);
        (quote.verdict, quote.text)
    }

    #[test]
    fn rendered_docs_are_found_without_their_backticks_and_shown_as_typed() {
        for (page, typed) in [
            ("Set `__name__` to main here.", "Set __name__ to main here"),
            (
                "Here `*args` and `**kwargs` are passed on.",
                "*args and **kwargs are passed on",
            ),
            (
                "Use `snake_case_names` in all code.",
                "Use snake_case_names in all code",
            ),
            (
                "The sum \\_\\_a\\_\\_ is `a * b * c` in total.",
                "sum __a__ is a * b * c in total",
            ),
            (
                "The value of `2**3**2` is 512 in Python.",
                "The value of 2**3**2 is 512 in Python.",
            ),
            (
                "Write `&lt;` in the text of a page.",
                "Write &lt; in the text of a page.",
            ),
            (
                "Escape the star as `\\*` in the text.",
                "Escape the star as \\* in the text.",
            ),
            (
                "Put `<!-- prettier-ignore -->` before the table.",
                "Put <!-- prettier-ignore --> before the table.",
            ),
            (
                "```\nx = 2**3**2 is 512 here\n```",
                "x = 2**3**2 is 512 here",
            ),
            ("```\na&#32;b is c\n```", "a&#32;b is c"),
            (
                "The port[^1] is **fixed**.\n\n[^1]: a",
                "The port[^1] is **fixed**.",
            ),
        ] {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            for answer in [
                format!("\"{typed}\""),
                format!("“{typed}”"),
                format!("&quot;{typed}&quot;"),
                format!("> {typed}\n> — Jane"),
                format!("> {}", typed.replacen(' ', "\n>  ", 1)),
            ] {
                let expected = (Verdict::Verified, typed.to_string());
                assert_eq!(reported(&config, &answer), expected, "{answer}");
                let changed = answer
                    .replacen(" is ", " was ", 1)
                    .replacen("the ", "a ", 1);
                let changed = changed
                    .replacen("to main", "to mine", 1)
                    .replacen("passed", "sent", 1);
                let changed = changed.replacen("all", "no", 1);
                assert_ne!(changed, answer);
                assert_eq!(reported(&config, &changed).0, Verdict::Missing, "{changed}");
            }
        }
    }

    #[test]
    fn a_quote_is_shown_as_the_named_page_has_it() {
        let (code, prose) = ("Use `2**3**2` in Python.", "Use 232 in Python.");
        let typed = "Use 2**3**2 in Python.";
        for (first, second, shown) in [
            (code, prose, typed),
            (prose, code, prose),
            ("Use 2**3**2 in Python.", code, prose),
        ] {
            let (_dir, config) = vault(&[
                ("alpha", "b", "active", second),
                ("alpha", "a", "active", first),
                ("alpha", "0", "stale", prose),
            ]);
            let expected = (Verdict::Verified, shown.to_string());
            assert_eq!(
                reported(&config, &format!("> {typed}")),
                expected,
                "{first}"
            );
        }
        // The same for the other verdicts; a missing quote is shown without its syntax.
        let (_dir, config) = vault(&[("alpha", "u", "stale", code)]);
        let expected = (Verdict::Outdated, typed.to_string());
        assert_eq!(reported(&config, &format!("> {typed}")), expected);
        let (_dir, config) = changed(code, "Now it is gone.");
        let expected = (Verdict::Removed, typed.to_string());
        assert_eq!(reported(&config, &format!("> {typed}")), expected);
        let expected = (Verdict::Missing, "Use 232 in Perl.".to_string());
        assert_eq!(reported(&config, "> Use 2**3**2 in Perl."), expected);
        // One change can take away both; the text as read comes first.
        let (_dir, config) = revised(
            "Other text.",
            "@@ -1,1 +1,1 @@\n-Use `2**3**2` in Python.\n+x\n@@ -9,1 +9,1 @@\n-Use 232 in Python.\n+y\n",
        );
        let expected = (Verdict::Removed, prose.to_string());
        assert_eq!(reported(&config, &format!("> {typed}")), expected);
    }

    /// Words in code of all sorts, quoted from the rendered Page: as Markdown, many of the
    /// quotes say something else.
    #[test]
    fn code_quoted_without_its_backticks_is_found_in_no_other_form() {
        const WORDS: [&str; 16] = [
            "@", "__@__", "*@*", "**@", "@_@", "2**@**2", "&lt;@", "\\*@", "~~@~~", "[@](@)",
            "![@](u)", "<!--@-->", "<@>", "</@>", "@&#32;@", "\\\\@",
        ];
        let mut roll = dice(57);
        let mut as_typed = 0;
        for id in 0..4_000 {
            let words: Vec<String> = (0..4 + roll(5))
                .map(|at| WORDS[roll(WORDS.len())].replace('@', &format!("w{id}x{at}")))
                .collect();
            let page = match roll(3) {
                0 => format!("Say `{}` now", words.join("` `")),
                1 => format!(
                    "Say **`{}`** [now](u)",
                    words.join("`** <b>`").replace("** <b>", " <b></b>")
                ),
                _ => format!("```sh\nSay {} now\n```", words.join("\n")),
            };
            let page = Readings::of(&page);
            let found = |words: &[String]| {
                let typed = format!("Say {} now", words.join(" "));
                let mut shown = Vec::new();
                for answer in [format!("\"{typed}\""), format!("> {typed}")] {
                    let quote = extract_quotes(&answer).remove(0);
                    let quote = Search::of(quote);
                    shown.push(quote.found_in(from_ref(&page)).map(str::to_string));
                }
                assert_eq!(shown[0], shown[1], "{typed}");
                (typed, shown.remove(0))
            };
            let (typed, shown) = found(&words);
            let shown = shown.unwrap_or_else(|| panic!("{typed}"));
            // Whatever is shown stands on the rendered Page.
            assert_eq!(normalize(&shown), normalize(&typed));
            as_typed += usize::from(typed.contains("__"));
            let mut changed = words.clone();
            let at = roll(words.len());
            match roll(3) {
                0 => changed[at] = changed[at].replace(&format!("w{id}x{at}"), "other"),
                1 => changed.insert(at, "added".to_string()),
                _ => drop(changed.remove(at)),
            }
            let (typed, shown) = found(&changed);
            assert_eq!(shown, None, "{typed}");
        }
        assert!(as_typed > 500, "{as_typed}");
    }

    #[test]
    fn reads_go_through_an_index_and_sort_nothing() {
        let (_dir, config) = vault(&[]);
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        for (sql, index) in [
            (IDS_SQL, "USING COVERING INDEX"),
            (PAGES_SQL, "USING INTEGER PRIMARY KEY"),
            (REVISIONS_SQL, "USING INTEGER PRIMARY KEY"),
        ] {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            let mut rows = stmt.raw_query();
            let mut plan = String::new();
            while let Some(row) = rows.next().expect("row") {
                plan.push_str(&row.get::<_, String>(3).expect("detail"));
                plan.push('\n');
            }
            assert!(plan.contains(index), "{plan}");
            assert!(
                !plan.contains("SCAN") && !plan.contains("TEMP B-TREE"),
                "{plan}"
            );
        }
    }

    /// Every start, word by word: what `find` must agree with.
    fn reference(page: &[String], quote: &[String], from: usize) -> Option<usize> {
        let bare = |word: &str, front: bool, back: bool| {
            let mut word = word;
            if front {
                word = word.trim_start_matches(['(', '.']);
            }
            if back {
                word = word.trim_end_matches([')', '.']);
            }
            word.to_string()
        };
        let n = quote.len();
        (from..(page.len() + 1).saturating_sub(n))
            .find(|&at| {
                (0..n).all(|i| {
                    let (front, back) = (i == 0, i + 1 == n);
                    bare(&page[at + i], front, back) == bare(&quote[i], front, back)
                })
            })
            .map(|at| at + n)
    }

    #[test]
    fn the_matcher_agrees_with_trying_every_start() {
        const WORDS: [&str; 8] = ["a", "a", "b", "a.", "(a", "a-", ".a", "a)"];
        let mut roll = dice(7);
        let mut found = 0;
        for _ in 0..20_000 {
            let page: Vec<String> = (0..roll(14)).map(|_| WORDS[roll(8)].to_string()).collect();
            // Few distinct words in the quote, so that long partial matches are common.
            let few = 1 + roll(8);
            let quote: Vec<String> = (0..1 + roll(5))
                .map(|_| WORDS[roll(few)].to_string())
                .collect();
            let from = roll(4).min(page.len());
            let expected = reference(&page, &quote, from);
            assert_eq!(
                find(&page, &quote, from),
                expected,
                "{page:?} {quote:?} {from}"
            );
            found += usize::from(expected.is_some());
        }
        assert!((2_000..18_000).contains(&found), "{found}");
    }

    #[test]
    fn a_quote_copied_with_an_ellipsis_the_page_has_is_found() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "We wait...then retry x in 0...5 twice.",
        )]);
        for quote in ["We wait...then retry x", "retry x in 0...5 twice"] {
            assert_eq!(one(&config, quote), Verdict::Verified, "{quote}");
        }
        assert_eq!(one(&config, "We wait then retry x"), Verdict::Missing);
    }

    #[test]
    fn a_tag_is_a_word_of_the_quote_and_optional_on_the_page() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "Then rm <source> now please.\n\n\
             <Callout type=\"info\">The port is always fixed.</Callout>\n\n\
             <Note>\n  The **daemon** reads every [Source](https://e.example/s) once.\n</Note>\n\n\
             Run `__init__` and `rm <path>` to delete the file first.",
        )]);
        assert_eq!(one(&config, "Then rm <label> now please"), Verdict::Missing);
        for present in [
            "Then rm <source> now please",
            "The port is always fixed.",
            "The daemon reads every Source once.",
            "Run `__init__` and rm <path> to delete",
        ] {
            let report = check(&config, &format!("\"{present}\""));
            assert_eq!(report.summary.verified, 1, "{present}: {report:?}");
        }
    }

    #[test]
    fn dots_are_an_elision_only_where_white_space_or_brackets_set_them_apart() {
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "We wait...then retry. First one\u{2026} and two and three and four.",
        )]);
        for present in [
            "We wait\u{2026}then retry. First",
            "First one... two and three",
            "First one [\u{2026}] three and four",
            "and two \u{2026}and four",
        ] {
            assert_eq!(one(&config, present), Verdict::Verified, "{present}");
        }
        assert_eq!(one(&config, "We wait...then we retry"), Verdict::Missing);
        assert_eq!(one(&config, "We then retry. First one"), Verdict::Missing);
    }

    #[test]
    fn a_source_named_twice_counts_its_pages_once() {
        let (_dir, config) = vault(&[("alpha", "a", "active", "these words are stored once")]);
        let names = ["alpha".to_string(), "alpha".to_string()];
        let report = verify(&config, "> these words are stored once", &names, 4).expect("verify");
        assert_eq!(report.quotes[0].matching_pages, Some(1));
    }

    #[test]
    fn a_page_whose_status_changes_between_batches_is_still_read() {
        let names: Vec<String> = (0..BATCH_PAGES + 1).map(|i| format!("p{i}")).collect();
        let mut pages = vec![("alpha", "turning", "stale", "x")];
        pages.extend(names.iter().map(|n| ("alpha", n.as_str(), "active", "x")));
        let (_dir, config) = vault(&pages);
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        let mut seen = std::collections::BTreeSet::new();
        for_each_stored(&config, PAGES_SQL, &[1], |page| {
            if seen.is_empty() {
                conn.execute("UPDATE pages SET status = 'active'", [])
                    .expect("turn");
            }
            seen.insert(page.uri.clone());
        })
        .expect("read");
        assert_eq!(seen.len(), pages.len());
    }

    #[test]
    fn halfwidth_marks_and_punctuation_behave_like_the_full_width_ones() {
        let (_dir, config) = vault(&[("alpha", "u", "active", "｢ﾎﾟｰﾄの番号｣｡ここまで､です")]);
        assert_eq!(one(&config, "ﾎﾟｰﾄの番号"), Verdict::Verified);
        assert_eq!(check(&config, "\"ﾎ ｰﾄの番号\"").summary.missing, 1);
        assert_eq!(one(&config, "ここまで､です｡"), Verdict::Verified);
    }

    /// Tags, code and elisions, decided token by token.
    #[test]
    fn readings_and_elisions_agree_with_working_them_out_by_hand() {
        // What a token of the Page is without tags, and with them.
        const PAGE: [(&str, &[&str], &[&str]); 7] = [
            ("a", &["a"], &["a"]),
            ("b", &["b"], &["b"]),
            ("<x>a", &["a"], &["<x>", "a"]),
            ("b</x>", &["b"], &["b", "</x>"]),
            ("<i>", &[], &["<i>"]),
            ("`<p>`", &["<p>"], &["<p>"]),
            ("a...b", &["a...b"], &["a...b"]),
        ];
        // What a token of the quote is; `None` is an elision.
        const QUOTE: [(&str, Option<&str>); 8] = [
            ("a", Some("a")),
            ("b", Some("b")),
            ("a", Some("a")),
            ("<x>", Some("<x>")),
            ("`<p>`", Some("<p>")),
            ("a...b", Some("a...b")),
            ("...", None),
            ("[\u{2026}]", None),
        ];
        let mut roll = dice(11);
        let mut found = 0;
        for _ in 0..3_000 {
            let tokens: Vec<_> = (0..roll(9)).map(|_| PAGE[roll(PAGE.len())]).collect();
            let few = 1 + roll(QUOTE.len());
            let quote: Vec<_> = (0..1 + roll(4)).map(|_| QUOTE[roll(few)]).collect();
            // A leading word keeps the Page a paragraph, the answer a block quote.
            let page = tokens
                .iter()
                .fold("w".to_string(), |page, t| page + " " + t.0);
            let answer = quote
                .iter()
                .fold(">".to_string(), |answer, t| answer + " " + t.0);

            let parts: Vec<Vec<&str>> = quote
                .split(|t| t.1.is_none())
                .map(|part| part.iter().filter_map(|t| t.1).collect())
                .filter(|part: &Vec<&str>| !part.is_empty())
                .collect();
            let has = |reading: Vec<&str>| {
                let mut from = 0;
                !parts.is_empty()
                    && parts.iter().all(|part| {
                        let at = (from..(reading.len() + 1).saturating_sub(part.len()))
                            .find(|&at| reading[at..at + part.len()] == part[..]);
                        from = at.map_or(from, |at| at + part.len());
                        at.is_some()
                    })
            };
            let expected = has(tokens.iter().flat_map(|t| t.1).copied().collect())
                || has(tokens.iter().flat_map(|t| t.2).copied().collect());

            let readings = Readings::of(&page);
            let actual = extract_quotes(&answer).first().is_some_and(|quote| {
                let wanted = Wanted::of(&quote.words);
                wanted.is_in(&readings.plain) || wanted.is_in(&readings.tagged)
            });
            assert_eq!(actual, expected, "{page:?} {answer:?}");
            found += usize::from(expected);
        }
        assert!((300..2_700).contains(&found), "{found}");
    }

    /// The cases (a Page, a quote, whether the Page says it) that `verify` gets wrong.
    fn misjudged<'a>(cases: &[(&'a str, &'a str, bool)]) -> Vec<(&'a str, &'a str, Verdict)> {
        let mut wrong = Vec::new();
        for &(page, quote, there) in cases {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            let report = verify(&config, &format!("> {quote}"), &[], 2).expect("verify");
            let verdict = report.quotes[0].verdict;
            if (verdict == Verdict::Verified) != there {
                wrong.push((page, quote, verdict));
            }
        }
        wrong
    }

    /// The findings of the review that stopped the first reading of HTML blocks: what the
    /// Page says, a quote, and whether the Page says that.
    #[test]
    fn html_blocks_say_what_their_reader_sees() {
        let ticks = "<table>\n<tr><td><code>`</code></td><td>a **grave** accent here</td></tr>\n\
                     <tr><td><code>`</code></td></tr></table>";
        let wrong = misjudged(&[
            // Code keeps what is shaped like a tag or a comment.
            (
                "<Note>\nRun `rm <path>` now please ok\n</Note>",
                "Run rm now please ok",
                false,
            ),
            (
                "<Note>\nRun `rm <path>` now please ok\n</Note>",
                "Run `rm <path>` now please ok",
                true,
            ),
            (
                "<Note>\nUse `Vec<String>` for **all** names\n</Note>",
                "Use `Vec<String>` for all names",
                true,
            ),
            (
                "<Note>\nWrite `<!-- x -->` or `a<br>b` there\n</Note>",
                "Write `<!-- x -->` or `a<br>b` there",
                true,
            ),
            (
                "<Note>\nWrite `<!-- x -->` or `a<br>b` there\n</Note>",
                "Write or a b there",
                false,
            ),
            // Emphasis and links next to a tag, and across one.
            (
                "<p>_The port is always fixed_</p>",
                "The port is always fixed",
                true,
            ),
            (
                "<table><tr><td>**The default port is:**</td><td>4317</td></tr></table>",
                "The default port is: 4317",
                true,
            ),
            (
                "<p>[**The** <kbd>port</kbd>](u) is always fixed</p>",
                "The port is always fixed",
                true,
            ),
            // No character is special.
            (
                "<div>\nThe icon \u{f0000} opens \u{f0001} the menu\n</div>",
                "The icon \u{f0000} opens \u{f0001} the menu",
                true,
            ),
            (
                "<div>\nThe icon \u{f0000} opens \u{f0001} the menu\n</div>",
                "The icon opens the menu",
                false,
            ),
            // A literal element that closes itself, or is not closed, encloses nothing.
            (
                "<div>\n<Script src=\"x\" />\nThe **port** is always fixed\n</div>",
                "The port is always fixed",
                true,
            ),
            (
                "<div>\n<Code />\nThe **port** is always fixed\n</div>",
                "The port is always fixed",
                true,
            ),
            (
                "<div>\n<code>\nThe **port** is always fixed\n</div>",
                "The port is always fixed",
                true,
            ),
            (
                "<div>\n<Code />\nThe **port** is always <code>fixed</code>\n</div>",
                "The port is always fixed",
                true,
            ),
            (
                "<div><code>\nThe **port** is always\n\nfixed</code></div>",
                "The port is always fixed",
                true,
            ),
            // One that is closed holds text: also a backtick, or a backslash at its end.
            (
                "<div><pre>\n# a **b** &lt;c&gt;\n- [d](e) <i>f</i>\n</pre></div>",
                "`# a **b** <c> - [d](e) f`",
                true,
            ),
            (ticks, "a grave accent here", true),
            (
                "<p><code>C:\\</code> is **the** system drive</p>",
                "is the system drive",
                true,
            ),
            (
                "<p><code>C:\\</code> is **the** system drive</p>",
                "`C:\\` is the system drive",
                true,
            ),
            (
                "<div><pre>a <i>b</i> **c** d</pre></div>",
                "`a b **c** d`",
                true,
            ),
            (
                "<div><code>a <code> **b** c</code></div>",
                "`a **b** c`",
                true,
            ),
            // Its closing tag may only stand before it.
            (
                "<div></code> <code> the **port** is fixed</div>",
                "the port is fixed",
                true,
            ),
            // What never ends starts no block that is left unread, also in a list.
            (
                "<ul>\n-\t<!-- the **port** is fixed\n</ul>",
                "the port is fixed",
                true,
            ),
            (
                "<p><code><https://a/b_c></code> is the address</p>",
                "`<https://a/b_c>` is the address",
                true,
            ),
            (
                "<p>See [a <code>b](c)</code> for more</p>",
                "See [a `b](c)` for more",
                true,
            ),
            (
                "<p>See <code>[a</code> b](c) for more</p>",
                "See `[a` b](c) for more",
                true,
            ),
            // A code span ends at as many backticks as it starts with.
            (
                "<Note>\nWrite ``<!-- a -->`` or ``b ` <!-- c -->`` there\n</Note>",
                "Write ``<!-- a -->`` or ``b ` <!-- c -->`` there",
                true,
            ),
            // Autolinks are links.
            (
                "<div>\nSee <https://example.com/a> for more\n</div>",
                "See https://example.com/a for more",
                true,
            ),
            // What never ends is text, and what follows is read as ever.
            (
                "<div>\n<!-- the <b>port</b> is always **fixed**\n</div>",
                "the port is always fixed",
                true,
            ),
            (
                "<div>\nif a <b then the **port** is fixed\n</div>",
                "then the port is fixed",
                true,
            ),
            // A processing instruction ends at `?>`.
            (
                "<div>\nHello <?php echo $a->b; ?> dear reader there\n</div>",
                "Hello dear reader there",
                true,
            ),
            (
                "<?php echo $a->b; ?> the port is fixed",
                "b; ?> the port is fixed",
                false,
            ),
        ]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_html_block_keeps_its_block_structure_and_hides_its_comments() {
        let wrong = misjudged(&[
            // Lists, fences and headings, however far they are indented.
            (
                "<Note>\n      - The **port** is fixed\n      - Never change it\n</Note>",
                "The port is fixed Never change it",
                true,
            ),
            (
                "<Tab>\n    ```sh\n    rm <path> now please\n    ```\n    The **port** is fixed\n</Tab>",
                "rm now please The port",
                false,
            ),
            (
                "<Tab>\n    ```sh\n    rm <path> now please\n    ```\n    The **port** is fixed\n</Tab>",
                "`rm <path> now please` The port is fixed",
                true,
            ),
            (
                "<Tab>\n  ```sh\n  a\n  ```\n        <b>The **port**</b> is fixed\n  now\n</Tab>",
                "The port is fixed",
                true,
            ),
            (
                "<Tab>\n    ```sh\n    a\n\n    b\n    ```\n    The **port** is fixed\n</Tab>",
                "The port is fixed",
                true,
            ),
            (
                "<Tab>\n    ```\n    a\n    ```\n\n    cp <x> to there now\n\n    ```\n    b\n    ```\n</Tab>",
                "cp to there now",
                false,
            ),
            (
                "<Tab>\n```sh\na\n\nb\n`````\n</Tab>\n\nThe **port** is fixed",
                "The port is fixed",
                true,
            ),
            (
                "<Tab>\n```sh\na\n\nThe **port** is fixed",
                "The port is fixed",
                true,
            ),
            (
                "<Tab>\n```sh\na ~~~ <!-- b --> c\n```\n</Tab>",
                "`a ~~~ <!-- b --> c`",
                true,
            ),
            ("<p>~~a <code>**b**</code> d~~</p>", "a `**b**` d", true),
            (
                "<Note>\n-\t```sh\n\trm <path> now ok\n\t```\n</Note>",
                "rm now ok",
                false,
            ),
            (
                "<Note>\n\t- ```sh\n\t  rm <path> now ok\n\t  ```\n</Note>",
                "`rm <path> now ok`",
                true,
            ),
            // A blank line in a fence does not end the block, nor swap code and prose.
            (
                "<Tab>\n```sh\nmake\n\nrm <path> now please\n```\n</Tab>\n\nThe **port** is fixed.",
                "rm now please",
                false,
            ),
            (
                "<Tab>\n```sh\nmake\n\nrm <path> now please\n```\n</Tab>\n\nThe **port** is always fixed.",
                "The port is always fixed.",
                true,
            ),
            (
                "<Tab>\n~~~~\nmake\n\n~~~\n\nrm <path> now please\n~~~~\n</Tab>\n\nThe **port** is fixed.",
                "`rm <path> now please`",
                true,
            ),
            (
                "<Tab>\n~~~~\nmake\n\n~~~\n\nrm <path> now please\n~~~~\n</Tab>\n\nThe **port** is fixed.",
                "The port is fixed",
                true,
            ),
            (
                "<Tab>\nFirst:\n~~~\nmake\n\nrm <path> now please\n~~~\n</Tab>",
                "rm now please",
                false,
            ),
            (
                "<Tab>\n```\n```x\n\nrm <path> now please\n```\n</Tab>",
                "rm now please",
                false,
            ),
            // Blank lines elsewhere still end a block.
            (
                "<p>\n```a``` is code\n</p>\n\n[g]: /u\n\nRead [the port][g] now\n\n```\nz\n```",
                "Read the port now",
                true,
            ),
            (
                "<p>x</p>\n\n- ```\n  a\n  ```\n\ntext\n\n[g]: /u\n\nRead [the port][g] now\n\n- ```\n  b\n  ```",
                "Read the port now",
                true,
            ),
            // A tag over several lines is one tag, whatever its lines start with.
            (
                "<div>\n<Card\n  title=\"x\"\n>The **port** is fixed</Card>\n</div>",
                "The port is fixed",
                true,
            ),
            (
                "<div>\nThe port <Tip\n  title=\"x\"\n>is **fixed**</Tip> today\n</div>",
                "The port is fixed today",
                true,
            ),
            // A line break is no end of a paragraph.
            (
                "<table><tr><td>**The port<br>is fixed**</td></tr></table>",
                "The port is fixed",
                true,
            ),
            // A comment is hidden whole, lists and blank lines in it included.
            (
                "<div>\n<!-- to do:\n- say the port is fixed\n-->\n</div>",
                "say the port is fixed",
                false,
            ),
            (
                "<!-- to do:\n\n- say the port is fixed\n\n# for now\n-->",
                "say the port is fixed",
                false,
            ),
            (
                "```\nwrite it <!-- x --> now please\n```",
                "write it now please",
                false,
            ),
            (
                "The state a --> b is fixed[^1] here.\n\n[^1]: note",
                "The state a --> b is fixed[^1] here.",
                true,
            ),
            // Emphasis does not reach from one cell into the next.
            (
                "<table><tr><td>the area a*b in feet</td><td>c*d</td></tr></table>",
                "the area ab in feet",
                false,
            ),
            // A link whose definition stands elsewhere on the Page.
            (
                "<Note>\nRead [the **full** guide][g] before you go\n</Note>\n\n[g]: https://e.example/g",
                "Read the full guide before you go",
                true,
            ),
            // A tag beside Markdown, where only the reading that keeps tags has both.
            (
                "Then **rm** <source> now please.",
                "Then rm <source> now please.",
                true,
            ),
            (
                "Then **rm** <source> now please.",
                "Then rm <label> now please.",
                false,
            ),
            (
                "<Note>\nUse a[port][fixed] in **the** code\n</Note>",
                "Use a[port][fixed] in the code",
                true,
            ),
            // A tag after a list marker starts no block that is left unread.
            (
                "<ul>\n- <p>The **port** is always fixed</p>\n</ul>",
                "The port is always fixed",
                true,
            ),
        ]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn an_answer_in_html_is_read_like_a_page_in_html() {
        let (_dir, config) = vault(&[("alpha", "u", "active", "Run `rm <path>` now please ok")]);
        for (answer, verdict) in [
            (
                "<Note>\nIt says \"Run `rm <path>` now please ok\".\n</Note>",
                Verdict::Verified,
            ),
            (
                "<Note>\nIt says \"Run `rm <file>` now please ok\".\n</Note>",
                Verdict::Missing,
            ),
            (
                "<blockquote>**Run** `rm <path>` now please ok</blockquote>",
                Verdict::Verified,
            ),
        ] {
            assert_eq!(
                check(&config, answer).quotes[0].verdict,
                verdict,
                "{answer}"
            );
        }
    }

    #[test]
    fn an_elision_before_a_number_is_not_a_decimal_point() {
        let wrong = misjudged(&[
            (
                "It takes 5 seconds to start up",
                "\u{2026}5 seconds to start up",
                true,
            ),
            (
                "It takes .5 seconds to start up",
                "\u{2026}5 seconds to start up",
                false,
            ),
            (
                "It takes .5 seconds to start up",
                "\u{2026}.5 seconds to start up",
                true,
            ),
            (
                "It takes 5 seconds to start up",
                "\u{2026}.5 seconds to start up",
                false,
            ),
            (
                "The port is ...4317 for all users",
                "The port is ...4317 for all users",
                true,
            ),
            (
                "The port is ...4317 for all users",
                "4317 for all users",
                true,
            ),
            (
                "The port is ...4317 for all users",
                ".4317 for all users",
                false,
            ),
        ]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bracketed_dots_inside_a_word_belong_to_it() {
        let page = "Then a[...].copy() returns a new array. Slices with a[...] are views of it.";
        let wrong = misjudged(&[
            (page, "Then a[...].copy() returns a new array.", true),
            (page, "Then a[\u{2026}].copy() returns a new array.", true),
            (page, "Slices with a[...] are views", true),
            (page, "Then a[...] returns a new array", false),
            (page, "Then a.copy() returns a new array.", false),
            (page, "returns a new [...]are views of it", true),
            // Right after a word they are an index.
            (page, "returns a new[...] are views of it", false),
            (page, "Then a[...], a new array", false),
        ]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn hunks_out_of_order_are_not_applied_twice() {
        let diff = "@@ -2,2 +2 @@\n two\n-gone\n@@ -1,2 +1 @@\n one\n-old\n";
        assert_eq!(
            previous_texts("one\ntwo", diff),
            ["old\n", "one\ntwo\ngone"]
        );
    }

    #[test]
    fn a_previous_version_is_rebuilt_exactly() {
        const LINES: [&str; 6] = ["a", "b", "c", "", "- a", "@@ -1 +1 @@"];
        let mut roll = dice(5);
        let mut changed = 0;
        for _ in 0..5_000 {
            let old: Vec<&str> = (0..roll(16)).map(|_| LINES[roll(6)]).collect();
            // A few edits, so that hunks with context and far apart are common too.
            let mut new = old.clone();
            for _ in 0..=roll(3) {
                let at = roll(new.len() + 1);
                match roll(3) {
                    0 => new.insert(at, LINES[roll(6)]),
                    1 if at < new.len() => drop(new.remove(at)),
                    _ => new.truncate(at.max(new.len() / 2)),
                }
            }
            // Stored content has no final newline.
            let (old, new) = (old.join("\n"), new.join("\n"));
            let (old, new) = (old.trim(), new.trim());
            if old == new {
                continue;
            }
            changed += 1;
            let diff = crate::ingest::unified_diff(old, new);
            assert_eq!(
                previous_texts(new, &diff),
                [old],
                "{old:?} -> {new:?}\n{diff}"
            );
        }
        assert!(changed > 3_000, "{changed}");
    }

    /// A linear congruential generator: `roll(n)` is below `n`.
    fn dice(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |below| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        }
    }

    /// Sentences whose words are known, each word in some markup and the whole in some
    /// element: what a reader sees is there, and nothing else is.
    #[test]
    fn a_sentence_is_found_as_its_reader_sees_it_whatever_holds_it() {
        // `@` is the word. The second form is how an answer quotes what the first shows.
        const MARKUP: [(&str, &str); 16] = [
            ("@", "@"),
            ("@", "@"),
            ("**@**", "@"),
            ("_@_", "@"),
            ("`@`", "@"),
            ("`<@>`", "`<@>`"),
            ("`a<@>b`", "`a<@>b`"),
            ("`<!--@-->`", "`<!--@-->`"),
            ("<kbd>@</kbd>", "@"),
            ("<b class=\"x > y\">**@**</b>", "@"),
            ("[@](https://e.example/a_b_)", "@"),
            ("[<i>@</i>][ref]", "@"),
            ("&lt;@&gt;", "`<@>`"),
            ("<!-- hidden ** `words --> @", "@"),
            ("<https://e.example/@>", "https://e.example/@"),
            ("**<kbd>@</kbd>:**", "@:"),
        ];
        const HOLDERS: [&str; 12] = [
            "<div>@</div>",
            "<div>\n@\n</div>",
            "<table>\n  <tr>\n    <td>one *</td><td>@</td><td>* two</td>\n  </tr>\n</table>",
            "<Note>\n      @\n</Note>",
            "<Note>\n\n@\n\n</Note>",
            "<details>\n<summary>**more</summary>\n<p>\n@</p>\n</details>",
            "<Steps>\n  <Step\n    title=\"x\"\n  >\n    @\n  </Step>\n</Steps>",
            "<Tab>\n  ```sh\n  one\n\n  <two>\n  ```\n  @\n</Tab>",
            "<ul>\n  <li><div>@</div></li>\n</ul>",
            "<Note>\n  1. one\n  - @\n  - two\n</Note>",
            "<div>\n<pre>\n# ` **one\n</pre>\n@\n<code>two_ `</code></div>",
            "<section><Script src=\"a\" />@ <!-- never closed</section>",
        ];
        let mut roll = dice(23);
        let mut pages = Vec::new();
        let (mut said, mut unsaid) = (String::new(), String::new());
        for id in 0..600 {
            let words: Vec<(String, String)> = (0..5 + roll(4))
                .map(|at| {
                    let (page, answer) = MARKUP[roll(MARKUP.len())];
                    let word = format!("w{id}x{at}");
                    (page.replace('@', &word), answer.replace('@', &word))
                })
                .collect();
            let written: Vec<&str> = words.iter().map(|(page, _)| page.as_str()).collect();
            let mut seen: Vec<&str> = words.iter().map(|(_, answer)| answer.as_str()).collect();
            let sentence = written.join([" ", "\n", "  \n"][roll(3)]);
            let holder = HOLDERS[roll(HOLDERS.len())];
            pages.push(format!(
                "{}\n\n[ref]: https://e.example/",
                holder.replace('@', &sentence)
            ));
            said += &format!("> {}\n\n-\n\n", seen.join(" "));
            // One inner word changed, dropped or added.
            let at = 1 + roll(seen.len() - 2);
            match roll(3) {
                0 => seen[at] = "other",
                1 => drop(seen.remove(at)),
                _ => seen.insert(at, "other"),
            }
            unsaid += &format!("> {}\n\n-\n\n", seen.join(" "));
        }
        let uris: Vec<String> = (0..pages.len()).map(|id| format!("{id:03}")).collect();
        let rows: Vec<_> = pages
            .iter()
            .zip(&uris)
            .map(|(page, uri)| ("alpha", uri.as_str(), "active", page.as_str()))
            .collect();
        let (_dir, config) = vault(&rows);
        for (answer, expected) in [(said, Verdict::Verified), (unsaid, Verdict::Missing)] {
            let report = check(&config, &answer);
            assert_eq!(report.quotes.len(), pages.len());
            for (quote, page) in report.quotes.iter().zip(&pages) {
                assert_eq!(quote.verdict, expected, "{}\n{page}", quote.text);
            }
        }
    }

    /// Text in a literal element is shown as it is, whatever it would be as Markdown.
    #[test]
    fn a_literal_element_shows_its_text_as_it_is() {
        const TOKENS: [&str; 16] = [
            "**a**", "(_b_)", "`", "``", "\\", "\\*", "[x](y)", "![x][y]", "<b>", "</pre>",
            "&amp;", "~~c~~", "|", "<!--", "#", "1.",
        ];
        const HOLDERS: [&str; 4] = [
            "<div><pre>\n@\n</pre> and `more` **text**</div>",
            "<p><code>@</code> and `more` **text**</p>",
            "<table><tr><td><code>`</code></td><td><code>@</code></td></tr></table>",
            "<pre>\n@\n</pre>",
        ];
        let mut roll = dice(3);
        let mut wrong = Vec::new();
        for id in 0..400 {
            let mut tokens: Vec<String> = (0..4 + roll(5))
                .map(|at| format!("{}{at}", TOKENS[roll(TOKENS.len())]))
                .collect();
            let shown = tokens.join([" ", "\n", "\n    "][roll(3)]);
            let html = shown.replace('&', "&amp;").replace('<', "&lt;");
            let page = HOLDERS[roll(HOLDERS.len())].replace('@', &html);
            let readings = Readings::of(&page);
            let said = |tokens: &[String]| {
                let answer = format!("> ~~~\n> {}\n> ~~~", tokens.join("\n> "));
                let quote = extract_quotes(&answer).remove(0);
                Wanted::of(&quote.words).is_in(&readings.plain)
            };
            let as_shown = said(&tokens);
            let dropped = tokens.remove(1 + roll(tokens.len() - 2));
            if !as_shown || said(&tokens) {
                wrong.push((id, page.clone(), dropped));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn hostile_html_takes_linear_time_and_never_panics() {
        let started = std::time::Instant::now();
        for unit in [
            "<div>",
            "<code>",
            "<!-- ",
            "<a x=\"",
            "- <p>",
            "<pre>`</pre>",
            "` `` ",
            "```\n\n<Tab>\n",
            "    ~~~\n\n",
        ] {
            let text = format!("<div>\n{}", unit.repeat(100_000));
            let readings = Readings::of(&text);
            let _ = (readings.tagged.len(), readings.written.len());
            extract_quotes(&text);
        }
        // Linear work takes seconds even unoptimized; quadratic work takes many minutes.
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());

        const TOKENS: [&str; 24] = [
            "<b>",
            "</b>",
            "<div>",
            "</div>",
            "<!--",
            "-->",
            "`",
            "```",
            "\n",
            "\n\n",
            " ",
            "é",
            "\u{a0}",
            "<code>",
            "</code>",
            "\\",
            "**",
            "\"",
            "> ",
            "- ",
            "<blockquote>",
            "</blockquote>",
            "<",
            "\r\n",
        ];
        let mut roll = dice(99);
        for _ in 0..2_000 {
            let text: String = (0..roll(40)).map(|_| TOKENS[roll(TOKENS.len())]).collect();
            let readings = Readings::of(&text);
            // The two lazy readings are made by looking at them.
            let _ = (readings.tagged.len(), readings.written.len());
            extract_quotes(&text);
        }
    }

    #[test]
    fn an_elision_may_have_punctuation_on_its_outer_side() {
        let page = "First install the tool, then run it on port 4317 with .5 seconds to spare. Use --force (or not) in $HOME.";
        let code = "Call f(...args) or [...items, x] and '...'.join(y) on 0...5, 1.5, now. \
                    Then g('...', z) and h too.";
        let wrong = misjudged(&[
            (page, "First install..., run it on", true),
            (page, "First install...; run it on", true),
            (page, "First install...\" run it on", true),
            (page, "First install...?! run it on", true),
            (page, "First install \"...port 4317 with", true),
            (page, "First install \u{ab}...port 4317 with", true),
            (page, "First install \u{300c}...port 4317 with", true),
            (page, "First install ......port 4317 with", true),
            (page, "First install ......4317 with .5 seconds", true),
            (page, "First install ......5 seconds to spare", false),
            (page, "First install \"...--force (or not)", true),
            (page, "to spare. Use --force (or not)..., $HOME", true),
            (page, "First install \"...$HOME", true),
            (page, "First install ...\"port\"... 4317 with", true),
            (code, "Then g('...', and h too", false),
            (code, "Then g('...', z) and h", true),
            (page, "First install \"...5 seconds to spare", false),
            // No word goes with the dots.
            (page, "First reinstall..., run it on", false),
            (page, "First install \"...ports 4317 with", false),
            (code, "Call f(...args) or [...items, x]", true),
            (code, "Call [...items, x] and", false),
            (code, "Call f(...x] and", false),
            (code, "and '...'.join(y) on 0...5, 1.5,", true),
            (code, "Call '...'.join(y) on 0...5,", false),
            (code, "join(y) on 0...5, now.", false),
        ]);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Every way a document can hold a fence, one after the other: whatever came before, the
    /// next block is read as what it is.
    #[test]
    fn no_block_changes_how_the_blocks_after_it_are_read() {
        const BLOCKS: [&str; 22] = [
            "- ```sh\n  a\n  ```",
            "1. ```sh\n   a\n\n   b\n   ```",
            "- one\n  ```\n  a\n\n  b\n  ```\n- two",
            "    ```",
            "one\n\n    ```sh\n    a\n\n    b\n    ```",
            "~~~\na\n\n```\n~~~",
            "````\n```\n\n```x\n````",
            "> ```sh\n> a\n>\n> b\n> ```",
            "> <Tab>\n> ```sh\n> a\n>\n> rm <path> ID now ok\n> ```\n> </Tab>",
            "<Tab>\n```sh\na\n\nrm <path> ID now ok\n```\n</Tab>",
            "<Tab>\n  ~~~sh\n  a\n\n  rm <path> ID now ok\n  ~~~\n</Tab>",
            "<Tab>\n    ```sh\n    a\n\n    rm <path> ID now ok\n    ```\n    text\n</Tab>",
            "<Note>\n- ```sh\n  a\n\n  rm <path> ID now ok\n  ```\n</Note>",
            "<Note>\n  1. ```sh\n     rm <path> ID now ok\n     ```\n  2. two\n</Note>",
            "<Note>\n- ~~~html\n  <b>\n  rm <path> ID now ok\n  ~~~\n</Note>",
            "- <Tab>\n  ```sh\n  a\n\n  rm <path> ID now ok\n  ```\n  </Tab>",
            "<div>\n<p>one</p>\n\n</div>",
            "<Note>\none\n</Note>",
            "| x | y |\n|---|---|\n| a | b |",
            "one ``` two\n\nthree ~~~ four",
            "```one``` two",
            "[ref]: https://e.example/",
        ];
        let mut roll = dice(41);
        let mut pages = Vec::new();
        let (mut said, mut unsaid) = (String::new(), String::new());
        for id in 0..500 {
            let mut page = String::new();
            for at in 0..1 + roll(6) {
                let block = BLOCKS[roll(BLOCKS.len())].replace("ID", &format!("x{id}y{at}"));
                if block.contains("<path>") {
                    said += &format!("> `rm <path> x{id}y{at} now ok`\n\n-\n\n");
                    unsaid += &format!("> rm x{id}y{at} now ok\n\n-\n\n");
                }
                page += &format!("{block}\n\n");
            }
            page += &format!("The **port** x{id} is <kbd>always</kbd> fixed.\n");
            said += &format!("> The port x{id} is always fixed.\n\n-\n\n");
            unsaid += &format!("> The port x{id} is never fixed.\n\n-\n\n");
            // The same page as an answer: its last quote is found, and is not in the vault.
            let answer = format!("{page}\n> nobody ever **wrote** this down\n");
            let last = extract_quotes(&answer).pop().map(|quote| quote.text);
            assert_eq!(
                last.as_deref(),
                Some("nobody ever wrote this down"),
                "{answer}"
            );
            pages.push(page);
        }
        let uris: Vec<String> = (0..pages.len()).map(|id| format!("{id:03}")).collect();
        let rows: Vec<_> = pages
            .iter()
            .zip(&uris)
            .map(|(page, uri)| ("alpha", uri.as_str(), "active", page.as_str()))
            .collect();
        let (_dir, config) = vault(&rows);
        for (answer, expected) in [(said, Verdict::Verified), (unsaid, Verdict::Missing)] {
            for quote in check(&config, &answer).quotes {
                let id = quote
                    .text
                    .split('x')
                    .nth(1)
                    .and_then(|t| t.split(['y', ' ']).next());
                let page = &pages[id.and_then(|id| id.parse().ok()).unwrap_or(0)];
                assert_eq!(quote.verdict, expected, "{}\n{page}", quote.text);
            }
        }
    }

    #[test]
    fn each_punctuation_mark_is_ignored_at_an_end_and_no_sign_is() {
        let brackets = "()[]{}\u{ff08}\u{ff09}\u{ff3b}\u{ff3d}\u{ff5b}\u{ff5d}【】〔〕〈〉《》";
        let others = ",;:!?\"'«»‹›。，、；：！？．＂＇「」『』｡､｢｣";
        for mark in brackets.chars().chain(others.chars()).chain(['.']) {
            let word = format!("{mark}word{mark}");
            assert_eq!(loosened(&word, true, true), "word", "{mark}");
        }
        for sign in "-%$+/*<>=&#@_~|\\^`".chars() {
            let word = format!("{sign}word{sign}");
            assert_eq!(loosened(&word, true, true), word, "{sign}");
        }
        // On the outer side of an elision, a bracket makes it code.
        for (marks, parts) in [(brackets, 1), (others, 2)] {
            for mark in marks.chars() {
                for quote in [format!("a {mark}...b"), format!("a...{mark} b")] {
                    assert_eq!(Wanted::of(&quote).parts.len(), parts, "{quote}");
                }
            }
        }
    }

    #[test]
    fn only_words_with_a_letter_or_a_digit_count() {
        assert_eq!(Wanted::of("a + b = 5 \u{2014} ok | <b>").count(), 5);
    }

    /// What the answer's only quote gets from a vault with this one Page.
    fn verdict_on(page: &str, answer: &str) -> Verdict {
        let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
        let report = verify(&config, answer, &[], 2).expect("verify");
        assert_eq!(report.quotes.len(), 1, "{answer}: {report:?}");
        report.quotes[0].verdict
    }

    #[test]
    fn no_block_of_a_quote_goes_unchecked() {
        let steps = "1. Open the app\n2. Click on save\n3. Wait a bit\n4. ";
        let text = "[Open](https://e.example/ \"one two three\") the app now.\n\n";
        for (start, there, invented) in [
            (steps, "`halt now`", "`reboot now`"),
            (
                steps,
                "\n   ```sh\n   halt now\n   ```",
                "\n   ```sh\n   rm -rf /\n   ```",
            ),
            (
                text,
                "| a | b |\n|---|---|\n| `x` | `y` |",
                "| a | b |\n|---|---|\n| `x` | `z` |",
            ),
            (text, "<p>it is there</p>", "<p>it is not there</p>"),
            (text, "***\n\n    halt now", "***\n\n    reboot now"),
        ] {
            let page = format!("{start}{there}\n\nThe end.\n");
            for (end, verdict) in [(there, Verdict::Verified), (invented, Verdict::Missing)] {
                let answer: String = format!("{start}{end}")
                    .lines()
                    .map(|line| format!("> {line}\n"))
                    .collect();
                assert_eq!(verdict_on(&page, &answer), verdict, "{answer}");
            }
        }
    }

    #[test]
    fn a_quote_with_tags_is_found_as_written_and_as_read() {
        let port = "The port[^1] is <kbd>fixed</kbd> for all users.";
        let press = "Press <kbd>Ctrl</kbd> twice<br>to stop it now.";
        let page = format!("{port}\n\n{press}\n\n[^1]: a note\n");
        for answer in [
            format!("> {port}"),
            format!("> {press}"),
            format!("\"{port}\""),
            format!("\"{press}\""),
            format!("<blockquote>{press}</blockquote>"),
            format!("<blockquote><p>{press}</p></blockquote>"),
        ] {
            assert_eq!(verdict_on(&page, &answer), Verdict::Verified, "{answer}");
            let changed = answer.replace("kbd", "b");
            assert_eq!(verdict_on(&page, &changed), Verdict::Missing, "{changed}");
        }
    }

    #[test]
    fn raw_text_is_compared_with_raw_text_only() {
        // The raw text of the first quote is what the code of the Page says; its words are
        // not. The second quote says as code what the Page has as syntax.
        let page = "```\na [b c](d) e\n```\n\nUse **the** old port.";
        assert_eq!(verdict_on(page, "> *a* [b c](d) e"), Verdict::Missing);
        assert_eq!(
            verdict_on(page, "> `Use **the** old port.`"),
            Verdict::Missing
        );
    }

    #[test]
    fn a_title_is_a_word_that_a_quote_may_leave_out() {
        let page = "Read [the guide](https://e.example/ \"Second edition\") first.";
        for (quote, verdict) in [
            ("Read the guide first.", Verdict::Verified),
            ("Read [the guide](u) first.", Verdict::Verified),
            (
                "Read [the guide](u \"Second edition\") first.",
                Verdict::Verified,
            ),
            (
                "Read [the guide](u \"Third edition\") first.",
                Verdict::Missing,
            ),
            (
                "Read ![the guide](u \"Third edition\") first.",
                Verdict::Missing,
            ),
        ] {
            assert_eq!(verdict_on(page, &format!("> {quote}")), verdict, "{quote}");
        }
        let report = verify(
            &vault(&[]).1,
            "> Read [the guide](u \"Third edition\") first.",
            &[],
            1,
        );
        assert_eq!(
            report.expect("verify").quotes[0].text,
            "Read \"Third edition\" the guide first."
        );
    }

    #[test]
    fn characters_that_ingestion_removes_do_not_hide_a_quote() {
        let clean = "The port is fixed for every user.";
        let covert = "The\u{feff} po\u{ad}rt is\u{200b} fixed\u{202e} for every user\u{1}.";
        for page in [clean, covert] {
            for quote in [clean, covert] {
                for answer in [format!("> {quote}"), format!("\"{quote}\"")] {
                    assert_eq!(
                        verdict_on(page, &answer),
                        Verdict::Verified,
                        "{page:?} {quote:?}"
                    );
                }
            }
        }
        assert_eq!(
            verdict_on(clean, &format!("\u{feff}> {clean}")),
            Verdict::Verified
        );
    }

    /// Whole Pages of random blocks, quoted as they are and with one word changed.
    #[test]
    fn a_quote_of_any_blocks_is_found_whole_and_in_no_other_form() {
        // Each `@` is a word that no other place has.
        const BLOCKS: [&str; 21] = [
            "@ @ **@** @ @",
            "1. @ @\n2. `@ @`\n3. @",
            "- @\n  - @ @\n\n    @",
            "```sh\n@ @\n\n@ @\n```",
            "~~~\n> @ @\n@\n~~~",
            "    @ @\n    @",
            "| @ | @ |\n|---|---|\n| `@` | @ @ |",
            "<p>@ @ <b>@</b></p>",
            "<div>\n@ @\n\n**@** @\n</div>",
            "<details><summary>@</summary>\n\n@ @\n\n</details>",
            "<Note>\n- ```sh\n  @ @\n\n  @\n  ```\n</Note>",
            "[@ @](https://e.example/ \"@ @\") @",
            "![@ @](https://e.example/i.png '@ @')",
            "[@ @][rID]\n\n[rID]: https://e.example/ \"@ @\"",
            "@ @[^ID] @ @",
            "@ @[^nID] @\n\n[^nID]: @ @",
            "Press <kbd>@</kbd> @<br>@ @",
            "# @ @",
            "> @ @\n> @\n>\n> > @",
            "@ @\\\n@ `@ <@> @`\n@",
            "@\n\n***",
        ];
        let mut roll = dice(83);
        let found = |page: &str, text: &str| {
            let answer: String = text.lines().map(|line| format!("> {line}\n")).collect();
            let mut quotes = extract_quotes(&answer);
            assert_eq!(quotes.len(), 1, "{answer}");
            let quote = Search::of(quotes.remove(0));
            quote.found_in(&[Readings::of(page)]).is_some()
        };
        for id in 0..2_000 {
            let blocks: Vec<&str> = (0..2 + roll(4))
                .map(|_| BLOCKS[roll(BLOCKS.len())])
                .collect();
            let blocks: Vec<String> = blocks
                .iter()
                .enumerate()
                .map(|(at, block)| block.replace("ID", &format!("{id}n{at}")))
                .collect();
            let template = blocks.join("\n\n");
            let slots = template.matches('@').count();
            let fill = |change: Option<(usize, usize)>| {
                let mut parts = template.split('@');
                let mut out = parts.next().unwrap_or_default().to_string();
                for (slot, part) in parts.enumerate() {
                    out += &match change {
                        Some((at, 0)) if at == slot => "changed".to_string(),
                        Some((at, 1)) if at == slot => format!("w{id}x{slot} added"),
                        Some((at, _)) if at == slot => String::new(),
                        _ => format!("w{id}x{slot}"),
                    };
                    out += part;
                }
                out
            };
            let page = fill(None);
            assert!(found(&page, &page), "{page}");
            // One word of the last block, and one of any.
            let last = blocks.last().map_or(0, |block| block.matches('@').count());
            for slot in [slots - 1 - roll(last), roll(slots)] {
                // Without its first or last word a quote is still a true one.
                let inside = slot > 0 && slot < slots - last;
                let kind = roll(if inside { 3 } else { 2 });
                let changed = fill(Some((slot, kind)));
                assert!(!found(&page, &changed), "{changed}\n\n{page}");
            }
        }
    }

    #[test]
    fn a_comment_mark_in_code_does_not_hide_the_raw_text() {
        let row = "| `<!-- prettier-ignore -->` | Skips the next node only |";
        let table = "| key | value |\n|---|---|\n";
        let marks = format!(
            "Open with `<!--` first.\n\n{table}| retries | three attempts only |\n\n\
             Close it with `-->` last."
        );
        let fence = "The port[^1] is fixed.\n\n```html\n<!-- a -->\nb\n```";
        let html = "The port[^1] is fixed.\n\n<Tab>\n```html\n<!-- a -->\n\nb\n```\n</Tab>";
        let block = "The port[^1] is fixed.\n\n<Tab>\n\nUse `<!-- a -->` or `<!--` now.\n</Tab>";
        for (page, quote, old, new) in [
            (format!("{table}{row}"), row, "next", "last"),
            (format!("{table}{row}"), row, "prettier", "eslint"),
            (marks, "| retries | three attempts only |", "three", "four"),
            (format!("{fence}\n\n[^1]: a"), fence, "\nb", "\nc"),
            (format!("{fence}\n\n[^1]: a"), fence, "-- a", "-- c"),
            (format!("{html}\n\n[^1]: a"), html, "\nb", "\nc"),
            (format!("{html}\n\n[^1]: a"), html, "-- a", "-- c"),
            (format!("{block}\n\n[^1]: a"), block, "-- a", "-- c"),
        ] {
            for (quote, verdict) in [
                (quote.to_string(), Verdict::Verified),
                (quote.replace(old, new), Verdict::Missing),
            ] {
                let answer: String = quote.lines().map(|line| format!("> {line}\n")).collect();
                assert_eq!(verdict_on(&page, &answer), verdict, "{answer}\n{page}");
            }
        }
    }

    #[test]
    fn frontmatter_is_found_as_written() {
        let front = "---\ntitle: The <!-- a --> port\nis: \"fixed\" now\n---";
        let answer: String = front.lines().map(|line| format!("> {line}\n")).collect();
        let page = format!("{front}\n\nText.");
        assert_eq!(verdict_on(&page, &answer), Verdict::Verified);
    }

    #[test]
    fn the_text_of_a_comment_is_not_found_as_written_either() {
        for page in [
            "a <!-- the port is fixed --> b",
            "a <!-- so\nthe port is fixed\n--> b",
            "<!-- the port is fixed -->",
            "<!-- so\n\nthe port is fixed\n\n-->\n\nb",
            "<!--\n```\na\n\nthe port is fixed\n```\n-->",
            "> <!-- so\n> the port is fixed\n> --> b",
            "- <div>\n  a <!-- so\n  the port is fixed --> b\n  </div>",
            "-\t<div>\n\t\ta <!-- the port is fixed --> b\n\t</div>",
            "<div>\n`<!--` <!-- the port is fixed --> `-->`\n</div>",
            "<pre>\na <!-- the port is fixed --> b\n</pre>",
            "<textarea>\n`a\n\n<!-- the port is fixed --> `\n</textarea>",
            "<div>\\`a <!-- the port is fixed --> `</div>",
            "`<!--` a <!-- the port is fixed --> `-->`",
            "\\<!-- a <!-- the port is fixed --> b",
            "# a <!-- the port is fixed -->",
            "| a | b |\n|---|---|\n| <!-- the port is fixed --> | d |",
            // A cell that the table has no column for is not shown at all.
            "| a | b |\n|---|---|\n| c | d | <!-- the port is fixed --> |",
            "[a <!-- the port is fixed --> b](u)",
            // No comments, but not shown to a reader either.
            "a [b](u \"<!-- the port is fixed -->\") c",
            "<div>a [b](u \"<!-- the port is fixed -->\") c</div>",
            "a <a title=\"<!-- the port is fixed -->\">b</a> c",
            "<div>a <a title=\"<!-- the port is fixed -->\">b</a> c</div>",
            "[a]: u \"<!-- the port is fixed -->\"",
            "```<!-- the port is fixed -->\na\n```",
        ] {
            for answer in [
                "> the port is fixed",
                "\"the port is fixed\"",
                "> so the port is fixed",
            ] {
                assert_eq!(verdict_on(page, answer), Verdict::Missing, "{page}");
            }
        }
        // One that is never closed is text, as read and as written.
        for page in [
            "a <!-- the port[^1] is fixed",
            "<!-- so\n\nthe port[^1] is fixed",
        ] {
            let page = format!("{page}\n\n[^1]: b");
            assert_eq!(
                verdict_on(&page, "> the port[^1] is fixed"),
                Verdict::Verified,
                "{page}"
            );
        }
    }

    /// Comment marks anywhere: as written, the words behind one are there when a reader sees
    /// them, and only then.
    #[test]
    fn a_comment_mark_hides_as_written_what_it_hides_as_read() {
        #[rustfmt::skip]
        const TOKENS: [&str; 32] = [
            "\t", "\r\n", "<!-- @ --> ", "<!-- @ --> ", "` <!-- @ --> `", "` <!-- @ --> `", "```\n<!-- @ -->\n```\n",
            "<!--", "--> ", "<!-- @\n", "@ --> ", "[@](u \"<!-- @ -->\") ", "<b t=\"<!-- @ -->\">",
            "```<!-- @ -->\n", "| ", "| ", "\n|---|\n", "\n[r]: u '<!-- @ -->'\n", "@ ", "@ ",
            "`", "```\n", "> ", "- ", "<div>\n", "</div>\n", "<pre>", "</pre>", "\n", "\n\n", "    ",
            "\\",
        ];
        let mut roll = dice(31);
        let (mut shown, mut hidden, mut lost) = (0, 0, 0);
        for _ in 0..20_000 {
            let template: String = (0..2 + roll(14))
                .map(|_| TOKENS[roll(TOKENS.len())])
                .collect();
            let mut page = String::new();
            for (id, part) in template.split('@').enumerate() {
                page += &if id > 0 {
                    format!("w{id}x{part}")
                } else {
                    part.to_string()
                };
            }
            let readings = Readings::of(&page);
            let has = |words: &[String], id: &str| words.iter().any(|word| word.contains(id));
            for id in 1..template.split('@').count() {
                let id = format!("w{id}x");
                let read = has(&readings.plain, &id);
                let before = &page[..page.find(&id).unwrap_or(0)];
                let behind = before.rfind("<!--") > before.rfind("-->");
                if behind {
                    let written = has(&readings.written, &id);
                    assert!(read || !written, "{id}\n{page}");
                    // An HTML block is left out whole where its comments cannot be placed.
                    let html = page.lines().any(|line| {
                        line.trim_start_matches([' ', '\t', '>', '-'])
                            .starts_with('<')
                    });
                    assert!(written || !read || html, "{id}\n{page}");
                    lost += usize::from(read && !written);
                    *(if read { &mut shown } else { &mut hidden }) += 1;
                }
            }
        }
        assert!(shown > 10_000 && hidden > 10_000, "{shown} {hidden}");
        assert!(lost < shown / 15, "{lost} of {shown}");
    }

    /// Markdown without sense, so that no kind of block or marker was forgotten.
    #[test]
    fn whatever_is_quoted_as_it_stands_is_found() {
        #[rustfmt::skip]
        const TOKENS: [&str; 29] = [
            "`<!-- a -->`", "`<!--` ", "`-->` ", "a ", "b ", "c", "`", "```\n", "~~~\n", "> ", ">", "- ", "1. ", "<b>", "</b>",
            "<br>", "<div>\n", "</div>\n", "\n", "\n", "\n\n", "    ", "| ", "\n|---|---|\n",
            "[x](u \"t\") ", "[^1]", "\\", "**", "\n***\n",
        ];
        let mut roll = dice(29);
        let mut checked = 0;
        for _ in 0..10_000 {
            let page: String = (0..2 + roll(16))
                .map(|_| TOKENS[roll(TOKENS.len())])
                .collect();
            for (first, other) in [("> ", "> "), ("- > ", "  > ")] {
                let lines: Vec<String> = page
                    .lines()
                    .map(|line| format!("{other}{line}\n"))
                    .collect();
                let answer = format!("{first}{}", &lines.concat()[other.len()..]);
                for quote in extract_quotes(&answer) {
                    let raw = quote.source.as_deref().map(normalize);
                    assert_eq!(raw, Some(normalize(&page)), "{answer}");
                    let quote = Search::of(quote);
                    // With the note, a mark for it reads differently in Page and quote.
                    let page = format!("{page}\n\n[^1]: note");
                    let stored = Readings::of(&page);
                    let comment = stored.written.iter().any(|word| word == "\u{1}");
                    if quote.words.count() > 0 && !comment {
                        assert!(quote.found_in(&[stored]).is_some(), "{answer}");
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 10_000, "{checked}");
    }
}
