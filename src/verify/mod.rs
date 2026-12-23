//! Check the quotes of an answer against the stored Pages (`citadel verify`).

pub mod text;

use std::cell::LazyCell;
use std::io::Read;

use serde::Serialize;

use self::text::{extract_quotes, is_html_element, normalize, plain_text, Quote};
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
    for Quote { text, source } in extract_quotes(markdown) {
        let words = words_of(&text);
        if words < min_words.max(1) {
            report.summary.skipped += 1;
        } else {
            quotes.push(Search {
                words: Wanted::of(&text),
                // A source that lost words would match too easily.
                source_words: source
                    .filter(|source| words_of(source) >= words)
                    .map(|source| Wanted::of(&source)),
                text,
                active: None,
                inactive: None,
                removed: None,
            });
        }
    }
    if !quotes.is_empty() {
        for_each_stored(config, PAGES_SQL, &scope, |page| {
            let body = Readings::of(&page.body);
            for quote in &mut quotes {
                if quote.found_in(&body) {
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
    // The previous version only matters for a quote that no stored content has.
    if quotes.iter().any(Search::unstored) {
        for_each_stored(config, REVISIONS_SQL, &scope, |revision| {
            let texts = previous_texts(&revision.current, &revision.body);
            let previous: Vec<Readings<'_>> = texts.iter().map(|text| Readings::of(text)).collect();
            for quote in quotes.iter_mut().filter(|q| q.unstored()) {
                if previous.iter().any(|text| quote.found_in(text)) {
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

/// The ids of the named Sources, or of every Source when none is named.
fn source_scope(config: &VaultConfig, names: &[String]) -> Result<Vec<i64>> {
    let known = all_sources(config)?;
    if names.is_empty() {
        return Ok(known.iter().map(|source| source.id).collect());
    }
    names
        .iter()
        .map(|name| {
            known
                .iter()
                .find(|source| source.name == *name)
                .map(|source| source.id)
                .ok_or_else(|| VaultError::NotFound(format!("source '{name}' not found")))
        })
        .collect()
}

// Both read one Source at a time, paging by (status, row id): the order of
// `idx_pages_source_status`, so a batch is an index search that stops at its last row.
// `CROSS JOIN` keeps `pages` outermost.
const PAGES_SQL: &str = "SELECT p.id, s.name, p.uri, p.status, p.last_changed_at, p.content_md, ''
     FROM pages p CROSS JOIN sources s ON s.id = p.source_id
     WHERE p.source_id = ?1 AND (p.status, p.id) > (?2, ?3)
     ORDER BY p.status, p.id";

const REVISIONS_SQL: &str =
    "SELECT p.id, s.name, p.uri, p.status, r.changed_at, r.unified_diff, p.content_md
     FROM pages p
     CROSS JOIN page_revisions r ON r.page_id = p.id
     CROSS JOIN sources s ON s.id = p.source_id
     WHERE p.source_id = ?1 AND (p.status, p.id) > (?2, ?3)
     ORDER BY p.status, p.id";

/// One Page, or its last change, as read from the vault.
struct Stored {
    id: i64,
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
    for &source in scope {
        let mut after = (String::new(), 0);
        loop {
            let batch = read_batch(config, sql, source, &after)?;
            let Some(last) = batch.last() else {
                break;
            };
            after = (last.status.clone(), last.id);
            batch.iter().for_each(&mut on);
        }
    }
    Ok(())
}

/// The rows of `sql` for one Source after `(status, id)`, up to the batch limits.
fn read_batch(
    config: &VaultConfig,
    sql: &str,
    source: i64,
    after: &(String, i64),
) -> Result<Vec<Stored>> {
    read_vault(
        config,
        || Ok(Vec::new()),
        |conn| {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(rusqlite::params![source, after.0, after.1])?;
            let (mut batch, mut bytes) = (Vec::new(), 0);
            while batch.len() < BATCH_PAGES && bytes < BATCH_BYTES {
                let Some(row) = rows.next()? else {
                    break;
                };
                let body: String = row.get(5)?;
                let current: String = row.get(6)?;
                bytes += body.len() + current.len();
                batch.push(Stored {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    uri: row.get(2)?,
                    status: row.get(3)?,
                    changed_at: row.get(4)?,
                    body,
                    current,
                });
            }
            Ok(batch)
        },
    )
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

/// The words of stored Markdown: without its syntax, and as written.
struct Readings<'a> {
    plain: Vec<String>,
    /// Only a quote that its words alone did not find needs this.
    source: LazyCell<Vec<String>, Box<dyn FnOnce() -> Vec<String> + 'a>>,
}

impl<'a> Readings<'a> {
    fn of(markdown: &'a str) -> Self {
        Self {
            plain: words(&plain_text(markdown)),
            source: LazyCell::new(Box::new(move || words(markdown))),
        }
    }
}

/// A quote being looked for.
struct Search {
    text: String,
    /// The quote's words.
    words: Wanted,
    /// The quote's Markdown: syntax that needs the rest of its Page (a footnote mark, a
    /// table row without its header) reads the same only as written.
    source_words: Option<Wanted>,
    active: Option<Found>,
    inactive: Option<Found>,
    removed: Option<Found>,
}

impl Search {
    fn found_in(&self, stored: &Readings<'_>) -> bool {
        self.words.is_in(&stored.plain)
            || self
                .source_words
                .as_ref()
                .is_some_and(|wanted| wanted.is_in(&stored.source))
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

/// What to look for: the quote's parts between ellipses (`...`, `…`, `[...]`, `[…]`), or
/// the whole quote, for a Page that has those dots itself.
struct Wanted {
    parts: Vec<Vec<String>>,
    whole: Vec<String>,
}

impl Wanted {
    fn of(quote: &str) -> Self {
        let parts = quote
            .replace("[...]", "...")
            .replace("[…]", "...")
            .replace('…', "...")
            .split("...")
            .filter_map(trimmed_words)
            .collect();
        Self {
            parts,
            whole: trimmed_words(quote).unwrap_or_default(),
        }
    }

    /// Whether `page` has the parts in order, or the whole.
    fn is_in(&self, page: &[String]) -> bool {
        let mut from = 0;
        let in_order = !self.parts.is_empty()
            && self.parts.iter().all(|part| match find(page, part, from) {
                Some(end) => {
                    from = end;
                    true
                }
                None => false,
            });
        in_order || find(page, &self.whole, 0).is_some()
    }
}

/// The words of `text` less those at its ends that are only punctuation or a free-standing
/// `-`; `None` when nothing is left.
fn trimmed_words(text: &str) -> Option<Vec<String>> {
    let droppable = |word: &String| matches!(word.trim_matches(is_punctuation), "" | "-");
    let words = words(text);
    let first = words.iter().position(|word| !droppable(word))?;
    let last = words.iter().rposition(|word| !droppable(word))?;
    Some(words[first..=last].to_vec())
}

/// How many words the quote holds: those with a letter or a digit.
fn words_of(quote: &str) -> usize {
    Wanted::of(quote)
        .parts
        .iter()
        .flatten()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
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
            | '…'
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
    )
}

/// `word` without the punctuation before it; the point of `.5` belongs to the number.
fn trim_front(word: &str) -> &str {
    let mut chars = word.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let decimal_point = c == '.' && chars.peek().is_some_and(|(_, next)| next.is_ascii_digit());
        if decimal_point || !is_punctuation(c) {
            return &word[at..];
        }
    }
    ""
}

/// Whether `tag`, the inside of a `<…>`, is one element HTML does not have.
fn is_unknown_tag(tag: &str) -> bool {
    let name = tag.strip_prefix('/').unwrap_or(tag);
    let name = name.strip_suffix('/').unwrap_or(name);
    name.starts_with(|c: char| c.is_alphabetic())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.:".contains(c))
        && !is_html_element(name)
}

/// The two forms a word can take at the outer end of a quote: without its punctuation, and
/// also without the non-HTML tags (`<Note>The`, `today.</Note>`) it wears there.
fn outer_forms(word: &str, front: bool, back: bool) -> [&str; 2] {
    let mut trimmed = word;
    if front {
        trimmed = trim_front(trimmed);
    }
    if back {
        trimmed = trimmed.trim_end_matches(is_punctuation);
    }
    let mut bare = trimmed;
    if front {
        while let Some((tag, rest)) = bare.strip_prefix('<').and_then(|w| w.split_once('>')) {
            if !is_unknown_tag(tag) {
                break;
            }
            bare = trim_front(rest);
        }
    }
    if back {
        while let Some((rest, tag)) = bare.strip_suffix('>').and_then(|w| w.rsplit_once('<')) {
            if !(tag.starts_with('/') && is_unknown_tag(tag)) {
                break;
            }
            bare = rest.trim_end_matches(is_punctuation);
        }
    }
    [trimmed, bare]
}

/// Whether two words are the same once their outer ends are loosened.
fn same_at_end(quote: &[&str; 2], page: &str, front: bool, back: bool) -> bool {
    let page = outer_forms(page, front, back);
    quote
        .iter()
        .any(|form| !form.is_empty() && page.contains(form))
}

/// Where the first run of words equal to `quote`, at or after word `from`, ends. Its inner
/// words are equal as they are; only its two outer ends are looser. Linear in the page.
fn find(page: &[String], quote: &[String], from: usize) -> Option<usize> {
    let (first, rest) = quote.split_first()?;
    let Some((last, inner)) = rest.split_last() else {
        let word = outer_forms(first, true, true);
        let at = page
            .get(from..)?
            .iter()
            .position(|candidate| same_at_end(&word, candidate, true, true))?;
        return Some(from + at + 1);
    };
    let (first, last) = (
        outer_forms(first, true, false),
        outer_forms(last, false, true),
    );
    // Whether the quote's ends fit around inner words that start at word `at`.
    let ends_fit = |at: usize| {
        same_at_end(&first, &page[at - 1], true, false)
            && same_at_end(&last, &page[at + inner.len()], false, true)
    };
    // Inner words need one word of the page before them and one after.
    let (start, stop) = (from + 1, page.len().checked_sub(1)?);
    if start + inner.len() > stop {
        return None;
    }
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
        let fits = hunk.complete()
            && hunk.new_start >= taken
            && current
                .get(hunk.new_start..hunk.new_start + hunk.new.len())
                .is_some_and(|lines| lines == hunk.new);
        if fits {
            previous.extend_from_slice(&current[taken..hunk.new_start]);
            previous.extend_from_slice(&hunk.old);
            taken = hunk.new_start + hunk.new.len();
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
    /// The line counts the header promises, old then new.
    lengths: (usize, usize),
    /// Where the hunk starts in the new text, counted from 0.
    new_start: usize,
    old: Vec<&'a str>,
    new: Vec<&'a str>,
    /// The consecutive `-` lines, each run as one text.
    deleted: Vec<String>,
}

impl Hunk<'_> {
    fn complete(&self) -> bool {
        (self.old.len(), self.new.len()) == self.lengths
    }
}

fn hunks(diff: &str) -> Vec<Hunk<'_>> {
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    let mut deleting = false;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("@@ -") {
            let mut ranges = header.split([' ', '+']).filter_map(|range| {
                let (start, length) = range.split_once(',').unwrap_or((range, "1"));
                Some((start.parse::<usize>().ok()?, length.parse::<usize>().ok()?))
            });
            let (Some((_, old)), Some((start, new))) = (ranges.next(), ranges.next()) else {
                continue;
            };
            hunks.push(Hunk {
                lengths: (old, new),
                // An empty range is named by the line before it.
                new_start: if new == 0 {
                    start
                } else {
                    start.saturating_sub(1)
                },
                ..Hunk::default()
            });
            deleting = false;
        } else if let Some(hunk) = hunks.last_mut() {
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
    fn any_unicode_punctuation_at_the_ends_of_a_quote_is_ignored() {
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
        let ids = |after: i64| -> Vec<i64> {
            read_batch(&config, PAGES_SQL, 1, &("active".to_string(), after))
                .expect("batch")
                .iter()
                .map(|stored| stored.id)
                .collect()
        };
        assert_eq!(ids(0), [1, 2]);
        assert_eq!(ids(2), [3]);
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
        // The header promises two new lines; the cap left one.
        let diff = "--- previous\n+++ current\n@@ -1,3 +1,2 @@\n keep one\n\
                    -this was deleted here\n\n... [truncated at 64 KB]";
        let (_dir, config) = revised("keep one\nthe following line stays\n", diff);
        assert_eq!(
            verdicts(
                &config,
                &[
                    "this was deleted here",
                    "this was deleted here the following line stays"
                ]
            ),
            [Verdict::Removed, Verdict::Missing]
        );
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
        // Without context lines the header names the line before the gap.
        let diff = "--- previous\n+++ current\n@@ -2 +1,0 @@\n-the deleted line\n";
        let (_dir, config) = revised("the line above it\nthe line below it\n", diff);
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
            ("Use a Vec<String> for the list.", "Use a Vec for the"),
        ] {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            assert_eq!(one(&config, quote), Verdict::Missing, "{page} / {quote}");
        }
    }

    #[test]
    fn sentence_punctuation_and_unknown_tags_are_ignored_at_the_ends_of_a_quote() {
        for (page, quote) in [
            ("It takes (.5 seconds) to start up.", ".5 seconds) to start"),
            ("It falls to &minus;9 degrees at night.", "falls to -9 degrees"),
            ("<Note>The port is 4317 today.</Note>", "The port is 4317 today."),
            ("Intro <Tip>the port is fixed</Tip>, always.", "the port is fixed"),
            (
                "They said: \u{ab}[{(the port is fixed)}]\u{bb}!?;",
                "the port is fixed",
            ),
            ("\u{300c}the port is fixed\u{300d}\u{3002}", "the port is fixed"),
            ("The vault\u{2014}then the rest.", "vault \u{2013} then the"),
            ("\u{39f}\u{394}\u{39f}\u{3a3} \u{39a}\u{391}\u{399} \u{3a4}\u{395}\u{39b}\u{39f}\u{3a3}", "\u{3bf}\u{3b4}\u{3bf}\u{3c3} \u{3ba}\u{3b1}\u{3b9} \u{3c4}\u{3b5}\u{3bb}\u{3bf}\u{3c2}"),
        ] {
            let (_dir, config) = vault(&[("alpha", "u", "active", page)]);
            let report = verify(&config, &format!("> {quote}"), &[], 3).expect("verify");
            assert_eq!(report.summary.verified, 1, "{page} / {quote}");
        }
    }

    #[test]
    fn a_source_that_lost_words_is_not_compared() {
        // The answer's source is one word, its text four; the Page holds that word in code.
        let (_dir, config) = vault(&[(
            "alpha",
            "u",
            "active",
            "```\none&#32;two&#32;three&#32;four\n```",
        )]);
        let report = check(&config, "\"one&#32;two&#32;three&#32;four\"");
        assert_eq!(report.summary.missing, 1, "{report:?}");
    }

    #[test]
    fn a_scoped_read_searches_the_source_index_without_sorting() {
        let (_dir, config) = vault(&[]);
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        for sql in [PAGES_SQL, REVISIONS_SQL] {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare");
            let mut rows = stmt.raw_query();
            let mut plan = String::new();
            while let Some(row) = rows.next().expect("row") {
                plan.push_str(&row.get::<_, String>(3).expect("detail"));
                plan.push('\n');
            }
            assert!(plan.contains("idx_pages_source_status"), "{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
    }

    /// Every start, word by word: what `find` must agree with.
    fn reference(page: &[String], quote: &[String], from: usize) -> Option<usize> {
        let bare = |word: &str, front: bool, back: bool| {
            let mut word = word.to_string();
            if front {
                word = word.trim_start_matches(['(', '.']).replace("<x>", "");
                word = word.trim_start_matches(['(', '.']).to_string();
            }
            if back {
                word = word.trim_end_matches([')', '.']).replace("</x>", "");
                word = word.trim_end_matches([')', '.']).to_string();
            }
            word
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
        const WORDS: [&str; 8] = ["a", "a", "b", "a.", "(a", "a-", "<x>a", "a</x>"];
        let mut seed = 7u64;
        let mut roll = move |below: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        };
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
}
