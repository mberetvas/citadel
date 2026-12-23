//! `citadel changes`: rank the recorded Page changes by whether they are likely to break
//! something. Read-only: it reads the last diff and the current content from the vault.

mod signals;

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::config::VaultConfig;
use crate::error::{Result, VaultError};
use crate::ingest::{find_source_by_name, read_vault};
use signals::analyze;

pub use signals::{DiffState, Signal, SignalKind};

/// Revisions covered by one timed vault read.
const BATCH: usize = 100;

/// Which changes to report.
#[derive(Debug, Clone)]
pub struct ChangesQuery {
    /// Source names; empty means every Source.
    pub sources: Vec<String>,
    /// Keep changes recorded in the last this many seconds; every change when `None`.
    pub since_secs: Option<i64>,
    /// Keep only the `likely_breaking` changes.
    pub breaking: bool,
    /// At most this many changes, applied after ranking.
    pub limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rank {
    LikelyBreaking,
    Routine,
}

/// One Page's last recorded change.
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub source: String,
    pub uri: String,
    pub title: String,
    pub page_status: String,
    pub changed_at: String,
    pub rank: Rank,
    /// Lines the recorded diff adds and removes: of its stored part alone when it is cut,
    /// `None` when it was omitted or does not fit the content.
    pub lines_added: Option<usize>,
    pub lines_removed: Option<usize>,
    pub diff: DiffState,
    pub signals: Vec<Signal>,
}

/// Counts over every Page in the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub likely_breaking: usize,
    pub routine: usize,
    /// Pages whose diff is not `complete`, so signals may be missed.
    pub incomplete: usize,
    /// Changes the limit left out.
    pub omitted: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub changes: Vec<Change>,
    pub summary: Summary,
}

/// The ranked changes of the vault. Reads only; a missing vault has none.
pub fn report(config: &VaultConfig, query: &ChangesQuery) -> Result<Report> {
    if query.since_secs.is_some_and(|secs| secs <= 0) {
        return Err(VaultError::Validation("--since must be above 0".into()));
    }
    for name in &query.sources {
        find_source_by_name(config, name)?;
    }
    let names = (!query.sources.is_empty())
        .then(|| serde_json::Value::from(query.sources.clone()).to_string());
    let since = query
        .since_secs
        .map(|secs| now_epoch().saturating_sub(secs));

    let mut report = Report::default();
    let mut after = 0;
    while let Some((batch, upto)) = read_vault(
        config,
        || Ok(None),
        |conn| {
            #[cfg(test)]
            let _read = TimedRead::start();
            load_batch(conn, after, since, names.as_deref(), BATCH)
        },
    )? {
        after = upto;
        for row in batch {
            let change = judge(row);
            report.summary.incomplete += usize::from(change.diff != DiffState::Complete);
            match change.rank {
                Rank::LikelyBreaking => report.summary.likely_breaking += 1,
                Rank::Routine => report.summary.routine += 1,
            }
            if !query.breaking || change.rank == Rank::LikelyBreaking {
                report.changes.push(change);
            }
        }
        // Cut after every batch, so memory follows the limit and not the vault.
        report.summary.omitted += rank_and_cut(&mut report.changes, query.limit);
    }
    Ok(report)
}

#[cfg(test)]
thread_local! {
    /// The most changes a report has held at once on this thread.
    static LARGEST_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Timed reads started, and whether one is running.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static READING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks a timed read as running for as long as it lives.
#[cfg(test)]
struct TimedRead;

#[cfg(test)]
impl TimedRead {
    fn start() -> Self {
        READS.set(READS.get() + 1);
        READING.set(true);
        Self
    }
}

#[cfg(test)]
impl Drop for TimedRead {
    fn drop(&mut self) {
        READING.set(false);
    }
}

/// Sort by rank and drop what is past `limit`; returns how many were dropped.
fn rank_and_cut(changes: &mut Vec<Change>, limit: usize) -> usize {
    #[cfg(test)]
    LARGEST_HELD.set(LARGEST_HELD.get().max(changes.len()));
    changes.sort_by(|a, b| {
        // Signals are what make a change likely breaking, so this puts those first too.
        b.signals
            .len()
            .cmp(&a.signals.len())
            .then_with(|| b.changed_at.cmp(&a.changed_at))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.uri.cmp(&b.uri))
    });
    let dropped = changes.len().saturating_sub(limit);
    changes.truncate(limit);
    dropped
}

struct Row {
    source: String,
    uri: String,
    title: String,
    page_status: String,
    changed_at: String,
    diff: String,
    content: String,
}

/// The changed Pages among the next `size` revisions after `after`, and the last of
/// those revisions' Page id; `None` past the last one. The range bounds the read however
/// few rows match: `changed_at` lies behind the diff, so testing it walks each diff.
fn load_batch(
    conn: &Connection,
    after: i64,
    since: Option<i64>,
    names: Option<&str>,
    size: usize,
) -> Result<Option<(Vec<Row>, i64)>> {
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    // The primary key alone: no row's payload is read.
    let upto: Option<i64> = conn.query_row(
        "SELECT MAX(page_id) FROM (
             SELECT page_id FROM page_revisions WHERE page_id > ?1
             ORDER BY page_id LIMIT ?2
         )",
        params![after, size],
        |row| row.get(0),
    )?;
    let Some(upto) = upto else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT s.name, p.uri, p.title, p.status, r.changed_at,
                r.unified_diff, p.content_md
         FROM page_revisions r
         JOIN pages p ON p.id = r.page_id
         JOIN sources s ON s.id = p.source_id
         WHERE r.page_id > ?1 AND r.page_id <= ?4
           AND (?2 IS NULL OR unixepoch(r.changed_at) >= ?2)
           AND (?3 IS NULL OR s.name IN (SELECT value FROM json_each(?3)))",
    )?;
    let rows = stmt
        .query_map(params![after, since, names, upto], |row| {
            Ok(Row {
                source: row.get(0)?,
                uri: row.get(1)?,
                title: row.get(2)?,
                page_status: row.get(3)?,
                changed_at: row.get(4)?,
                diff: row.get(5)?,
                content: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some((rows, upto)))
}

fn judge(row: Row) -> Change {
    #[cfg(test)]
    assert!(!READING.get(), "analysis runs outside the timed read");
    let analysis = analyze(&row.diff, &row.content);
    let counted = matches!(analysis.diff, DiffState::Complete | DiffState::Truncated);
    Change {
        rank: if analysis.signals.is_empty() {
            Rank::Routine
        } else {
            Rank::LikelyBreaking
        },
        source: row.source,
        uri: row.uri,
        title: row.title,
        page_status: row.page_status,
        changed_at: row.changed_at,
        lines_added: counted.then_some(analysis.lines_added),
        lines_removed: counted.then_some(analysis.lines_removed),
        diff: analysis.diff,
        signals: analysis.signals,
    }
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::sources::{AddSourceParams, MutationPolicy, SourceLifecycle};

    struct Vault {
        dir: TempDir,
        config: VaultConfig,
    }

    impl Vault {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = VaultConfig::new(dir.path().join("vault"));
            Self { dir, config }
        }

        fn folder(&self, source: &str) -> PathBuf {
            self.dir.path().join(source)
        }

        fn write(&self, source: &str, pages: &[(&str, &str)]) {
            fs::create_dir_all(self.folder(source)).unwrap();
            for (uri, content) in pages {
                fs::write(self.folder(source).join(uri), content).unwrap();
            }
        }

        /// Register a local Source holding `before`, then Sync it holding `after`.
        async fn source(&self, name: &str, pages: &[(&str, &str, &str)]) {
            let before: Vec<_> = pages.iter().map(|(u, old, _)| (*u, *old)).collect();
            let after: Vec<_> = pages.iter().map(|(u, _, new)| (*u, *new)).collect();
            self.write(name, &before);
            let lifecycle = SourceLifecycle::new(self.config.clone());
            let params = AddSourceParams {
                origin: self.folder(name).display().to_string(),
                name: Some(name.to_string()),
                ..AddSourceParams::default()
            };
            lifecycle
                .add(params, true, MutationPolicy::TrustedHuman)
                .await
                .unwrap();
            self.write(name, &after);
            lifecycle.sync(name, false).await.unwrap();
        }

        fn sql(&self, sql: &str) {
            let conn = Connection::open(self.config.db_path()).unwrap();
            conn.execute_batch(sql).unwrap();
        }

        fn changed_at(&self, uri: &str, at: &str) {
            self.sql(&format!(
                "UPDATE page_revisions SET changed_at = '{at}'
                 WHERE page_id IN (SELECT id FROM pages WHERE uri = '{uri}')"
            ));
        }
    }

    fn all() -> ChangesQuery {
        ChangesQuery {
            sources: Vec::new(),
            since_secs: None,
            breaking: false,
            limit: 50,
        }
    }

    fn uris(report: &Report) -> Vec<&str> {
        report.changes.iter().map(|c| c.uri.as_str()).collect()
    }

    const PLAIN: (&str, &str) = ("Some text.\n", "Other text.\n");
    const FLAG: &str = "# T\n\nUse `--full-refresh` here.\n";
    const NO_FLAG: &str = "# T\n\nUse nothing here.\n";

    #[tokio::test]
    async fn a_sync_that_drops_a_flag_is_likely_breaking() {
        let vault = Vault::new();
        let still = "# T\n\nUse nothing here.\n\nAlso --full-refresh.\n";
        vault
            .source(
                "docs",
                &[("gone.md", FLAG, NO_FLAG), ("kept.md", FLAG, still)],
            )
            .await;

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(uris(&report), ["gone.md", "kept.md"]);
        let gone = &report.changes[0];
        assert_eq!(gone.rank, Rank::LikelyBreaking);
        assert_eq!(gone.source, "docs");
        assert_eq!(gone.title, "T");
        assert_eq!((gone.lines_added, gone.lines_removed), (Some(1), Some(1)));
        assert_eq!(gone.signals.len(), 1);
        assert_eq!(gone.signals[0].evidence, ["--full-refresh"]);
        assert_eq!(report.changes[1].rank, Rank::Routine);
        assert!(report.changes[1].signals.is_empty());
    }

    #[tokio::test]
    async fn ranks_by_signal_then_kinds_then_time_then_source_and_uri() {
        let vault = Vault::new();
        let both = "# T\n\nThis is deprecated.\n";
        vault
            .source(
                "b",
                &[
                    ("routine.md", PLAIN.0, PLAIN.1),
                    ("old.md", FLAG, NO_FLAG),
                    ("new.md", FLAG, NO_FLAG),
                    ("two.md", FLAG, both),
                    ("tie2.md", FLAG, NO_FLAG),
                    ("tie1.md", FLAG, NO_FLAG),
                ],
            )
            .await;
        vault.source("a", &[("tie3.md", FLAG, NO_FLAG)]).await;
        for (uri, day) in [
            ("routine.md", 9),
            ("two.md", 1),
            ("new.md", 8),
            ("old.md", 2),
            ("tie1.md", 5),
            ("tie2.md", 5),
            ("tie3.md", 5),
        ] {
            vault.changed_at(uri, &format!("2026-01-0{day}T00:00:00Z"));
        }

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(
            uris(&report),
            [
                "two.md",
                "new.md",
                "tie3.md",
                "tie1.md",
                "tie2.md",
                "old.md",
                "routine.md"
            ]
        );
    }

    #[tokio::test]
    async fn since_source_breaking_and_limit_narrow_the_report() {
        let vault = Vault::new();
        vault
            .source(
                "one",
                &[("a.md", FLAG, NO_FLAG), ("b.md", PLAIN.0, PLAIN.1)],
            )
            .await;
        vault.source("two", &[("c.md", FLAG, NO_FLAG)]).await;
        vault.changed_at("c.md", "2020-01-01T00:00:00Z");
        let run = |query: ChangesQuery| report(&vault.config, &query).unwrap();

        let recent = run(ChangesQuery {
            since_secs: Some(3600),
            ..all()
        });
        assert_eq!(uris(&recent), ["a.md", "b.md"]);

        let one = run(ChangesQuery {
            sources: vec!["two".into()],
            ..all()
        });
        assert_eq!(uris(&one), ["c.md"]);
        let two = run(ChangesQuery {
            sources: vec!["two".into(), "one".into()],
            ..all()
        });
        assert_eq!(two.changes.len(), 3);

        let breaking = run(ChangesQuery {
            breaking: true,
            limit: 1,
            ..all()
        });
        assert_eq!(uris(&breaking), ["a.md"]);
        assert_eq!(
            breaking.summary,
            Summary {
                likely_breaking: 2,
                routine: 1,
                incomplete: 0,
                omitted: 1
            }
        );
    }

    #[tokio::test]
    async fn bad_filters_are_errors() {
        let vault = Vault::new();
        let unknown = ChangesQuery {
            sources: vec!["nope".into()],
            ..all()
        };
        assert!(report(&vault.config, &unknown).is_err());
        vault.source("docs", &[("a.md", FLAG, NO_FLAG)]).await;
        assert!(report(&vault.config, &unknown).is_err());
        for (secs, valid) in [(-1, false), (0, false), (1, true)] {
            let since = ChangesQuery {
                since_secs: Some(secs),
                ..all()
            };
            assert_eq!(report(&vault.config, &since).is_ok(), valid, "{secs}");
        }
    }

    #[test]
    fn a_missing_vault_has_no_changes_and_is_not_created() {
        let vault = Vault::new();
        let report = report(&vault.config, &all()).unwrap();
        assert!(report.changes.is_empty());
        assert_eq!(report.summary, Summary::default());
        assert!(!vault.config.data_dir.exists());
    }

    #[tokio::test]
    async fn reads_every_status_in_batches_and_writes_nothing() {
        let vault = Vault::new();
        vault
            .source(
                "docs",
                &[
                    ("a.md", FLAG, NO_FLAG),
                    ("b.md", FLAG, NO_FLAG),
                    ("c.md", FLAG, NO_FLAG),
                ],
            )
            .await;
        vault.sql(
            "UPDATE pages SET status = 'stale' WHERE uri = 'a.md';
                   UPDATE pages SET status = 'error' WHERE uri = 'b.md';",
        );
        let before = fs::read(vault.config.db_path()).unwrap();

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(report.changes.len(), 3);
        assert!(report.changes.iter().all(|c| c.diff == DiffState::Complete));
        let statuses: Vec<&str> = report
            .changes
            .iter()
            .map(|c| c.page_status.as_str())
            .collect();
        assert_eq!(statuses, ["stale", "error", "active"]);
        assert_eq!(fs::read(vault.config.db_path()).unwrap(), before);

        let conn = Connection::open(vault.config.db_path()).unwrap();
        let batch = |after, since, names| load_batch(&conn, after, since, names, 2).unwrap();
        let (rows, upto) = batch(0, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        let (rest, last) = batch(upto, None, None).unwrap();
        assert_eq!(rest.len(), 1);
        assert!(batch(last, None, None).is_none());
        // A filter that matches nothing still ends each read after `size` revisions.
        for (since, names) in [(Some(i64::MAX), None), (None, Some("[]"))] {
            let (rows, upto) = batch(0, since, names).unwrap();
            assert!(rows.is_empty());
            assert!(upto < last);
        }
    }

    #[tokio::test]
    async fn a_cut_diff_is_marked_in_the_report() {
        let vault = Vault::new();
        let old = "one line of text\n".repeat(5000);
        vault.source("docs", &[("big.md", &old, "short\n")]).await;

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(report.changes[0].diff, DiffState::Truncated);
        assert!(report.changes[0].lines_removed.unwrap() > 0);
        assert!(report.changes[0].lines_added.is_some());
        assert_eq!(
            report.summary,
            Summary {
                routine: 1,
                incomplete: 1,
                ..Summary::default()
            }
        );
    }

    #[test]
    fn every_state_rank_and_kind_has_its_name_in_json() {
        let json = |value: serde_json::Result<serde_json::Value>| value.unwrap();
        for (state, name) in [
            (DiffState::Complete, "complete"),
            (DiffState::Truncated, "truncated"),
            (DiffState::Omitted, "omitted"),
            (DiffState::Unmatched, "unmatched"),
        ] {
            assert_eq!(json(serde_json::to_value(state)), name);
        }
        for (rank, name) in [
            (Rank::LikelyBreaking, "likely_breaking"),
            (Rank::Routine, "routine"),
        ] {
            assert_eq!(json(serde_json::to_value(rank)), name);
        }
        for (kind, name) in [
            (SignalKind::RemovedCode, "removed_code"),
            (SignalKind::RemovedHeading, "removed_heading"),
            (SignalKind::Deprecation, "deprecation"),
        ] {
            assert_eq!(json(serde_json::to_value(kind)), name);
        }
    }

    #[tokio::test]
    async fn any_one_kind_of_signal_makes_a_change_likely_breaking() {
        let vault = Vault::new();
        vault
            .source(
                "docs",
                &[
                    ("code.md", "`old_name`\n", "x\n"),
                    ("heading.md", "# Old\n\nx\n", "x\n"),
                    ("notice.md", "x\n", "sunset\n"),
                    ("plain.md", PLAIN.0, PLAIN.1),
                ],
            )
            .await;

        let report = report(&vault.config, &all()).unwrap();

        for change in &report.changes {
            let breaking = change.uri != "plain.md";
            assert_eq!(change.signals.len(), usize::from(breaking), "{change:?}");
            assert_eq!(change.rank == Rank::LikelyBreaking, breaking, "{change:?}");
        }
        assert_eq!(report.summary.likely_breaking, 3);
    }

    #[tokio::test]
    async fn an_omitted_or_unmatched_diff_is_not_a_clean_routine_change() {
        let vault = Vault::new();
        vault
            .source("docs", &[("a.md", FLAG, NO_FLAG), ("b.md", FLAG, NO_FLAG)])
            .await;
        vault.sql(
            "UPDATE page_revisions SET unified_diff = '[diff omitted: safety policy tightened]'
              WHERE page_id IN (SELECT id FROM pages WHERE uri = 'a.md');
             UPDATE pages SET content_md = 'Replayed.' WHERE uri = 'b.md';",
        );

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(report.summary.incomplete, 2);
        assert_eq!(report.summary.routine, 1);
        // The counts are over every selected Page, the ones left out too.
        for (breaking, limit) in [(true, 50), (false, 1), (true, 1)] {
            let query = ChangesQuery {
                breaking,
                limit,
                ..all()
            };
            let narrowed = super::report(&vault.config, &query).unwrap();
            assert_eq!(narrowed.changes.len(), 1);
            assert_eq!(
                narrowed.summary,
                Summary {
                    likely_breaking: 1,
                    routine: 1,
                    incomplete: 2,
                    omitted: usize::from(!breaking),
                }
            );
        }
        let states: Vec<_> = report.changes.iter().map(|c| c.diff).collect();
        assert_eq!(states, [DiffState::Unmatched, DiffState::Omitted]);
        // An incomplete diff is ranked by what it does show.
        let ranks: Vec<_> = report.changes.iter().map(|c| c.rank).collect();
        assert_eq!(ranks, [Rank::LikelyBreaking, Rank::Routine]);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["changes"][0]["diff"], "unmatched");
        assert_eq!(json["changes"][1]["diff"], "omitted");
        // Neither diff counts the lines of this Page's change.
        for change in json["changes"].as_array().unwrap() {
            assert!(change["lines_added"].is_null() && change["lines_removed"].is_null());
        }
        assert_eq!(json["summary"]["incomplete"], 2);
    }

    #[tokio::test]
    async fn lines_added_and_removed_are_not_swapped() {
        let vault = Vault::new();
        vault
            .source("docs", &[("a.md", "one\n", "two\nthree\n")])
            .await;

        let report = report(&vault.config, &all()).unwrap();

        let change = &report.changes[0];
        assert_eq!(
            (change.lines_added, change.lines_removed),
            (Some(2), Some(1))
        );
    }

    #[test]
    fn changes_equal_in_all_else_are_ordered_by_source_then_uri() {
        let change = |source: &str, uri: &str| Change {
            source: source.into(),
            uri: uri.into(),
            title: String::new(),
            page_status: "active".into(),
            changed_at: "2026-01-01T00:00:00Z".into(),
            rank: Rank::Routine,
            lines_added: Some(0),
            lines_removed: Some(0),
            diff: DiffState::Complete,
            signals: Vec::new(),
        };
        let mut changes = vec![change("b", "a"), change("a", "z"), change("a", "y")];

        assert_eq!(rank_and_cut(&mut changes, 9), 0);

        let order: Vec<_> = changes
            .iter()
            .map(|c| (c.source.as_str(), c.uri.as_str()))
            .collect();
        assert_eq!(order, [("a", "y"), ("a", "z"), ("b", "a")]);
    }

    #[tokio::test]
    async fn the_limit_keeps_the_first_of_the_ranking_not_of_the_vault() {
        // One batch, and one more change than a batch holds.
        for routine in [1, 100] {
            let vault = Vault::new();
            let names: Vec<String> = (0..routine).map(|i| format!("a{i:03}.md")).collect();
            let mut pages: Vec<_> = names
                .iter()
                .map(|n| (n.as_str(), PLAIN.0, PLAIN.1))
                .collect();
            pages.push(("z.md", FLAG, NO_FLAG));
            vault.source("docs", &pages).await;

            let report = report(&vault.config, &ChangesQuery { limit: 1, ..all() }).unwrap();

            assert_eq!(uris(&report), ["z.md"], "{routine}");
            assert_eq!(report.summary.omitted, routine);
        }
    }

    #[tokio::test]
    async fn no_more_than_the_limit_and_one_batch_is_held() {
        let vault = Vault::new();
        // Rule 7 says 100 revisions a read: two batches and one more.
        let names: Vec<String> = (0..201).map(|i| format!("p{i:03}.md")).collect();
        let pages: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), PLAIN.0, PLAIN.1))
            .collect();
        vault.source("docs", &pages).await;
        LARGEST_HELD.set(0);

        report(&vault.config, &ChangesQuery { limit: 3, ..all() }).unwrap();

        assert_eq!(LARGEST_HELD.get(), 103);
    }

    #[tokio::test]
    async fn each_batch_has_its_own_read_and_is_judged_outside_it() {
        let vault = Vault::new();
        // Rule 7 says 100 revisions a read: two batches and one more.
        let names: Vec<String> = (0..201).map(|i| format!("p{i:03}.md")).collect();
        let pages: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), PLAIN.0, PLAIN.1))
            .collect();
        vault.source("docs", &pages).await;
        READS.set(0);

        // `judge` asserts that no read is running.
        report(&vault.config, &all()).unwrap();

        // Three batches, and the read that finds no more.
        assert_eq!(READS.get(), 4);
    }

    #[tokio::test]
    async fn every_named_source_must_exist() {
        let vault = Vault::new();
        vault.source("one", &[("a.md", FLAG, NO_FLAG)]).await;
        for names in [["one", "nope"], ["nope", "one"]] {
            let query = ChangesQuery {
                sources: names.map(String::from).to_vec(),
                ..all()
            };
            assert!(report(&vault.config, &query).is_err(), "{names:?}");
        }
    }

    #[tokio::test]
    async fn a_change_exactly_at_the_cutoff_counts() {
        let vault = Vault::new();
        vault.source("docs", &[("a.md", FLAG, NO_FLAG)]).await;
        vault.changed_at("a.md", "1970-01-01T00:01:40Z");
        let conn = Connection::open(vault.config.db_path()).unwrap();
        let since = |cutoff| {
            let (rows, _) = load_batch(&conn, 0, Some(cutoff), None, 100)
                .unwrap()
                .unwrap();
            rows.len()
        };
        assert_eq!((since(100), since(101)), (1, 0));
    }

    #[tokio::test]
    async fn every_batch_is_read() {
        let vault = Vault::new();
        let names: Vec<String> = (0..101).map(|i| format!("p{i:03}.md")).collect();
        let pages: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), PLAIN.0, PLAIN.1))
            .collect();
        vault.source("docs", &pages).await;

        let report = report(&vault.config, &all()).unwrap();

        assert_eq!(report.summary.routine, 101);
        assert_eq!(report.changes.len(), 50);
        assert_eq!(report.summary.omitted, 51);
    }
}
