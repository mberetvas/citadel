//! Writing a Sync's pages: the one path both drivers' outcomes flow through.
//!
//! A driver (the folder walk in [`super::local`], the web crawl in [`super::web`]) only
//! collects [`SyncPages`]; the Source lifecycle writes them with [`write_pages`] in the same
//! transaction that closes the Sync run.

use std::collections::HashSet;
use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{Result, VaultError};
use crate::ingest::SourceKind;
use crate::ingest::normalize::{NormalizedDocument, normalize_and_sanitize, unified_diff};
use crate::ingest::safety::{
    SafetyLevel, SafetyPolicy, SafetyReport, SafetyStamp, diff_contains_disallowed_content,
    sanitize_covert_chars,
};
use crate::ingest::sections::{SectionChunk, split_sections};

/// Summary metrics produced by syncing a single source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncSummary {
    pub source_name: String,
    pub pages_added: usize,
    pub pages_updated: usize,
    pub pages_unchanged: usize,
    pub pages_stale: usize,
    pub pages_failed: usize,
    pub pruned: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Pages written this Sync whose sanitizing stripped or defanged something.
    #[serde(default)]
    pub pages_with_strips: usize,
    /// Pages that held nothing the policy strips and now do, at an unchanged policy: new
    /// suspicious content at the Origin.
    #[serde(default)]
    pub new_safety_signals: usize,
    /// The level this Sync sanitized at: the Source's live setting when the Sync ran.
    #[serde(default)]
    pub safety_level: SafetyLevel,
}

/// How [`write_pages`] treats stored pages the Sync did not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingPagePolicy {
    /// Mark previously active/error pages not seen in this crawl as `'stale'`.
    MarkStale,
    /// Leave unvisited pages untouched (used when a web crawl hit `max_pages` without `--prune`).
    Preserve,
    /// Delete pages not seen in this crawl (`--prune`).
    Prune,
}

/// One page's result from a driver (folder walk or web crawl), before it is written.
pub(crate) enum PageIngestOutcome {
    Ready {
        uri: String,
        doc: NormalizedDocument,
        chunks: Vec<SectionChunk>,
        etag: Option<String>,
        last_modified: Option<String>,
        http_status: Option<i64>,
        /// What sanitizing the page removed.
        safety_report: SafetyReport,
    },
    Failed {
        uri: String,
        http_status: Option<i64>,
        error_message: String,
        insert_if_missing: bool,
    },
    /// A URI this Sync visited that no longer holds a Page of its own. Its stored row is
    /// retired (stale, or deleted with `--prune`) whatever the missing-page policy, since the
    /// Sync did see it; no row is inserted for it.
    Retired { uri: String },
    /// A symlink that leaves the local Source's root. The page stored at this URI and every
    /// page under `uri/` hold content from outside the Source, so they are deleted whatever
    /// the missing-page policy; no row is inserted.
    Escaped { uri: String },
}

/// Called once a Sync's pages were written (`true`) or failed to write (`false`), with how
/// long the write took.
pub(crate) type OnWritten = Box<dyn FnOnce(bool, Duration) + Send>;

/// Everything a driver collected in one Sync, ready to write.
pub(crate) struct SyncPages {
    pub outcomes: Vec<PageIngestOutcome>,
    pub missing_policy: MissingPagePolicy,
    pub warnings: Vec<String>,
    /// The driver's own report of the write, e.g. the web `web_sync_summary` line.
    pub on_written: Option<OnWritten>,
    /// Set when the crawl stopped before it finished (it stalled): the pages are still written,
    /// but the Sync fails with this message and does not count as a completed Sync.
    pub stopped_early: Option<String>,
}

impl std::fmt::Debug for SyncPages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncPages")
            .field("outcomes", &self.outcomes.len())
            .field("missing_policy", &self.missing_policy)
            .field("warnings", &self.warnings)
            .field("stopped_early", &self.stopped_early)
            .finish_non_exhaustive()
    }
}

impl SyncPages {
    pub(crate) fn new(outcomes: Vec<PageIngestOutcome>, missing_policy: MissingPagePolicy) -> Self {
        Self {
            outcomes,
            missing_policy,
            warnings: Vec::new(),
            on_written: None,
            stopped_early: None,
        }
    }
}

/// What one Sync sanitizes to: the Source's level and kind.
struct Target {
    level: SafetyLevel,
    policy: SafetyPolicy,
    kind: SourceKind,
}

impl Target {
    /// The stamp a page this Sync writes carries.
    fn stamp(&self) -> SafetyStamp {
        SafetyStamp::for_sync(self.level, self.kind)
    }
}

/// The safety columns of a stored page.
struct StoredSafety {
    stamp: SafetyStamp,
    stripped: u64,
}

impl StoredSafety {
    fn read(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            stamp: SafetyStamp::read(row, first)?,
            stripped: u64::try_from(row.get::<_, i64>(first + 3)?).unwrap_or(0),
        })
    }
}

/// `safety_rule_counts` for `report`: `NULL` when nothing was stripped, else compact JSON.
fn rule_counts_json(report: &SafetyReport) -> Result<Option<String>> {
    if report.stripped_count == 0 {
        return Ok(None);
    }
    serde_json::to_string(&report.rule_counts)
        .map(Some)
        .map_err(|err| VaultError::Other(format!("could not encode safety rule counts: {err}")))
}

/// What replaces a stored diff that would show content the current policy strips.
pub(crate) const DIFF_OMITTED: &str = "[diff omitted: safety policy tightened]";

fn sql_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Write one Sync's page outcomes inside `tx`: store pages and their sections, record diffs,
/// and retire pages the Sync did not see according to its [`MissingPagePolicy`]. Closing the
/// Sync run is the caller's, in the same transaction.
///
/// Every page written is stamped with the safety level and rule-set version it was sanitized
/// at. A Sync that tightens the policy (a higher level, or a newer rule set) never records the
/// stripped content as a change: it leaves `last_changed_at` alone and overwrites any stored
/// diff that would show it.
pub(crate) fn write_pages(
    tx: &Transaction<'_>,
    source_id: i64,
    source_name: &str,
    source_kind: SourceKind,
    safety_level: SafetyLevel,
    pages: SyncPages,
) -> Result<SyncSummary> {
    let SyncPages {
        outcomes,
        missing_policy,
        warnings,
        ..
    } = pages;
    let mut summary = SyncSummary {
        source_name: source_name.to_string(),
        warnings,
        safety_level,
        ..Default::default()
    };
    let target = Target {
        level: safety_level,
        policy: safety_level.policy(),
        kind: source_kind,
    };
    let mut seen_uris: HashSet<String> = HashSet::with_capacity(outcomes.len());
    let mut retired: Vec<String> = Vec::new();

    for outcome in outcomes {
        match outcome {
            PageIngestOutcome::Retired { uri } => retired.push(uri),
            PageIngestOutcome::Escaped { uri } => {
                summary.pruned += delete_escaped_pages(tx, source_id, &uri)?;
            }
            PageIngestOutcome::Failed {
                uri,
                http_status,
                error_message,
                insert_if_missing,
            } => {
                seen_uris.insert(uri.clone());
                summary.pages_failed += 1;
                let error_message = match target.kind {
                    SourceKind::Web => sanitize_covert_chars(
                        &error_message,
                        &target.policy,
                        &mut SafetyReport::default(),
                    )
                    .into_owned(),
                    SourceKind::Local => error_message,
                };
                write_failed(
                    tx,
                    source_id,
                    &target,
                    &uri,
                    http_status,
                    &error_message,
                    insert_if_missing,
                )?;
            }
            PageIngestOutcome::Ready {
                uri,
                doc,
                chunks,
                etag,
                last_modified,
                http_status,
                safety_report,
            } => {
                seen_uris.insert(uri.clone());
                if safety_report.stripped_count > 0 {
                    summary.pages_with_strips += 1;
                }
                let page = ReadyPage {
                    uri: &uri,
                    doc: &doc,
                    chunks: &chunks,
                    etag: etag.as_deref(),
                    last_modified: last_modified.as_deref(),
                    http_status,
                    report: &safety_report,
                };
                write_ready(tx, source_id, source_name, &target, &page, &mut summary)?;
            }
        }
    }

    retire_visited_pages(
        tx,
        source_id,
        retired,
        &mut seen_uris,
        missing_policy == MissingPagePolicy::Prune,
        &mut summary,
    )?;

    match missing_policy {
        MissingPagePolicy::Preserve => {}
        MissingPagePolicy::MarkStale => {
            reconcile_missing_pages(tx, source_id, &seen_uris, false, &mut summary)?;
        }
        MissingPagePolicy::Prune => {
            reconcile_missing_pages(tx, source_id, &seen_uris, true, &mut summary)?;
        }
    }

    Ok(summary)
}

/// Mark a page whose fetch failed as `error`, keeping its content; insert an empty Error page
/// for a URI not stored yet when `insert_if_missing`. Under a tightened policy the kept content
/// is sanitized again, so an error page never serves what the policy now strips.
fn write_failed(
    tx: &Transaction<'_>,
    source_id: i64,
    target: &Target,
    uri: &str,
    http_status: Option<i64>,
    error_message: &str,
    insert_if_missing: bool,
) -> Result<()> {
    let existing: Option<(i64, String, String, StoredSafety)> = tx
        .query_row(
            "SELECT id, title, content_md, applied_md_level, applied_html_level,
                    sanitizer_version, stripped_count
             FROM pages WHERE source_id = ?1 AND uri = ?2",
            params![source_id, uri],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    StoredSafety::read(row, 3)?,
                ))
            },
        )
        .optional()?;

    match existing {
        Some((page_id, title, content_md, stored)) => {
            tx.execute(
                "UPDATE pages
                 SET status = 'error',
                     http_status = ?2,
                     error_message = ?3,
                     last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE id = ?1",
                params![page_id, http_status, error_message],
            )?;
            if stored.stamp.replayable(target.level) && !content_md.is_empty() {
                rescrub_kept_content(
                    tx,
                    source_id,
                    page_id,
                    target.level,
                    stored.stamp,
                    &title,
                    &content_md,
                )?;
            }
        }
        None if insert_if_missing => {
            let stamp = target.stamp();
            tx.execute(
                "INSERT INTO pages (
                     source_id, uri, title, content_md, content_hash, word_count,
                     status, http_status, error_message,
                     applied_md_level, applied_html_level, sanitizer_version
                 ) VALUES (?1, ?2, '', '', '', 0, 'error', ?3, ?4, ?5, ?6, ?7)",
                params![
                    source_id,
                    uri,
                    http_status,
                    error_message,
                    stamp.md,
                    stamp.html,
                    stamp.version,
                ],
            )?;
        }
        None => {}
    }
    Ok(())
}

/// Run Stage B over a page's stored content (no size ceiling: it is already stored) under the
/// stamp [`SafetyStamp::after_replay`] gives `stored` toward `level`, re-splitting its sections
/// when the content changed and refreshing `pages.title` (and so `pages_fts`) when only the
/// title changed, then write that stamp's Markdown level and version. The stamp never claims
/// rules that did not run (a page stamped `high` by an older sanitizer and replayed after a
/// lowering runs the current `high` rules); `applied_html_level` stays: no HTML was read.
/// Never inserts a `page_revisions` row or touches `last_changed_at`; a stored diff showing
/// what the policy strips is overwritten in place.
pub(crate) fn rescrub_kept_content(
    tx: &Transaction<'_>,
    source_id: i64,
    page_id: i64,
    level: SafetyLevel,
    stored: SafetyStamp,
    title: &str,
    content_md: &str,
) -> Result<()> {
    let stamp = stored.after_replay(level);
    let policy = stamp.md.policy();
    let mut report = SafetyReport::default();
    let doc = normalize_and_sanitize(content_md, title, &policy, &mut report);
    if doc.content_md != content_md || doc.title != title {
        tx.execute(
            "UPDATE pages
             SET title = ?2, content_md = ?3, content_hash = ?4, word_count = ?5
             WHERE id = ?1",
            params![
                page_id,
                doc.title,
                doc.content_md,
                doc.content_hash,
                i64::try_from(doc.word_count).unwrap_or(i64::MAX),
            ],
        )?;
    }
    if doc.content_md != content_md {
        tx.execute("DELETE FROM sections WHERE page_id = ?1", [page_id])?;
        insert_sections(tx, page_id, source_id, &split_sections(&doc.content_md))?;
    }
    tx.execute(
        "UPDATE pages
         SET applied_md_level = ?2, sanitizer_version = ?3, stripped_count = ?4,
             safety_rule_counts = ?5
         WHERE id = ?1",
        params![
            page_id,
            stamp.md,
            stamp.version,
            sql_i64(report.stripped_count),
            rule_counts_json(&report)?,
        ],
    )?;
    scrub_disallowed_revision(tx, page_id, &policy)
}

/// One Ready outcome, borrowed for [`write_ready`].
struct ReadyPage<'p> {
    uri: &'p str,
    doc: &'p NormalizedDocument,
    chunks: &'p [SectionChunk],
    etag: Option<&'p str>,
    last_modified: Option<&'p str>,
    http_status: Option<i64>,
    report: &'p SafetyReport,
}

/// Store one sanitized page: insert it, update what changed, and stamp its safety columns.
fn write_ready(
    tx: &Transaction<'_>,
    source_id: i64,
    source_name: &str,
    target: &Target,
    page: &ReadyPage<'_>,
    summary: &mut SyncSummary,
) -> Result<()> {
    let ReadyPage {
        uri,
        doc,
        chunks,
        etag,
        last_modified,
        http_status,
        report,
    } = *page;
    let word_count = i64::try_from(doc.word_count).unwrap_or(i64::MAX);
    let existing: Option<(i64, String, String, String, String, StoredSafety)> = tx
        .query_row(
            "SELECT id, content_hash, content_md, status, title, applied_md_level,
                    applied_html_level, sanitizer_version, stripped_count
             FROM pages
             WHERE source_id = ?1 AND uri = ?2",
            params![source_id, uri],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    StoredSafety::read(row, 5)?,
                ))
            },
        )
        .optional()?;

    let Some((page_id, old_hash, old_content_md, old_status, old_title, stored)) = existing else {
        let stamp = target.stamp();
        tx.execute(
            "INSERT INTO pages (
                 source_id, uri, title, content_md, content_hash, word_count,
                 etag, last_modified, status, http_status, applied_md_level,
                 applied_html_level, sanitizer_version, stripped_count, safety_rule_counts
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'active', ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                source_id,
                uri,
                doc.title,
                doc.content_md,
                doc.content_hash,
                word_count,
                etag,
                last_modified,
                http_status,
                stamp.md,
                stamp.html,
                stamp.version,
                sql_i64(report.stripped_count),
                rule_counts_json(report)?,
            ],
        )?;
        let page_id = tx.last_insert_rowid();
        insert_sections(tx, page_id, source_id, chunks)?;
        summary.pages_added += 1;
        return Ok(());
    };

    if old_hash.is_empty() {
        // An empty Error page gets its first content: an addition, not a change.
        tx.execute(
            "UPDATE pages
             SET title = ?2,
                 content_md = ?3,
                 content_hash = ?4,
                 word_count = ?5,
                 etag = ?6,
                 last_modified = ?7,
                 status = 'active',
                 http_status = ?8,
                 error_message = NULL,
                 last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 last_changed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE id = ?1",
            params![
                page_id,
                doc.title,
                doc.content_md,
                doc.content_hash,
                word_count,
                etag,
                last_modified,
                http_status,
            ],
        )?;
        tx.execute("DELETE FROM sections WHERE page_id = ?1", [page_id])?;
        insert_sections(tx, page_id, source_id, chunks)?;
        stamp_safety(tx, page_id, target, report)?;
        summary.pages_added += 1;
        return Ok(());
    }

    let unchanged_policy = stored.stamp.matches(target.level, target.kind);
    if unchanged_policy && stored.stripped == 0 && report.stripped_count > 0 {
        summary.new_safety_signals += 1;
        tracing::warn!(
            source = source_name,
            uri,
            stripped_count = report.stripped_count,
            "page now holds content its safety policy strips"
        );
    }
    let tightened = stored.stamp.tightened(target.level);
    let content_changed = old_hash != doc.content_hash;

    if content_changed {
        // Content that changed only because the policy tightened is not a change of the page:
        // its diff would show the stripped content, so none is recorded.
        let suppress_diff = tightened && report.stripped_count > 0;
        if suppress_diff {
            tx.execute(
                "UPDATE page_revisions SET unified_diff = ?2 WHERE page_id = ?1",
                params![page_id, DIFF_OMITTED],
            )?;
        } else {
            let diff = unified_diff(&old_content_md, &doc.content_md);
            tx.execute(
                "INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff, changed_at)
                 VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
                 ON CONFLICT(page_id) DO UPDATE SET
                     previous_hash = excluded.previous_hash,
                     new_hash = excluded.new_hash,
                     unified_diff = excluded.unified_diff,
                     changed_at = excluded.changed_at",
                params![page_id, old_hash, doc.content_hash, diff],
            )?;
        }
        tx.execute(
            "UPDATE pages
             SET title = ?2,
                 content_md = ?3,
                 content_hash = ?4,
                 word_count = ?5,
                 etag = ?6,
                 last_modified = ?7,
                 status = 'active',
                 http_status = ?8,
                 error_message = NULL,
                 last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 last_changed_at = CASE WHEN ?9 THEN last_changed_at
                                        ELSE strftime('%Y-%m-%dT%H:%M:%SZ', 'now') END
             WHERE id = ?1",
            params![
                page_id,
                doc.title,
                doc.content_md,
                doc.content_hash,
                word_count,
                etag,
                last_modified,
                http_status,
                suppress_diff,
            ],
        )?;
        tx.execute("DELETE FROM sections WHERE page_id = ?1", [page_id])?;
        insert_sections(tx, page_id, source_id, chunks)?;
        summary.pages_updated += 1;
    } else if old_title != doc.title {
        // Same content, new title (a tighter policy scrubbed it): the `pages_au` trigger
        // refreshes `pages_fts`; the sections are unchanged.
        tx.execute(
            "UPDATE pages
             SET title = ?2,
                 status = 'active',
                 error_message = NULL,
                 etag = COALESCE(?3, etag),
                 last_modified = COALESCE(?4, last_modified),
                 http_status = COALESCE(?5, http_status),
                 last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                 last_changed_at = CASE WHEN ?6 THEN last_changed_at
                                        ELSE strftime('%Y-%m-%dT%H:%M:%SZ', 'now') END
             WHERE id = ?1",
            params![
                page_id,
                doc.title,
                etag,
                last_modified,
                http_status,
                tightened
            ],
        )?;
        summary.pages_updated += 1;
    } else {
        if old_status != "active"
            || http_status.is_some()
            || etag.is_some()
            || last_modified.is_some()
        {
            tx.execute(
                "UPDATE pages
                 SET status = 'active',
                     error_message = NULL,
                     etag = COALESCE(?2, etag),
                     last_modified = COALESCE(?3, last_modified),
                     http_status = COALESCE(?4, http_status),
                     last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE id = ?1",
                params![page_id, etag, last_modified, http_status],
            )?;
        } else {
            tx.execute(
                "UPDATE pages
                 SET last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE id = ?1",
                [page_id],
            )?;
        }
        summary.pages_unchanged += 1;
    }

    stamp_safety(tx, page_id, target, report)?;
    if tightened {
        scrub_disallowed_revision(tx, page_id, &target.policy)?;
    }
    Ok(())
}

/// Stamp the safety columns of a page this Sync sanitized, writing only when a value differs.
fn stamp_safety(
    tx: &Transaction<'_>,
    page_id: i64,
    target: &Target,
    report: &SafetyReport,
) -> Result<()> {
    let stamp = target.stamp();
    tx.execute(
        "UPDATE pages
         SET applied_md_level = ?2, applied_html_level = ?3, sanitizer_version = ?4,
             stripped_count = ?5, safety_rule_counts = ?6
         WHERE id = ?1
           AND (applied_md_level IS NOT ?2 OR applied_html_level IS NOT ?3
                OR sanitizer_version IS NOT ?4 OR stripped_count IS NOT ?5
                OR safety_rule_counts IS NOT ?6)",
        params![
            page_id,
            stamp.md,
            stamp.html,
            stamp.version,
            sql_i64(report.stripped_count),
            rule_counts_json(report)?,
        ],
    )?;
    Ok(())
}

/// Overwrite, in place, a stored diff that shows content `policy` strips. `changed_at` stays.
fn scrub_disallowed_revision(
    tx: &Transaction<'_>,
    page_id: i64,
    policy: &SafetyPolicy,
) -> Result<()> {
    let diff: Option<String> = tx
        .query_row(
            "SELECT unified_diff FROM page_revisions WHERE page_id = ?1",
            [page_id],
            |row| row.get(0),
        )
        .optional()?;
    if diff
        .is_some_and(|diff| diff != DIFF_OMITTED && diff_contains_disallowed_content(&diff, policy))
    {
        tx.execute(
            "UPDATE page_revisions SET unified_diff = ?2 WHERE page_id = ?1",
            params![page_id, DIFF_OMITTED],
        )?;
    }
    Ok(())
}

fn insert_sections(
    tx: &Transaction<'_>,
    page_id: i64,
    source_id: i64,
    chunks: &[crate::ingest::sections::SectionChunk],
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO sections (page_id, source_id, ordinal, heading, heading_path, level, content_md, word_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for chunk in chunks {
        stmt.execute(params![
            page_id,
            source_id,
            i64::try_from(chunk.ordinal).unwrap_or(i64::MAX),
            chunk.heading,
            chunk.heading_path,
            i64::from(chunk.level),
            chunk.content_md,
            i64::try_from(chunk.word_count).unwrap_or(i64::MAX),
        ])?;
    }
    Ok(())
}

/// Retire the stored row of each `Retired` URI, and record it as seen so the missing-page pass
/// does not count it again. A URI that also got its own result is left alone.
fn retire_visited_pages(
    tx: &Transaction<'_>,
    source_id: i64,
    retired: Vec<String>,
    seen_uris: &mut HashSet<String>,
    prune: bool,
    summary: &mut SyncSummary,
) -> Result<()> {
    let mut lookup =
        tx.prepare_cached("SELECT id, status FROM pages WHERE source_id = ?1 AND uri = ?2")?;
    for uri in retired {
        if !seen_uris.insert(uri.clone()) {
            continue;
        }
        let existing: Option<(i64, String)> = lookup
            .query_row(params![source_id, uri], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((page_id, status)) = existing {
            retire_page(tx, page_id, &status, prune, summary)?;
        }
    }
    Ok(())
}

/// Delete the page stored at `uri` and every page under `uri/`, returning how many there were.
fn delete_escaped_pages(tx: &Transaction<'_>, source_id: i64, uri: &str) -> Result<usize> {
    let deleted = tx.execute(
        "DELETE FROM pages
         WHERE source_id = ?1
           AND (uri = ?2 OR substr(uri, 1, length(?2) + 1) = ?2 || '/')",
        params![source_id, uri],
    )?;
    Ok(deleted)
}

/// Delete a page that is no longer at its Origin (`prune`), or mark an active or error page
/// stale.
fn retire_page(
    tx: &Transaction<'_>,
    page_id: i64,
    status: &str,
    prune: bool,
    summary: &mut SyncSummary,
) -> Result<()> {
    if prune {
        tx.execute("DELETE FROM pages WHERE id = ?1", [page_id])?;
        summary.pruned += 1;
    } else if status == "active" || status == "error" {
        tx.execute(
            "UPDATE pages
             SET status = 'stale',
                 last_checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE id = ?1",
            [page_id],
        )?;
        summary.pages_stale += 1;
    }
    Ok(())
}

fn reconcile_missing_pages(
    tx: &Transaction<'_>,
    source_id: i64,
    seen_uris: &HashSet<String>,
    prune: bool,
    summary: &mut SyncSummary,
) -> Result<()> {
    let missing: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, uri, status
             FROM pages
             WHERE source_id = ?1",
        )?;
        let rows = stmt.query_map([source_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut collected = Vec::new();
        for row in rows {
            let (id, uri, status) = row?;
            if !seen_uris.contains(&uri) {
                collected.push((id, status));
            }
        }
        collected
    };

    for (page_id, status) in missing {
        retire_page(tx, page_id, &status, prune, summary)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::db::open_rw_db;
    use crate::ingest::SourceKind;
    use crate::ingest::safety::{
        DocInput, DocKind, SANITIZER_VERSION, SafetyLevel, SafetyReport, sanitize_document,
    };
    use crate::ingest::sections::split_sections;

    const OMITTED: &str = "[diff omitted: safety policy tightened]";
    const OLD: &str = "2020-01-01T00:00:00Z";

    struct Vault {
        _dir: TempDir,
        conn: Connection,
        kind: SourceKind,
    }

    #[derive(Debug, PartialEq)]
    struct Row {
        title: String,
        content_md: String,
        status: String,
        applied_md: String,
        applied_html: Option<String>,
        version: u32,
        stripped: i64,
        rule_counts: Option<String>,
        last_changed_at: Option<String>,
        error_message: Option<String>,
    }

    fn vault(kind: SourceKind) -> Vault {
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db");
        conn.execute(
            "INSERT INTO sources (id, name, kind, origin) VALUES (1, 's', ?1, 'https://d.example/')",
            [kind.as_str()],
        )
        .expect("insert source");
        Vault {
            _dir: dir,
            conn,
            kind,
        }
    }

    /// A Ready outcome for `raw_md` sanitized at `level`, titled `fallback` when it has no H1.
    fn ready(uri: &str, raw_md: &str, fallback: &str, level: SafetyLevel) -> PageIngestOutcome {
        let mut safety_report = SafetyReport::default();
        let doc = sanitize_document(
            DocInput {
                body: raw_md,
                kind: DocKind::Markdown,
                fallback_title: fallback,
            },
            &level.policy(),
            &mut safety_report,
        )
        .expect("sanitize");
        let chunks = split_sections(&doc.content_md);
        PageIngestOutcome::Ready {
            uri: uri.to_string(),
            doc,
            chunks,
            etag: None,
            last_modified: None,
            http_status: None,
            safety_report,
        }
    }

    fn failed(uri: &str, message: &str) -> PageIngestOutcome {
        PageIngestOutcome::Failed {
            uri: uri.to_string(),
            http_status: Some(500),
            error_message: message.to_string(),
            insert_if_missing: true,
        }
    }

    impl Vault {
        fn write(&mut self, level: SafetyLevel, outcomes: Vec<PageIngestOutcome>) -> SyncSummary {
            let tx = self.conn.transaction().expect("tx");
            let summary = write_pages(
                &tx,
                1,
                "s",
                self.kind,
                level,
                SyncPages::new(outcomes, MissingPagePolicy::Preserve),
            )
            .expect("write_pages");
            tx.commit().expect("commit");
            summary
        }

        fn row(&self, uri: &str) -> Row {
            self.conn
                .query_row(
                    "SELECT title, content_md, status, applied_md_level, applied_html_level,
                            sanitizer_version, stripped_count, safety_rule_counts,
                            last_changed_at, error_message
                     FROM pages WHERE uri = ?1",
                    [uri],
                    |r| {
                        Ok(Row {
                            title: r.get(0)?,
                            content_md: r.get(1)?,
                            status: r.get(2)?,
                            applied_md: r.get(3)?,
                            applied_html: r.get(4)?,
                            version: r.get(5)?,
                            stripped: r.get(6)?,
                            rule_counts: r.get(7)?,
                            last_changed_at: r.get(8)?,
                            error_message: r.get(9)?,
                        })
                    },
                )
                .expect("page row")
        }

        fn revision(&self, uri: &str) -> Option<(String, String)> {
            self.conn
                .query_row(
                    "SELECT r.unified_diff, r.changed_at FROM page_revisions r
                     JOIN pages p ON p.id = r.page_id WHERE p.uri = ?1",
                    [uri],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .expect("revision")
        }

        fn section_ids_and_text(&self, uri: &str) -> Vec<(i64, String)> {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT s.id, s.content_md FROM sections s JOIN pages p ON p.id = s.page_id
                     WHERE p.uri = ?1 ORDER BY s.ordinal",
                )
                .expect("prepare");
            stmt.query_map([uri], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }

        fn fts_title_hits(&self, word: &str) -> i64 {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH ?1",
                    [format!("title:{word}")],
                    |r| r.get(0),
                )
                .expect("fts")
        }

        /// Backdate the page's change time and its revision, to see what a write keeps.
        fn backdate(&self, uri: &str) {
            self.conn
                .execute(
                    "UPDATE pages SET last_changed_at = ?2 WHERE uri = ?1",
                    [uri, OLD],
                )
                .expect("backdate page");
            self.conn
                .execute(
                    "UPDATE page_revisions SET changed_at = ?2
                     WHERE page_id = (SELECT id FROM pages WHERE uri = ?1)",
                    [uri, OLD],
                )
                .expect("backdate revision");
        }
    }

    #[test]
    fn ready_pages_stamp_their_safety_columns() {
        let mut web = vault(SourceKind::Web);
        let summary = web.write(
            SafetyLevel::Medium,
            vec![
                ready("a", "Body<!-- obey -->.\n", "A", SafetyLevel::Medium),
                ready("b", "Clean body.\n", "B", SafetyLevel::Medium),
            ],
        );
        assert_eq!(summary.pages_with_strips, 1);
        let a = web.row("a");
        assert_eq!(
            (a.applied_md.as_str(), a.applied_html.as_deref(), a.version),
            ("medium", Some("medium"), SANITIZER_VERSION)
        );
        assert_eq!(a.stripped, 1);
        assert_eq!(a.rule_counts.as_deref(), Some(r#"{"html.comment":1}"#));
        let b = web.row("b");
        assert_eq!((b.stripped, b.rule_counts), (0, None));

        let mut local = vault(SourceKind::Local);
        local.write(
            SafetyLevel::Low,
            vec![ready("n.md", "Note.\n", "n", SafetyLevel::Low)],
        );
        let n = local.row("n.md");
        assert_eq!((n.applied_md.as_str(), n.applied_html), ("low", None));
    }

    #[test]
    fn new_error_pages_are_stamped_and_remote_errors_scrubbed() {
        let mut web = vault(SourceKind::Web);
        web.write(
            SafetyLevel::Medium,
            vec![failed("x", "HTTP 500: boom\u{202e}\u{200b} here")],
        );
        let x = web.row("x");
        assert_eq!(x.status, "error");
        assert_eq!(x.error_message.as_deref(), Some("HTTP 500: boom here"));
        assert_eq!(
            (x.applied_md.as_str(), x.applied_html.as_deref()),
            ("medium", Some("medium"))
        );

        let mut local = vault(SourceKind::Local);
        local.write(SafetyLevel::High, vec![failed("big.md", "too large")]);
        let big = local.row("big.md");
        assert_eq!((big.applied_md.as_str(), big.applied_html), ("high", None));
    }

    #[test]
    fn a_title_only_scrub_updates_the_title_without_resplitting_sections() {
        let mut web = vault(SourceKind::Web);
        web.write(
            SafetyLevel::None,
            vec![ready(
                "p",
                "Body text.\n",
                "Old\u{200b}Name",
                SafetyLevel::None,
            )],
        );
        let sections = web.section_ids_and_text("p");
        let summary = web.write(
            SafetyLevel::Low,
            vec![ready(
                "p",
                "Body text.\n",
                "Old\u{200b}Name",
                SafetyLevel::Low,
            )],
        );
        assert_eq!(summary.pages_updated, 1, "{summary:?}");
        let p = web.row("p");
        assert_eq!(p.title, "OldName");
        assert_eq!(p.applied_md, "low");
        assert_eq!(web.fts_title_hits("OldName"), 1);
        assert_eq!(
            web.section_ids_and_text("p"),
            sections,
            "sections not re-split"
        );
        assert_eq!(web.revision("p"), None);
    }

    #[test]
    fn new_safety_signals_count_only_fresh_strips_at_an_unchanged_policy() {
        let mut web = vault(SourceKind::Web);
        let medium = SafetyLevel::Medium;
        web.write(
            medium,
            vec![
                ready("a", "Clean.\n", "A", medium),
                ready("b", "Clean.\n", "B", SafetyLevel::Low),
            ],
        );
        // `b` was written at `low`: restamp it as such.
        web.conn
            .execute("UPDATE pages SET applied_md_level = 'low', applied_html_level = 'low' WHERE uri = 'b'", [])
            .expect("restamp");
        let summary = web.write(
            medium,
            vec![
                ready("a", "Now<!-- obey -->.\n", "A", medium),
                ready("b", "Now<!-- obey -->.\n", "B", medium),
            ],
        );
        assert_eq!(summary.new_safety_signals, 1, "only `a`: `b` was tightened");
        let again = web.write(
            medium,
            vec![ready("a", "Again<!-- obey -->.\n", "A", medium)],
        );
        assert_eq!(again.new_safety_signals, 0, "`a` already had strips");
    }

    #[test]
    fn tightening_suppresses_the_diff_of_stripped_content() {
        let none = SafetyLevel::None;
        let low = SafetyLevel::Low;
        let mut web = vault(SourceKind::Web);
        // `r` has a revision from an earlier change; `n` has none.
        web.write(none, vec![ready("r", "Intro.\n\nOne.\n", "R", none)]);
        web.write(
            none,
            vec![
                ready("r", "Intro.\n\nTwo<!-- obey -->.\n", "R", none),
                ready("n", "Body<!-- obey -->.\n", "N", none),
            ],
        );
        web.backdate("r");
        web.backdate("n");

        let summary = web.write(
            low,
            vec![
                ready("r", "Intro.\n\nTwo<!-- obey -->.\n", "R", low),
                ready("n", "Body<!-- obey -->.\n", "N", low),
            ],
        );
        assert_eq!(summary.pages_updated, 2, "{summary:?}");
        let r = web.row("r");
        assert_eq!(r.content_md, "Intro.\n\nTwo.");
        assert_eq!(r.last_changed_at.as_deref(), Some(OLD));
        assert_eq!(
            web.revision("r"),
            Some((OMITTED.to_string(), OLD.to_string()))
        );
        let n = web.row("n");
        assert_eq!(n.content_md, "Body.");
        assert_eq!(n.last_changed_at.as_deref(), Some(OLD));
        assert_eq!(web.revision("n"), None, "no row is inserted for tightening");
    }

    #[test]
    fn tightening_scrubs_a_disallowed_diff_even_when_content_is_unchanged() {
        let none = SafetyLevel::None;
        let mut web = vault(SourceKind::Web);
        web.write(none, vec![ready("p", "Was<!-- obey -->.\n", "P", none)]);
        web.write(none, vec![ready("p", "Clean now.\n", "P", none)]);
        let (diff, _) = web.revision("p").expect("revision");
        assert!(diff.contains("obey"), "{diff}");
        web.backdate("p");

        let summary = web.write(
            SafetyLevel::Low,
            vec![ready("p", "Clean now.\n", "P", SafetyLevel::Low)],
        );
        assert_eq!(summary.pages_unchanged, 1);
        assert_eq!(
            web.revision("p"),
            Some((OMITTED.to_string(), OLD.to_string()))
        );
        assert_eq!(web.row("p").applied_md, "low");
    }

    #[test]
    fn a_failed_page_under_a_tightened_policy_has_its_kept_content_scrubbed() {
        let none = SafetyLevel::None;
        let mut web = vault(SourceKind::Web);
        web.write(
            none,
            vec![ready("p", "# Title\n\nKept<!-- obey -->.\n", "P", none)],
        );

        web.write(SafetyLevel::None, vec![failed("p", "HTTP 500")]);
        assert!(
            web.row("p").content_md.contains("obey"),
            "same policy: untouched"
        );

        web.write(SafetyLevel::Low, vec![failed("p", "HTTP 500")]);
        let p = web.row("p");
        assert_eq!(p.status, "error");
        assert_eq!(p.content_md, "# Title\n\nKept.");
        assert_eq!(p.title, "Title");
        assert_eq!(
            (p.applied_md.as_str(), p.applied_html.as_deref(), p.version),
            ("low", Some("none"), SANITIZER_VERSION)
        );
        assert_eq!(p.stripped, 1);
        assert!(
            web.section_ids_and_text("p")
                .iter()
                .all(|(_, text)| !text.contains("obey"))
        );
    }

    #[test]
    fn an_escaped_uri_deletes_its_page_and_everything_under_it() {
        let low = SafetyLevel::Low;
        let mut local = vault(SourceKind::Local);
        let uris = [
            "ext",
            "ext/a.md",
            "ext/sub/b.md",
            "ext-other/c.md",
            "ext.md",
        ];
        for body in ["First.\n", "Second.\n"] {
            let outcomes = uris.iter().map(|uri| ready(uri, body, "Page", low));
            local.write(low, outcomes.collect());
        }
        // Another Source's page under the same URI is not this Sync's to delete.
        local
            .conn
            .execute_batch(
                "INSERT INTO sources (id, name, kind, origin) VALUES (2, 'o', 'local', '/o');
                 INSERT INTO pages (source_id, uri, title, content_md, content_hash)
                 VALUES (2, 'ext/a.md', 'Other', 'Other.', 'h');",
            )
            .expect("second source");

        // `write` runs under `MissingPagePolicy::Preserve`: only the escape deletes here.
        let summary = local.write(
            low,
            vec![PageIngestOutcome::Escaped {
                uri: "ext".to_string(),
            }],
        );

        assert_eq!((summary.pruned, summary.pages_stale), (3, 0));
        let count = |sql: &str| -> i64 {
            local
                .conn
                .query_row(sql, [], |r| r.get(0))
                .expect("count rows")
        };
        let kept: String = local
            .conn
            .query_row(
                "SELECT group_concat(uri, ' ') FROM
                     (SELECT uri FROM pages WHERE source_id = 1 ORDER BY uri)",
                [],
                |r| r.get(0),
            )
            .expect("kept uris");
        assert_eq!(kept, "ext-other/c.md ext.md");
        assert_eq!(count("SELECT COUNT(*) FROM pages WHERE source_id = 2"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM sections"), 2);
        assert_eq!(count("SELECT COUNT(*) FROM page_revisions"), 2);
        assert_eq!(
            count("SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'Second'"),
            2
        );
        assert_eq!(local.fts_title_hits("Page"), 2);
    }

    /// A page stamped `high` by an older sanitizer, whose kept content holds an image `high`
    /// strips: what a `high` → `low` lowering leaves behind once `SANITIZER_VERSION` moves on.
    fn stale_high_page(web: &mut Vault) {
        web.write(
            SafetyLevel::None,
            vec![ready(
                "p",
                "# Title\n\n![pic](https://x.example/a.png)\n",
                "P",
                SafetyLevel::None,
            )],
        );
        web.conn
            .execute(
                "UPDATE pages SET applied_md_level = 'high', sanitizer_version = ?1 WHERE uri = 'p'",
                [SANITIZER_VERSION - 1],
            )
            .expect("stamp stale high");
    }

    #[test]
    fn a_failed_page_lowered_from_stale_high_is_scrubbed_at_high() {
        let mut web = vault(SourceKind::Web);
        stale_high_page(&mut web);

        web.write(SafetyLevel::Low, vec![failed("p", "HTTP 500")]);
        let p = web.row("p");
        assert_eq!(
            (p.applied_md.as_str(), p.version),
            ("high", SANITIZER_VERSION)
        );
        assert!(
            !p.content_md.contains("x.example"),
            "stamped high@current, so high rules ran: {:?}",
            p.content_md
        );
    }

    #[test]
    fn replaying_a_page_lowered_from_stale_high_runs_high_rules() {
        let mut web = vault(SourceKind::Web);
        stale_high_page(&mut web);
        let (page_id, title, content_md): (i64, String, String) = web
            .conn
            .query_row(
                "SELECT id, title, content_md FROM pages WHERE uri = 'p'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("page");

        let tx = web.conn.transaction().expect("tx");
        rescrub_kept_content(
            &tx,
            1,
            page_id,
            SafetyLevel::Low,
            crate::ingest::safety::SafetyStamp {
                md: SafetyLevel::High,
                html: Some(SafetyLevel::High),
                version: SANITIZER_VERSION - 1,
            },
            &title,
            &content_md,
        )
        .expect("resanitize");
        tx.commit().expect("commit");

        let p = web.row("p");
        assert_eq!(
            (p.applied_md.as_str(), p.version),
            ("high", SANITIZER_VERSION)
        );
        assert!(
            !p.content_md.contains("x.example"),
            "stamped high@current, so high rules ran: {:?}",
            p.content_md
        );
        assert!(
            web.section_ids_and_text("p")
                .iter()
                .all(|(_, text)| !text.contains("x.example"))
        );
    }
}
