//! `citadel impact`: which local files cite documentation Pages that changed, failed or
//! disappeared. Reads the vault and local files only.

mod scan;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use rusqlite::{Connection, params};
use serde::Serialize;
use url::Url;

use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::normalize::DIFF_TRUNCATION_SUFFIX;
use crate::ingest::persist::DIFF_OMITTED;
use crate::ingest::read_vault;

/// What became of a cited Page, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// The Page is Stale.
    Gone,
    /// The Page is an Error page.
    Failing,
    /// An active Page with a change recorded inside the window.
    Changed,
    Current,
}

impl Verdict {
    /// The word both outputs use for this verdict.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gone => "gone",
            Self::Failing => "failing",
            Self::Changed => "changed",
            Self::Current => "current",
        }
    }
}

/// One place that cites a Page.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Citation {
    pub file: String,
    pub line: u32,
}

/// A cited Page that is gone, failing or changed.
#[derive(Debug, Serialize)]
pub struct AffectedPage {
    pub source: String,
    pub uri: String,
    pub verdict: Verdict,
    /// When the change was recorded; with the line counts, `None` unless `changed`.
    pub changed_at: Option<String>,
    /// `None` also when the stored diff was omitted because the safety policy tightened.
    pub lines_added: Option<u64>,
    pub lines_removed: Option<u64>,
    /// The stored diff was cut at its size cap, so the counts may be too low.
    pub diff_truncated: bool,
    pub cited_at: Vec<Citation>,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub files_scanned: usize,
    /// Distinct URLs, as compared with Pages.
    pub urls: usize,
    pub gone: usize,
    pub failing: usize,
    pub changed: usize,
    pub current: usize,
    pub not_in_vault: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// The affected Pages only, by verdict, URI and Source.
    pub pages: Vec<AffectedPage>,
    pub summary: Summary,
    pub warnings: Vec<String>,
}

/// The parts of a URL that decide which Page it cites.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct UrlKey {
    host: String,
    port: Option<u16>,
    path: Vec<u8>,
    query: Option<Vec<u8>>,
}

impl UrlKey {
    /// `None` for anything but an `http(s)` URL with a host. The scheme, the fragment and
    /// userinfo are left out, as are trailing `/`s and index names: all of them, so that
    /// `/a/index/` and `/a/index/index.html` stay one key. Path and query are held as
    /// [`percent_normalized`] bytes.
    fn parse(raw: &str) -> Option<Self> {
        let url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            host: url.host_str()?.to_string(),
            port: url.port(),
            path: without_index(&percent_normalized(url.path(), b"/?#%")).to_vec(),
            query: url
                .query()
                .filter(|q| !q.is_empty())
                .map(|q| percent_normalized(q, b"/?#%&=+")),
        })
    }

    /// This key for the document rather than one of its spellings.
    fn document(&self) -> Self {
        Self {
            path: document_path(&self.path).to_vec(),
            ..self.clone()
        }
    }
}

/// A path or query as the bytes it stands for, so that two spellings compare equal. An
/// escape of a byte in `reserved` stays an escape, with upper-case digits: written out,
/// that character could mean something else. A `%` that starts no escape is marked `%\0`,
/// so that it never equals an escape, whatever the bytes after it decode to.
fn percent_normalized(part: &str, reserved: &[u8]) -> Vec<u8> {
    let bytes = part.as_bytes();
    let digit = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let Some((high, low)) = digit(at).zip(digit(at + 1)) else {
            out.extend(*b"%\0");
            continue;
        };
        let decoded = (high * 16 + low) as u8;
        if reserved.contains(&decoded) {
            out.push(b'%');
            out.extend(bytes[at..at + 2].to_ascii_uppercase());
        } else {
            out.push(decoded);
        }
        at += 2;
    }
    out
}

/// `path` without its trailing `/`s and index names.
fn without_index(path: &[u8]) -> &[u8] {
    let mut path = without_slashes(path);
    while let Some(shorter) = ["/index.html", "/index.htm", "/index"]
        .iter()
        .find_map(|index| path.strip_suffix(index.as_bytes()))
    {
        path = without_slashes(shorter);
    }
    path
}

fn without_slashes(mut path: &[u8]) -> &[u8] {
    while let Some(shorter) = path.strip_suffix(b"/") {
        path = shorter;
    }
    path
}

/// `path` without its trailing `/`s, index names and `.md`, until none is left: a Sync
/// stores a Markdown twin at its HTML page's URL, so every such spelling is one document.
fn document_path(mut path: &[u8]) -> &[u8] {
    loop {
        path = without_index(path);
        let Some(shorter) = path.strip_suffix(b".md") else {
            return path;
        };
        path = shorter;
    }
}

/// One stored Page that a cited URL can match.
struct StoredPage {
    id: i64,
    source: String,
    uri: String,
    /// The path of the URI's [`UrlKey`].
    spelling: Vec<u8>,
    verdict: Verdict,
    changed_at: Option<String>,
}

/// Report on the Pages cited by the files at `root`, counting changes of the last
/// `since_secs` seconds.
pub fn impact(
    config: &VaultConfig,
    root: &Path,
    since_secs: i64,
    excludes: &[String],
) -> Result<Report> {
    if since_secs <= 0 {
        return Err(VaultError::Validation(
            "--since must be longer than zero".into(),
        ));
    }
    let scan = scan::scan(root, excludes)?;
    let mut cited: BTreeMap<UrlKey, BTreeSet<Citation>> = BTreeMap::new();
    for found in scan.urls {
        if let Some(key) = UrlKey::parse(&found.url) {
            cited.entry(key).or_default().insert(Citation {
                file: found.file,
                line: found.line,
            });
        }
    }
    let mut summary = Summary {
        files_scanned: scan.files_scanned,
        urls: cited.len(),
        ..Summary::default()
    };
    let matched = read_vault(
        config,
        || Ok(None),
        |conn| match_pages(conn, &cited, since_secs, &mut summary, || ()).map(Some),
    )?;
    let mut pages = matched.unwrap_or_else(|| {
        summary.not_in_vault = cited.len();
        Vec::new()
    });
    pages.sort_by(|a, b| (a.verdict, &a.uri, &a.source).cmp(&(b.verdict, &b.uri, &b.source)));
    Ok(Report {
        pages,
        summary,
        warnings: scan.warnings,
    })
}

/// Match every cited URL to its Pages, count them by verdict and return the affected ones.
fn match_pages(
    conn: &Connection,
    cited: &BTreeMap<UrlKey, BTreeSet<Citation>>,
    since_secs: i64,
    summary: &mut Summary,
    // Where a test writes to the vault between the two reads.
    after_index: impl FnOnce(),
) -> Result<Vec<AffectedPage>> {
    // One snapshot for both reads: a Sync that commits between them must not pair a
    // change time with another change's diff, or take away the revision of a changed Page.
    let tx = conn.unchecked_transaction()?;
    let index = index_pages(&tx, since_secs)?;
    after_index();
    let mut hits: BTreeMap<i64, (&StoredPage, BTreeSet<Citation>)> = BTreeMap::new();
    for (key, citations) in cited {
        // The document with the cited query, then, for a URL with one, without it.
        let exact = key.document();
        let plain = exact.query.is_some().then(|| UrlKey {
            query: None,
            ..exact.clone()
        });
        let groups: Vec<_> = [Some(exact), plain]
            .into_iter()
            .flatten()
            .filter_map(|document| index.get(&document))
            .collect();
        let Some(matched) = groups.first() else {
            summary.not_in_vault += 1;
            continue;
        };
        for source in matched.keys() {
            let best = groups
                .iter()
                .enumerate()
                .flat_map(|(group, sources)| {
                    let pages = sources.get(source).into_iter().flatten();
                    pages.map(move |page| (group, page))
                })
                .min_by_key(|&(group, page)| rank(page, group, &key.path));
            if let Some((_, page)) = best {
                hits.entry(page.id)
                    .or_insert_with(|| (page, BTreeSet::new()))
                    .1
                    .extend(citations.iter().cloned());
            }
        }
    }

    let mut diff_of = tx.prepare("SELECT unified_diff FROM page_revisions WHERE page_id = ?1")?;
    let mut affected = Vec::new();
    for (page, citations) in hits.into_values() {
        let count = match page.verdict {
            Verdict::Gone => &mut summary.gone,
            Verdict::Failing => &mut summary.failing,
            Verdict::Changed => &mut summary.changed,
            Verdict::Current => &mut summary.current,
        };
        *count += 1;
        if page.verdict == Verdict::Current {
            continue;
        }
        let mut entry = AffectedPage {
            source: page.source.clone(),
            uri: page.uri.clone(),
            verdict: page.verdict,
            changed_at: None,
            lines_added: None,
            lines_removed: None,
            diff_truncated: false,
            cited_at: citations.into_iter().collect(),
        };
        if page.verdict == Verdict::Changed {
            entry.changed_at = page.changed_at.clone();
            let diff: String = diff_of.query_row([page.id], |row| row.get(0))?;
            if diff != DIFF_OMITTED {
                let (added, removed) = count_lines(&diff);
                entry.lines_added = Some(added);
                entry.lines_removed = Some(removed);
                entry.diff_truncated = diff.ends_with(DIFF_TRUNCATION_SUFFIX);
            }
        }
        affected.push(entry);
    }
    Ok(affected)
}

/// The vault's Pages by document, then by Source, each in URI order.
fn index_pages(
    conn: &Connection,
    since_secs: i64,
) -> Result<HashMap<UrlKey, BTreeMap<i64, Vec<StoredPage>>>> {
    // A revision of an empty previous hash is the first content of a Page whose first
    // fetch failed, not a change.
    let mut stmt = conn.prepare(
        "SELECT p.id, p.source_id, s.name, p.uri, p.status, r.changed_at,
                COALESCE(r.previous_hash != '' AND r.changed_at >= strftime(
                    '%Y-%m-%dT%H:%M:%SZ', max(unixepoch('now') - ?1, 0), 'unixepoch'), 0)
         FROM pages p
         JOIN sources s ON s.id = p.source_id
         LEFT JOIN page_revisions r ON r.page_id = p.id
         ORDER BY p.uri",
    )?;
    let mut rows = stmt.query(params![since_secs])?;
    let mut index: HashMap<UrlKey, BTreeMap<i64, Vec<StoredPage>>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let uri: String = row.get(3)?;
        let Some(key) = UrlKey::parse(&uri) else {
            continue;
        };
        let status: String = row.get(4)?;
        let verdict = match status.as_str() {
            "stale" => Verdict::Gone,
            "error" => Verdict::Failing,
            _ if row.get(6)? => Verdict::Changed,
            _ => Verdict::Current,
        };
        let page = StoredPage {
            id: row.get(0)?,
            source: row.get(2)?,
            uri,
            spelling: key.path.clone(),
            verdict,
            changed_at: row.get(5)?,
        };
        let by_source = index.entry(key.document()).or_default();
        by_source.entry(row.get(1)?).or_default().push(page);
    }
    Ok(index)
}

/// Which of one Source's Pages of a document to report: the lowest, then the first. A Sync
/// marks a copy it merged Stale, so any live Page speaks before a Stale one; then one with
/// the cited query (`group` 0); then one at the cited path, compared with trailing `/` and
/// index names left out (so `/p` and `/p/` count as the same, `/p.md` as another); then a
/// Page before a `.md` address; then a changed Page before an unchanged one and an Error
/// page.
fn rank(page: &StoredPage, group: usize, cited: &[u8]) -> (bool, usize, u8, u8) {
    let spelling = if page.spelling == cited {
        0
    } else if !page.spelling.ends_with(b".md") {
        1
    } else {
        2
    };
    let state = match page.verdict {
        Verdict::Changed => 0,
        Verdict::Current => 1,
        // Gone already ranks last on its own.
        Verdict::Failing | Verdict::Gone => 2,
    };
    (page.verdict == Verdict::Gone, group, spelling, state)
}

/// Lines added and removed by a stored unified diff: those inside its hunks, less a line
/// the diff repeats only because the content ends there.
fn count_lines(diff: &str) -> (u64, u64) {
    // Of a cut diff, what is left is read as if it ended there.
    let diff = diff.strip_suffix(DIFF_TRUNCATION_SUFFIX).unwrap_or(diff);
    let mut hunks: Vec<&str> = diff
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .collect();
    // The block of `-` and `+` lines that ends the diff, led by the line before it.
    let block = hunks
        .iter()
        .rposition(|line| !line.starts_with(['+', '-']))
        .unwrap_or(0);
    let last = hunks.split_off(block);
    let marked = |lines: &[&str], mark| lines.iter().filter(|l| l.starts_with(mark)).count() as u64;
    let added = marked(&hunks, '+') + marked(&last, '+');
    let removed = marked(&hunks, '-') + marked(&last, '-');
    // Stored content has no final newline, so lines appended or removed at its end make the
    // diff remove the line that was or becomes last and add it again.
    let texts = |mark| last.iter().filter_map(move |line| line.strip_prefix(mark));
    let again = texts('-')
        .next_back()
        .is_some_and(|old| texts('+').any(|new| new == old))
        || texts('+')
            .next_back()
            .is_some_and(|new| texts('-').any(|old| old == new));
    let again = u64::from(again);
    (added - again, removed - again)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    const RECENT: &str = "-1 day";
    const OLD: &str = "-60 days";
    const MONTH: i64 = 30 * 86_400;

    struct Fixture {
        vault: TempDir,
        repo: TempDir,
        config: VaultConfig,
        conn: Connection,
    }

    impl Fixture {
        fn new() -> Self {
            let vault = tempfile::tempdir().expect("vault");
            let repo = tempfile::tempdir().expect("repo");
            let config = VaultConfig::new(vault.path());
            let conn = crate::db::open_rw_db(&config.db_path()).expect("db");
            for (id, name) in [(1, "alpha"), (2, "beta")] {
                conn.execute(
                    "INSERT INTO sources (id, name, kind, origin) VALUES (?1, ?2, 'web', ?2)",
                    params![id, name],
                )
                .expect("source");
            }
            Self {
                vault,
                repo,
                config,
                conn,
            }
        }

        fn page(&self, source_id: i64, uri: &str, status: &str) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO pages (source_id, uri, content_md, content_hash, status)
                     VALUES (?1, ?2, 'body', 'h', ?3)",
                    params![source_id, uri, status],
                )
                .expect("page");
            self.conn.last_insert_rowid()
        }

        fn change(&self, page_id: i64, previous_hash: &str, diff: &str, age: &str) {
            self.conn
                .execute(
                    "INSERT INTO page_revisions
                         (page_id, previous_hash, new_hash, unified_diff, changed_at)
                     VALUES (?1, ?2, 'n', ?3, strftime('%Y-%m-%dT%H:%M:%SZ', 'now', ?4))",
                    params![page_id, previous_hash, diff, age],
                )
                .expect("revision");
        }

        fn cite(&self, file: &str, content: &str) {
            fs::write(self.repo.path().join(file), content).expect("write");
        }

        fn run(&self) -> Report {
            impact(&self.config, self.repo.path(), MONTH, &[]).expect("impact")
        }
    }

    fn found(report: &Report) -> Vec<(Verdict, &str, &str)> {
        report
            .pages
            .iter()
            .map(|p| (p.verdict, p.uri.as_str(), p.source.as_str()))
            .collect()
    }

    fn lines(citations: &[Citation]) -> Vec<u32> {
        citations.iter().map(|c| c.line).collect()
    }

    #[test]
    fn urls_match_pages_whatever_their_scheme_slash_index_or_fragment() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/guide", "stale");
        f.page(1, "https://ex.com/", "stale");
        f.cite(
            "a.md",
            "http://EX.com/guide\nhttps://ex.com:443/guide/#intro\n\
             https://ex.com/guide/index.html https://ex.com/guide/index.htm\n\
             https://ex.com/guide/index\nhttps://ex.com/index.html\n\
             https://ex.com:8443/guide https://ex.com/guides https://ex.com/Guide",
        );
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/", "alpha"),
                (Verdict::Gone, "https://ex.com/guide", "alpha"),
            ]
        );
        assert_eq!(lines(&report.pages[1].cited_at), [1, 2, 3, 4]);
        assert_eq!(report.summary.gone, 2);
        assert_eq!(report.summary.not_in_vault, 3);
        assert_eq!(report.summary.urls, 5);
    }

    #[test]
    fn a_query_matches_its_own_page_before_the_page_without_one() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "stale");
        f.page(1, "https://ex.com/a?v=2", "error");
        f.page(1, "https://ex.com/b?v=2", "stale");
        f.cite(
            "a.md",
            "https://ex.com/a?v=2\nhttps://ex.com/a?v=3\nhttps://ex.com/b",
        );
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/a", "alpha"),
                (Verdict::Failing, "https://ex.com/a?v=2", "alpha"),
            ]
        );
        assert_eq!(lines(&report.pages[0].cited_at), [2]);
        assert_eq!(report.summary.not_in_vault, 1);
    }

    #[test]
    fn a_page_with_the_query_in_any_source_beats_the_page_without_it() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a?v=2", "stale");
        f.page(2, "https://ex.com/a", "stale");
        f.cite("a.md", "https://ex.com/a?v=2");
        assert_eq!(
            found(&f.run()),
            [(Verdict::Gone, "https://ex.com/a?v=2", "alpha")]
        );
    }

    #[test]
    fn a_page_in_two_sources_counts_once_for_each() {
        let f = Fixture::new();
        f.page(2, "https://ex.com/a", "stale");
        f.page(1, "https://ex.com/a", "stale");
        f.cite("a.md", "https://ex.com/a https://ex.com/a/\n");
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/a", "alpha"),
                (Verdict::Gone, "https://ex.com/a", "beta"),
            ]
        );
        assert_eq!(lines(&report.pages[0].cited_at), [1]);
    }

    #[test]
    fn an_active_copy_speaks_for_a_stale_alias_of_the_same_source() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "active");
        f.page(1, "https://ex.com/a/", "stale");
        f.cite("a.md", "https://ex.com/a/");
        let report = f.run();
        assert!(report.pages.is_empty(), "{:?}", report.pages);
        assert_eq!(report.summary.current, 1);
    }

    #[test]
    fn a_stale_copy_is_judged_by_the_live_page_of_the_same_document() {
        // The URL cited, the Stale Page it matches, and the live Page of that document.
        for (cited, stale, live) in [
            ("/guide?version=2", "/guide?version=2", "/guide"),
            ("/guide.md", "/guide.md", "/guide"),
            ("/guide", "/guide", "/guide.md"),
            ("/docs/index.md", "/docs/index.md", "/docs"),
            ("/docs/", "/docs/", "/docs/index.md"),
            ("/index.md", "/index.md", "/"),
            ("/", "/", "/index.md"),
            ("/a.html.md", "/a.html.md", "/a.html"),
            ("/b/index.html.md", "/b/index.html.md", "/b"),
            ("/guide.md?v=2", "/guide.md?v=2", "/guide"),
            // Matched through the query fallback first, then to the twin.
            ("/guide?v=3", "/guide", "/guide.md"),
        ] {
            for (status, verdict) in [("active", Verdict::Current), ("error", Verdict::Failing)] {
                let f = Fixture::new();
                f.page(1, &format!("https://ex.com{stale}"), "stale");
                f.page(1, &format!("https://ex.com{live}"), status);
                f.cite("a.md", &format!("https://ex.com{cited}"));
                let s = f.run().summary;
                assert_eq!(
                    (s.gone, s.current, s.failing),
                    (
                        0,
                        usize::from(verdict == Verdict::Current),
                        usize::from(verdict == Verdict::Failing)
                    ),
                    "{cited} {status}"
                );
            }
        }
    }

    #[test]
    fn a_live_partner_is_reported_as_itself_and_counted_once() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/guide.md", "stale");
        let live = f.page(1, "https://ex.com/guide", "active");
        f.change(live, "p", "@@ -1 +1 @@\n+x\n", RECENT);
        f.cite("a.md", "https://ex.com/guide.md\nhttps://ex.com/guide");
        let report = f.run();
        assert_eq!(
            found(&report),
            [(Verdict::Changed, "https://ex.com/guide", "alpha")]
        );
        assert_eq!(lines(&report.pages[0].cited_at), [1, 2]);
        assert_eq!(report.summary.changed, 1);
    }

    #[test]
    fn a_stale_page_without_a_live_partner_stays_gone() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a?v=2", "stale");
        f.page(1, "https://ex.com/a", "stale");
        f.page(1, "https://ex.com/a.md", "stale");
        // Live, but another document, or the same one in another Source.
        f.page(1, "https://ex.com/a?v=3", "active");
        f.page(1, "https://ex.com/a.markdown", "active");
        f.page(2, "https://ex.com/b", "active");
        f.page(1, "https://ex.com/b.md", "stale");
        f.cite("a.md", "https://ex.com/a?v=2 https://ex.com/b.md");
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/a?v=2", "alpha"),
                (Verdict::Gone, "https://ex.com/b.md", "alpha"),
            ]
        );
    }

    #[test]
    fn a_url_with_no_page_of_its_own_finds_the_twin_or_the_page() {
        // The URL cited and the only Page stored.
        for (cited, stored) in [
            ("/guide.md", "/guide"),
            ("/docs/index.md", "/docs"),
            ("/index.md", "/"),
            ("/a.html.md", "/a.html"),
            ("/guide.md?v=1", "/guide"),
            ("/guide", "/guide.md"),
            ("/docs/", "/docs/index.md"),
            ("/", "/index.md"),
            ("/guide?v=1", "/guide.md"),
        ] {
            let f = Fixture::new();
            f.page(1, &format!("https://ex.com{stored}"), "stale");
            f.cite("a.md", &format!("https://ex.com{cited}"));
            let report = f.run();
            assert_eq!(report.summary.not_in_vault, 0, "{cited}");
            assert_eq!(report.summary.gone, 1, "{cited}");
        }
    }

    /// `base` with every run of up to three of the endings that do not change the document.
    fn spellings(base: &str) -> Vec<String> {
        let endings = ["/", "/index", "/index.html", "/index.htm", ".md"];
        let mut all = vec![base.to_string()];
        let mut last = all.clone();
        for _ in 0..3 {
            last = last
                .iter()
                .flat_map(|path| endings.map(|ending| format!("{path}{ending}")))
                .collect();
            all.extend(last.clone());
        }
        all
    }

    #[test]
    fn every_spelling_of_a_document_finds_every_other() {
        for base in ["/", "/c", "/docs/c"] {
            let all = spellings(base);
            let cited: String = all
                .iter()
                .map(|path| format!("https://ex.com{path}\n"))
                .collect();
            for stored in &all {
                let f = Fixture::new();
                f.page(1, &format!("https://ex.com{stored}"), "stale");
                f.cite("a.md", &cited);
                let report = f.run();
                assert_eq!(report.summary.not_in_vault, 0, "stored {stored}");
                assert_eq!(report.summary.gone, 1, "stored {stored}");
                assert_eq!(report.pages[0].cited_at.len(), all.len(), "{stored}");
            }
        }
        // The bases stay documents of their own.
        let f = Fixture::new();
        f.page(1, "https://ex.com/c", "stale");
        f.cite(
            "a.md",
            "https://ex.com/ https://ex.com/docs/c https://ex.com/cmd",
        );
        assert_eq!(f.run().summary.not_in_vault, 3);
    }

    #[test]
    fn a_url_is_looked_up_at_the_first_address_that_has_a_page() {
        // The URL cited, the Pages stored, and the one that answers.
        for (cited, stored, answers) in [
            ("/a?v=1", ["/a?v=1", "/a"], "/a?v=1"),
            ("/a?v=1", ["/a.md", "/a"], "/a"),
            ("/a.md", ["/a", "/a.md"], "/a.md"),
            ("/a", ["/a/index.md", "/a.md"], "/a.md"),
            // Between Markdown addresses, neither the cited one: the lowest URI.
            (
                "/a",
                ["/a/index.md", "/a/index.html.md"],
                "/a/index.html.md",
            ),
            // The page before a Markdown address, though its URI sorts after it.
            ("/a/index.md", ["/a.md", "/a/index.html"], "/a/index.html"),
            // The cited query before the cited spelling.
            ("/a.md?v=1", ["/a.md", "/a?v=1"], "/a?v=1"),
            // The cited spelling before the page.
            ("/a/index.md", ["/a", "/a/index.md"], "/a/index.md"),
            // Without its query before the page of a Markdown address.
            ("/a.md?v=1", ["/a", "/a.md"], "/a.md"),
            // The page before its other Markdown forms.
            ("/a.md", ["/a/index.md", "/a"], "/a"),
        ] {
            let f = Fixture::new();
            for path in stored {
                f.page(1, &format!("https://ex.com{path}"), "error");
            }
            f.cite("a.md", &format!("https://ex.com{cited}"));
            let report = f.run();
            let uri = format!("https://ex.com{answers}");
            assert_eq!(
                found(&report),
                [(Verdict::Failing, uri.as_str(), "alpha")],
                "{cited} {stored:?}"
            );
        }
    }

    #[test]
    fn the_cited_spelling_speaks_before_the_state_of_another() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "error");
        f.page(1, "https://ex.com/a.md", "active");
        f.cite("a.md", "https://ex.com/a");
        assert_eq!(
            found(&f.run()),
            [(Verdict::Failing, "https://ex.com/a", "alpha")]
        );
    }

    #[test]
    fn trailing_slashes_and_index_names_do_not_make_another_spelling() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/p", "error");
        f.page(1, "https://ex.com/p/", "active");
        f.cite("a.md", "https://ex.com/p");
        let s = f.run().summary;
        assert_eq!((s.current, s.failing), (1, 0));
    }

    #[test]
    fn the_page_speaks_before_a_markdown_address_of_a_better_state() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/p", "error");
        f.page(1, "https://ex.com/p.md", "active");
        f.cite("a.md", "https://ex.com/p/index.md");
        assert_eq!(
            found(&f.run()),
            [(Verdict::Failing, "https://ex.com/p", "alpha")]
        );
    }

    #[test]
    fn each_spelling_reports_its_own_page_and_counts_as_a_url() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/p", "error");
        f.page(1, "https://ex.com/p.md", "error");
        f.cite(
            "a.md",
            "https://ex.com/p https://ex.com/p/ https://ex.com/p.md",
        );
        let report = f.run();
        assert_eq!(report.summary.urls, 2);
        assert_eq!(
            found(&report),
            [
                (Verdict::Failing, "https://ex.com/p", "alpha"),
                (Verdict::Failing, "https://ex.com/p.md", "alpha"),
            ]
        );
    }

    #[test]
    fn a_url_that_does_not_parse_is_counted_nowhere() {
        let f = Fixture::new();
        f.cite("a.md", "https:// http://[bad https://ex.com:x/");
        let s = f.run().summary;
        assert_eq!((s.urls, s.not_in_vault), (0, 0));
    }

    #[test]
    fn verdicts_follow_status_then_the_window() {
        let f = Fixture::new();
        let gone = f.page(1, "https://ex.com/gone", "stale");
        f.change(gone, "p", "", RECENT);
        f.page(1, "https://ex.com/failing", "error");
        let changed = f.page(1, "https://ex.com/changed", "active");
        f.change(changed, "p", "@@ -1 +1,2 @@\n-a\n+b\n+c\n", RECENT);
        let old = f.page(1, "https://ex.com/old", "active");
        f.change(old, "p", "@@ -1 +1 @@\n-a\n+b\n", OLD);
        f.page(1, "https://ex.com/new", "active");
        let first_content = f.page(1, "https://ex.com/first", "active");
        f.change(first_content, "", "@@ -0,0 +1 @@\n+a\n", RECENT);
        f.cite(
            "a.md",
            "https://ex.com/new https://ex.com/old https://ex.com/first\n\
             https://ex.com/changed https://ex.com/failing https://ex.com/gone",
        );
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/gone", "alpha"),
                (Verdict::Failing, "https://ex.com/failing", "alpha"),
                (Verdict::Changed, "https://ex.com/changed", "alpha"),
            ]
        );
        let s = &report.summary;
        assert_eq!((s.gone, s.failing, s.changed, s.current), (1, 1, 1, 3));
        assert!(report.pages[0].changed_at.is_none());
        assert_eq!(report.pages[0].lines_added, None);
        let changed = &report.pages[2];
        assert!(changed.changed_at.is_some());
        assert_eq!(
            (changed.lines_added, changed.lines_removed),
            (Some(2), Some(1))
        );
        assert!(!changed.diff_truncated);

        // A longer window takes the old change in.
        let wide = impact(&f.config, f.repo.path(), 90 * 86_400, &[]).expect("impact");
        assert_eq!(wide.summary.changed, 2);
        // A window reaching before 1970 takes every change in.
        let all = impact(&f.config, f.repo.path(), i64::MAX, &[]).expect("impact");
        assert_eq!(all.summary.changed, 2);
    }

    #[test]
    fn counts_hunk_lines_only_and_marks_cut_or_omitted_diffs() {
        let f = Fixture::new();
        let cut = f.page(1, "https://ex.com/a", "active");
        let diff = format!(
            "--- previous\n+++ current\n@@ -1 +1 @@\n+++ x\n--- y\n z{DIFF_TRUNCATION_SUFFIX}"
        );
        f.change(cut, "p", &diff, RECENT);
        let omitted = f.page(1, "https://ex.com/b", "active");
        f.change(omitted, "p", DIFF_OMITTED, RECENT);
        f.cite("a.md", "https://ex.com/a https://ex.com/b");
        let report = f.run();
        let cut = &report.pages[0];
        assert_eq!((cut.lines_added, cut.lines_removed), (Some(1), Some(1)));
        assert!(cut.diff_truncated);
        let omitted = &report.pages[1];
        assert_eq!((omitted.lines_added, omitted.lines_removed), (None, None));
        assert!(omitted.changed_at.is_some());
    }

    #[test]
    fn a_commit_between_the_reads_changes_nothing_in_the_run() {
        let f = Fixture::new();
        let page = f.page(1, "https://ex.com/a", "active");
        f.change(page, "p", "@@ -1 +1 @@\n+x\n", RECENT);
        let key = UrlKey::parse("https://ex.com/a").expect("key");
        let cited = BTreeMap::from([(key, BTreeSet::new())]);
        let reader = Connection::open(f.config.db_path()).expect("reader");
        let mut summary = Summary::default();
        let pages = match_pages(&reader, &cited, MONTH, &mut summary, || {
            f.conn
                .execute("DELETE FROM page_revisions", [])
                .expect("write");
        })
        .expect("match");
        assert_eq!(pages[0].lines_added, Some(1));
    }

    #[test]
    fn index_names_and_trailing_slashes_are_all_left_out_of_a_url() {
        let key = |url: &str| UrlKey::parse(url).expect(url);
        let docs = key("https://ex.com/docs");
        for url in [
            "https://ex.com/docs/index",
            "https://ex.com/docs/index/",
            "https://ex.com/docs/index.htm/",
            "https://ex.com/docs/index/index.html",
            "https://ex.com/docs//index.html",
        ] {
            assert_eq!(key(url), docs, "{url}");
        }
        assert_eq!(key("http://user:secret@ex.com/docs"), docs);
        assert_ne!(key("https://ex.com/docs/myindex"), docs);
        assert_eq!(UrlKey::parse("ftp://ex.com/docs"), None);
    }

    #[test]
    fn percent_escapes_are_compared_by_the_byte_they_stand_for() {
        let key = |tail: &str| UrlKey::parse(&format!("https://ex.com/{tail}")).expect(tail);
        for (a, b) in [
            ("it's", "it%27s"),
            ("a|b", "a%7Cb"),
            ("a~b", "a%7Eb"),
            ("é", "%c3%a9"),
            ("a&b=c+d", "a%26b%3Dc%2Bd"),
            ("a%2fb%3f%23%25", "a%2Fb%3F%23%25"),
            ("p?q=a|b", "p?q=a%7Cb"),
            ("p?%71=%2f%26%3d%2b", "p?q=%2F%26%3D%2B"),
            ("%69ndex.html", ""),
            ("a%zz%4", "%61%zz%4"),
            ("a//", "a"),
        ] {
            assert_eq!(key(a), key(b), "{a} {b}");
        }
        for (a, b) in [
            ("a%2Fb", "a/b"),
            ("a%3Fb", "a?b"),
            ("a%23b", "a"),
            ("a%2541", "a%41"),
            // A decoded `%` would spell the escape that follows it.
            ("a%252F", "a%2F"),
            ("p?q=%252F", "p?q=%2F"),
            ("a%25%00", "a%"),
            ("p?q=%2F", "p?q=/"),
            ("p?q=a?b", "p?q=a%3Fb"),
            ("p?q=a%26b", "p?q=a&b"),
            ("p?q=a%3Db", "p?q=a=b"),
            ("p?q=a%2Bb", "p?q=a+b"),
            ("p?q=%23", "p?q="),
            ("p?q=%2541", "p?q=%41"),
            // A `%` that starts no escape stays apart from an escaped one, also when
            // decoding what follows it would spell an escape.
            ("a%", "a%25"),
            ("%%32%35", "%25"),
            // Bytes that are not UTF-8 stay the bytes they are.
            ("%ff", "%fe"),
            ("%ff", "%EF%BF%BD"),
        ] {
            assert_ne!(key(a), key(b), "{a} {b}");
        }
    }

    #[test]
    fn a_character_that_ends_a_url_matches_when_percent_encoded() {
        // A URL parser reads a raw `\` in a path as `/`, so a stored path holds it encoded.
        for ch in scan::NOT_IN_URLS.chars().chain([' ', '\u{a0}']) {
            let mut utf8 = [0; 4];
            let encoded: String = ch
                .encode_utf8(&mut utf8)
                .bytes()
                .map(|byte| format!("%{byte:02X}"))
                .collect();
            let key = |url: String| UrlKey::parse(&url).expect("url");
            if ch != '\\' {
                assert_eq!(
                    key(format!("https://ex.com/a{ch}b")),
                    key(format!("https://ex.com/a{encoded}b")),
                    "path {ch:?}"
                );
            }
            assert_eq!(
                key(format!("https://ex.com/p?q=a{ch}b")),
                key(format!("https://ex.com/p?q=a{encoded}b")),
                "query {ch:?}"
            );
        }
    }

    #[test]
    fn a_page_with_a_literal_quote_is_cited_percent_encoded() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/it's", "stale");
        f.cite("a.md", "https://ex.com/it%27s");
        assert_eq!(f.run().summary.gone, 1);
    }

    #[test]
    fn an_empty_query_is_no_query() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a?", "stale");
        f.cite("a.md", "https://ex.com/a?#x\nhttps://ex.com/a");
        let report = f.run();
        assert_eq!(report.summary.urls, 1);
        assert_eq!(report.summary.gone, 1);
    }

    #[test]
    fn one_page_cited_by_two_urls_merges_their_places() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "stale");
        f.cite(
            "a.md",
            "https://ex.com/a?v=1\nhttps://ex.com/a\nhttps://ex.com/a?v=2",
        );
        let report = f.run();
        assert_eq!(report.summary.gone, 1);
        assert_eq!(lines(&report.pages[0].cited_at), [1, 2, 3]);
    }

    #[test]
    fn copies_within_a_source_are_spoken_for_in_a_fixed_order() {
        // Each pair: the copy that wins, then the one it beats; tried under both URIs.
        let order = [
            (Verdict::Changed, Verdict::Current),
            (Verdict::Current, Verdict::Failing),
            (Verdict::Failing, Verdict::Gone),
        ];
        for (winner, loser) in order {
            for uris in [["/p", "/p/"], ["/p/", "/p"]] {
                let f = Fixture::new();
                for (path, verdict) in uris.iter().zip([winner, loser]) {
                    let status = match verdict {
                        Verdict::Gone => "stale",
                        Verdict::Failing => "error",
                        _ => "active",
                    };
                    let page = f.page(1, &format!("https://ex.com{path}"), status);
                    if verdict == Verdict::Changed {
                        f.change(page, "p", "", RECENT);
                    }
                }
                f.cite("a.md", "https://ex.com/p");
                let s = f.run().summary;
                let counted = [
                    (Verdict::Gone, s.gone),
                    (Verdict::Failing, s.failing),
                    (Verdict::Changed, s.changed),
                    (Verdict::Current, s.current),
                ];
                for (verdict, count) in counted {
                    assert_eq!(count, usize::from(verdict == winner), "{winner:?} {uris:?}");
                }
            }
        }
    }

    #[test]
    fn an_error_page_with_a_recent_change_is_failing() {
        let f = Fixture::new();
        let page = f.page(1, "https://ex.com/a", "error");
        f.change(page, "p", "", RECENT);
        f.cite("a.md", "https://ex.com/a");
        let report = f.run();
        assert_eq!(report.summary.failing, 1);
        // Change time and line counts belong to `changed` alone.
        let page = &report.pages[0];
        assert!(page.changed_at.is_none());
        assert_eq!((page.lines_added, page.lines_removed), (None, None));
    }

    #[test]
    fn a_change_at_the_cutoff_is_inside_the_window() {
        let f = Fixture::new();
        let page = f.page(1, "https://ex.com/a", "active");
        f.change(page, "p", "", RECENT);
        f.conn
            .execute(
                "UPDATE page_revisions SET changed_at = '1970-01-01T00:00:00Z'",
                [],
            )
            .expect("epoch");
        f.cite("a.md", "https://ex.com/a");
        let report = impact(&f.config, f.repo.path(), i64::MAX, &[]).expect("impact");
        assert_eq!(report.summary.changed, 1);
    }

    #[test]
    fn pages_of_one_verdict_are_ordered_by_uri_then_source() {
        let f = Fixture::new();
        // The later Source holds the earlier URI, and both hold `/m`.
        for (source, path) in [(1, "/z"), (1, "/m"), (2, "/m"), (2, "/a")] {
            f.page(source, &format!("https://ex.com{path}"), "stale");
        }
        f.cite("a.md", "https://ex.com/z https://ex.com/m https://ex.com/a");
        let report = f.run();
        assert_eq!(
            found(&report),
            [
                (Verdict::Gone, "https://ex.com/a", "beta"),
                (Verdict::Gone, "https://ex.com/m", "alpha"),
                (Verdict::Gone, "https://ex.com/m", "beta"),
                (Verdict::Gone, "https://ex.com/z", "alpha"),
            ]
        );
    }

    #[test]
    fn a_verdict_is_spelled_the_same_in_both_outputs() {
        for verdict in [
            Verdict::Gone,
            Verdict::Failing,
            Verdict::Changed,
            Verdict::Current,
        ] {
            let json = serde_json::to_value(verdict).expect("json");
            assert_eq!(json, verdict.as_str());
        }
    }

    #[test]
    fn places_are_ordered_by_file_then_line() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "stale");
        f.cite("a.md", "\n\nhttps://ex.com/a");
        f.cite("b.md", "https://ex.com/a");
        let report = f.run();
        assert_eq!(lines(&report.pages[0].cited_at), [3, 1]);
    }

    #[test]
    fn a_page_on_another_host_is_another_page() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "stale");
        f.cite("a.md", "https://other.com/a");
        assert_eq!(f.run().summary.not_in_vault, 1);
    }

    #[test]
    fn a_report_carries_the_warnings_of_the_scan() {
        let f = Fixture::new();
        f.cite("a.bin", "\0");
        let file = f.repo.path().join("a.bin");
        let report = impact(&f.config, &file, MONTH, &[]).expect("impact");
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    }

    #[test]
    fn a_stale_copy_takes_the_first_live_address() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a?v=1", "stale");
        f.page(1, "https://ex.com/a", "active");
        f.page(1, "https://ex.com/a.md", "error");
        f.cite("a.md", "https://ex.com/a?v=1");
        assert_eq!(f.run().summary.current, 1);
    }

    #[test]
    fn equal_copies_are_reported_at_the_lowest_uri() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/p/", "stale");
        f.page(1, "https://ex.com/p", "stale");
        f.page(1, "https://ex.com/p/index", "stale");
        f.cite("a.md", "https://ex.com/p");
        assert_eq!(
            found(&f.run()),
            [(Verdict::Gone, "https://ex.com/p", "alpha")]
        );
    }

    #[test]
    fn a_diff_that_only_mentions_truncation_is_whole() {
        let f = Fixture::new();
        let page = f.page(1, "https://ex.com/a", "active");
        f.change(page, "p", "@@ -1 +1 @@\n+the log is truncated", RECENT);
        f.cite("a.md", "https://ex.com/a");
        assert!(!f.run().pages[0].diff_truncated);
    }

    #[test]
    fn local_pages_are_passed_over_not_read_as_the_end() {
        let f = Fixture::new();
        // A relative path sorts before every URL.
        f.page(1, "a.md", "active");
        f.page(1, "https://ex.com/a", "stale");
        f.cite("a.md", "https://ex.com/a");
        assert_eq!(f.run().summary.gone, 1);
    }

    #[test]
    fn a_line_repeated_only_to_end_the_content_is_not_a_change() {
        use crate::ingest::normalize::unified_diff;
        // Old content, new content, lines added and removed. Stored content has no final
        // newline.
        for (old, new, counts) in [
            ("a\nlast", "a\nlast\nmore", (1, 0)),
            ("a\nlast\nmore", "a\nlast", (0, 1)),
            ("a\nx", "a\ny", (1, 1)),
            ("a\nb\nlast", "a\nc\nlast\nmore", (2, 1)),
            ("a\nx", "a\nx\nx", (1, 0)),
            // A moved line is one removed and one added, at the end too.
            ("m\na\nb\nc\nd\ne", "a\nm\nb\nc\nd\ne", (1, 1)),
            ("a\nb", "b\na", (1, 1)),
        ] {
            let diff = unified_diff(old, new);
            assert_eq!(count_lines(&diff), counts, "{old:?} {new:?}: {diff}");
        }
        // Equal lines away from the end of the diff are two changes.
        assert_eq!(count_lines("@@ -1 +1 @@\n-m\n+z\n+m\n c\n"), (2, 1));
    }

    #[test]
    fn a_cut_diff_does_not_count_the_repeated_line() {
        use crate::ingest::normalize::unified_diff;
        let appended: String = (0..20_000).map(|i| format!("\nline {i}")).collect();
        let diff = unified_diff("a\nlast", &format!("a\nlast{appended}"));
        assert!(diff.ends_with(DIFF_TRUNCATION_SUFFIX));
        let (added, removed) = count_lines(&diff);
        assert!(added > 1000 && removed == 0, "{added} {removed}");
    }

    #[test]
    fn a_window_of_zero_is_refused() {
        let f = Fixture::new();
        let err = impact(&f.config, f.repo.path(), 0, &[]).expect_err("zero");
        assert!(matches!(err, VaultError::Validation(_)), "{err}");
    }

    #[test]
    fn a_run_leaves_the_vault_as_it_was() {
        let f = Fixture::new();
        f.page(1, "https://ex.com/a", "stale");
        f.cite("a.md", "https://ex.com/a");
        let db = f.config.db_path();
        let wal = f.vault.path().join("vault.db-wal");
        let before = (fs::read(&db).expect("db"), fs::read(&wal).expect("wal"));
        f.run();
        assert_eq!(
            before,
            (fs::read(&db).expect("db"), fs::read(&wal).expect("wal"))
        );
    }

    #[test]
    fn a_missing_vault_is_not_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path().join("vault"));
        fs::write(dir.path().join("a.md"), "https://ex.com/a").expect("write");
        let report = impact(&config, dir.path(), MONTH, &[]).expect("impact");
        assert_eq!(report.summary.not_in_vault, 1);
        assert!(report.pages.is_empty());
        assert!(!config.data_dir.exists());
    }
}
