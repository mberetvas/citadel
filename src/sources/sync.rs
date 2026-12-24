//! One Sync as one task, from claim to release.
//!
//! [`SourceLifecycle::start_sync`] spawns the task at once and hands back a [`SyncHandle`].
//! The task loads the Source, takes its Sync claim, runs the Sync and releases the claim;
//! it never waits on its caller, so dropping the handle neither cancels the Sync nor leaks
//! the claim.

use std::time::Instant;

use rusqlite::{Connection, TransactionBehavior};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::claim::ClaimGuard;
use super::replay;
use super::sync_run::SyncRun;
use super::{SourceLifecycle, Stage, SyncOutcome, blocking};
use crate::db::open_rw_db;
use crate::error::{Result, VaultError};
use crate::ingest::persist::{OnWritten, SyncPages, write_pages};
use crate::ingest::{SourceRecord, SyncSummary, load_source_by_id, load_source_by_name};

/// A Sync that holds its claim and has opened its Sync run.
struct Begun {
    source: SourceRecord,
    guard: ClaimGuard,
    run: SyncRun,
}

/// Which Source a Sync is for.
pub(super) enum Target {
    Name(String),
    /// A Source loaded earlier; it may have been removed since (`NotFound`).
    Record {
        id: i64,
        name: String,
    },
}

/// What the task tells its caller once it knows whether it holds the claim.
type ClaimReport = Result<bool>;

/// A Sync that was started. Dropping it does not stop the Sync.
#[derive(Debug)]
pub struct SyncHandle {
    claimed: oneshot::Receiver<ClaimReport>,
    task: JoinHandle<Result<SyncSummary>>,
}

/// A Sync that holds its claim and is running. Dropping it does not stop the Sync.
#[derive(Debug)]
pub struct RunningSync {
    task: JoinHandle<Result<SyncSummary>>,
}

impl SyncHandle {
    /// Wait until the Sync holds its claim: `None` when another Sync of the Source holds it
    /// and nothing was done.
    pub async fn claimed(self) -> Result<Option<RunningSync>> {
        match self.claimed.await {
            Ok(Ok(true)) => Ok(Some(RunningSync { task: self.task })),
            Ok(Ok(false)) => Ok(None),
            Ok(Err(err)) => Err(err),
            // The task ended without reporting: it panicked before the claim.
            Err(_) => match self.task.await {
                Err(err) => Err(task_failed(&err)),
                Ok(_) => Err(VaultError::Other(
                    "sync ended before taking its claim".into(),
                )),
            },
        }
    }

    /// Wait for the Sync to end.
    pub async fn finish(self) -> Result<SyncOutcome> {
        match self.claimed().await? {
            Some(running) => Ok(SyncOutcome::Synced(running.finish().await?)),
            None => Ok(SyncOutcome::AlreadySyncing),
        }
    }
}

impl RunningSync {
    /// Wait for the Sync to end.
    pub async fn finish(self) -> Result<SyncSummary> {
        self.task.await.map_err(|err| task_failed(&err))?
    }
}

fn task_failed(err: &tokio::task::JoinError) -> VaultError {
    VaultError::Other(format!("sync task failed: {err}"))
}

/// Spawn the Sync task now and return its handle.
pub(super) fn start(lifecycle: &SourceLifecycle, target: Target, prune: bool) -> SyncHandle {
    let (report, claimed) = oneshot::channel();
    let task = tokio::spawn(run(lifecycle.clone(), target, prune, report));
    SyncHandle { claimed, task }
}

/// Start a Sync of Source `source_id` with a claim the caller already holds, now, as its own
/// task; the guard moves into the task, so no other Sync can slip in between. The task opens
/// the Sync run without taking the claim again, and every error path releases the guard.
/// Dropping the returned handle does not stop the Sync. Must be called within a Tokio runtime.
pub(crate) fn start_with_claim(
    lifecycle: &SourceLifecycle,
    source_id: i64,
    prune: bool,
    guard: ClaimGuard,
) -> RunningSync {
    let lifecycle = lifecycle.clone();
    let task = tokio::spawn(async move {
        let begun = {
            let lifecycle = lifecycle.clone();
            blocking(move || {
                let conn = open_rw_db(&lifecycle.config.db_path())?;
                open_run(&conn, source_id, guard)
            })
            .await
        };
        // A failed open dropped the guard inside the hop, which releases it.
        drive(lifecycle, begun?, prune).await
    });
    RunningSync { task }
}

/// The whole Sync. Every step runs here, never in the caller's future.
async fn run(
    lifecycle: SourceLifecycle,
    target: Target,
    prune: bool,
    report: oneshot::Sender<ClaimReport>,
) -> Result<SyncSummary> {
    let begun = {
        let lifecycle = lifecycle.clone();
        blocking(move || begin(&lifecycle, target)).await
    };
    // A caller that went away no longer wants the report; the Sync goes on regardless. When
    // the Sync does not start, the report is the whole answer: the handle never reads the
    // task's own error below.
    let begun = match begun {
        Ok(Some(begun)) => {
            let _ = report.send(Ok(true));
            begun
        }
        Ok(None) => {
            let _ = report.send(Ok(false));
            return Err(VaultError::AlreadyRunning(
                "sync claim held elsewhere".into(),
            ));
        }
        Err(err) => {
            let message = err.to_string();
            let _ = report.send(Err(err));
            return Err(VaultError::Other(message));
        }
    };

    drive(lifecycle, begun, prune).await
}

/// Collect the pages of a Sync that holds its claim and opened its run, then finish it.
async fn drive(lifecycle: SourceLifecycle, begun: Begun, prune: bool) -> Result<SyncSummary> {
    let Begun { source, guard, run } = begun;
    // If the driver panics, unwinding drops the guard: it releases the claim, and the
    // release closes the open run as interrupted.
    let collected = lifecycle.driver.collect(source.clone(), prune).await;
    blocking(move || finish(&lifecycle, &source, run, guard, collected)).await
}

/// Write the pages and close the run (or record the failure), then release the claim. The
/// driver's own error, when it has one, is the Sync's error; the driver always hears how the
/// write went, even when it never started.
fn finish(
    lifecycle: &SourceLifecycle,
    source: &SourceRecord,
    run: SyncRun,
    guard: ClaimGuard,
    collected: Result<SyncPages>,
) -> Result<SyncSummary> {
    let (pages, report) = match collected {
        Ok(mut pages) => {
            let report = WriteReport::new(pages.on_written.take());
            (Ok(pages), report)
        }
        Err(err) => (Err(err), WriteReport::new(None)),
    };
    let db_path = lifecycle.config.db_path();
    lifecycle.probe.at(Stage::Finishing);
    // A crawl that stopped early is written and its run closed in the same transaction, so the
    // failure it returns is already recorded.
    let mut run_closed = false;
    let (result, conn) = match open_rw_db(&db_path) {
        Ok(mut conn) => {
            let result = pages
                .and_then(|pages| write(lifecycle, &mut conn, source, run, pages, report))
                .and_then(|written| match written {
                    Written::Synced(summary) => Ok(summary),
                    Written::Stopped(message) => {
                        run_closed = true;
                        Err(VaultError::Other(message))
                    }
                });
            (result, Some(conn))
        }
        Err(open_err) => {
            report.done(false);
            let err = match pages {
                Err(driver_err) => driver_err,
                Ok(_) => open_err,
            };
            // Try once more, on a fresh connection, to record the failure and release.
            lifecycle.probe.at(Stage::Recording);
            let conn = open_rw_db(&db_path)
                .map_err(|retry_err| {
                    tracing::warn!(source = %source.name, error = %retry_err, "failed to reopen the vault to record a failed sync");
                })
                .ok();
            (Err(err), conn)
        }
    };
    match conn {
        Some(conn) => {
            if let (Err(err), false) = (&result, run_closed)
                && let Err(record_err) = run.fail(&conn, &err.to_string())
            {
                tracing::warn!(source = %source.name, error = %record_err, "failed to record sync failure");
            }
            sweep(source, &conn, &guard);
            if let Err(err) = guard.release(&conn) {
                tracing::warn!(source = %source.name, error = %err, "failed to release sync claim");
            }
        }
        None => {
            // Nothing could be recorded: log the Sync's error; the dropped guard retries the
            // release (and closes the run as interrupted) in the background.
            if let Err(err) = &result {
                tracing::warn!(source = %source.name, error = %err, "sync failed and could not be recorded");
            }
            drop(guard);
        }
    }
    result
}

/// Before the claim is released, re-sanitize offline any stored page still behind the
/// Source's level or the sanitizer version: pages a Cut-off Sync never reached, Stale pages,
/// and, after a failed Sync, every stored page. Whether the Sync succeeded or not; a failed
/// sweep is logged and never replaces the Sync's own outcome.
fn sweep(source: &SourceRecord, conn: &Connection, guard: &ClaimGuard) {
    let swept = replay::has_replayable(conn, source).and_then(|replayable| {
        if replayable {
            replay::resanitize_stored_with_claim(conn, source, guard, None)
        } else {
            Ok(0)
        }
    });
    match swept {
        Ok(0) => {}
        Ok(replayed) => {
            tracing::info!(source = %source.name, replayed, "re-sanitized stored pages the sync left behind");
        }
        Err(err) => {
            tracing::warn!(source = %source.name, error = %err, "failed to re-sanitize stored pages after the sync");
        }
    }
}

/// How a successful page write closed the run.
enum Written {
    /// The run closed as `'ok'`.
    Synced(SyncSummary),
    /// The crawl stopped early: the run closed as `'error'` with this message.
    Stopped(String),
}

/// Write the pages and close the run in one transaction (as `'ok'`, or as `'error'` when the
/// crawl stopped early), then tell the driver how the write went.
fn write(
    lifecycle: &SourceLifecycle,
    conn: &mut Connection,
    source: &SourceRecord,
    run: SyncRun,
    mut pages: SyncPages,
    report: WriteReport,
) -> Result<Written> {
    lifecycle.probe.at(Stage::Writing);
    let report = report.started();
    let stopped_early = pages.stopped_early.take();
    // The write reads before it writes. Taking the write lock up front makes parallel Syncs wait
    // for each other (`busy_timeout`); SQLite refuses a later upgrade at once, as "locked".
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate);
    let written = tx.map_err(VaultError::from).and_then(|tx| {
        let summary = write_pages(
            &tx,
            source.id,
            &source.name,
            source.kind,
            source.safety_level,
            pages,
        )?;
        tracing::info!(
            source = %source.name,
            safety_level = %source.safety_level,
            pages_added = summary.pages_added,
            pages_updated = summary.pages_updated,
            pages_unchanged = summary.pages_unchanged,
            pages_failed = summary.pages_failed,
            pages_with_strips = summary.pages_with_strips,
            new_safety_signals = summary.new_safety_signals,
            "sync pages written"
        );
        let written = match stopped_early {
            None => {
                run.succeed(&tx, &summary)?;
                Written::Synced(summary)
            }
            Some(message) => {
                run.stop(&tx, &summary, &message)?;
                Written::Stopped(message)
            }
        };
        tx.commit()?;
        Ok(written)
    });
    report.done(written.is_ok());
    written
}

/// Delivers a driver's `on_written` report exactly once. Dropped unreported (a panic while
/// writing), it reports a failed write.
struct WriteReport {
    on_written: Option<OnWritten>,
    started: Instant,
}

impl WriteReport {
    fn new(on_written: Option<OnWritten>) -> Self {
        Self {
            on_written,
            started: Instant::now(),
        }
    }

    /// Time the write from now.
    fn started(mut self) -> Self {
        self.started = Instant::now();
        self
    }

    fn done(mut self, ok: bool) {
        if let Some(on_written) = self.on_written.take() {
            on_written(ok, self.started.elapsed());
        }
    }
}

impl Drop for WriteReport {
    fn drop(&mut self) {
        if let Some(on_written) = self.on_written.take() {
            on_written(false, self.started.elapsed());
        }
    }
}

/// Load the Source, take its claim and open its Sync run, in one blocking hop. The guard is
/// built here, next to the row it guards, so no await separates them.
fn begin(lifecycle: &SourceLifecycle, target: Target) -> Result<Option<Begun>> {
    let db_path = lifecycle.config.db_path();
    // A missing vault has no Sources: report that instead of creating an empty vault.
    if !db_path.exists() {
        let name = match &target {
            Target::Name(name) | Target::Record { name, .. } => name,
        };
        return Err(VaultError::NotFound(format!("source '{name}' not found")));
    }
    match target {
        Target::Name(name) => {
            let conn = open_rw_db(&db_path)?;
            let id = load_source_by_name(&conn, &name)?.id;
            begin_on(lifecycle, &conn, id)
        }
        Target::Record { id, name } => {
            let conn = open_rw_db(&db_path)?;
            let exists: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM sources WHERE id = ?1)",
                [id],
                |r| r.get(0),
            )?;
            if !exists {
                return Err(VaultError::NotFound(format!("source '{name}' not found")));
            }
            begin_on(lifecycle, &conn, id)
        }
    }
}

fn begin_on(lifecycle: &SourceLifecycle, conn: &Connection, id: i64) -> Result<Option<Begun>> {
    lifecycle.probe.at(Stage::Loaded);
    let Some(guard) = ClaimGuard::acquire(conn, lifecycle.config.db_path(), id, &lifecycle.claims)?
    else {
        return Ok(None);
    };
    lifecycle.probe.at(Stage::Claimed);
    open_run(conn, id, guard).map(Some)
}

/// With the claim held: reload the Source so the Sync uses its current settings, then open
/// the run. On an error the claim is released here, before the caller hears of it.
fn open_run(conn: &Connection, id: i64, guard: ClaimGuard) -> Result<Begun> {
    let opened = load_source_by_id(conn, id)
        .and_then(|source| SyncRun::open(conn, id).map(|run| (source, run)));
    match opened {
        Ok((source, run)) => Ok(Begun { source, guard, run }),
        Err(err) => {
            if let Err(release_err) = guard.release(conn) {
                tracing::warn!(source_id = id, error = %release_err, "failed to release sync claim");
            }
            Err(err)
        }
    }
}
