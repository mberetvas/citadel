pub mod info;
pub mod service;
pub mod supervision;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use notify::RecursiveMode;
use notify_debouncer_mini::{DebounceEventResult, new_debouncer};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::clock::current_unix_secs;
use crate::config::VaultConfig;
use crate::db::open_rw_db;
use crate::error::{Result, VaultError};
use crate::ingest::local::{canonicalize_local_dir, is_indexed_path, linked_targets};
use crate::ingest::{self, SourceKind, SourceRecord, SyncSummary};
use crate::shutdown::until_signal;
use crate::sources::{SourceLifecycle, SyncOutcome, with_background_replay};

use info::{DaemonInfo, DaemonInfoGuard};

pub use service::{
    LAUNCHD_LABEL, SYSTEMD_SERVICE_NAME, generate_launchd_plist, generate_systemd_unit,
    install_service, uninstall_service,
};

/// Default web scheduler tick interval (60 seconds).
pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(60);
/// Default maximum concurrent web source syncs.
pub const DEFAULT_MAX_CONCURRENT_SYNCS: usize = 2;
/// Default maximum random jitter (in seconds) before starting a scheduled web sync.
pub const DEFAULT_MAX_JITTER_SECS: u64 = 30;
/// Default file watcher debounce window (2 seconds).
pub const DEFAULT_WATCHER_DEBOUNCE: Duration = Duration::from_secs(2);
/// Interval at which the watcher refreshes the list of registered local sources.
const WATCHER_SOURCE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Current liveness state of the background daemon for a given vault directory.
///
/// The daemon holds an exclusive lock: on `daemon.pid` itself on Unix, and on `daemon.lock`
/// beside it on Windows, where a locked file cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStatus {
    /// A daemon holds the lock. The PID is the recorded one, or 0 if none can be read.
    Running(u32),
    /// No `daemon.pid` file exists and nobody holds the lock.
    Stopped,
    /// `daemon.pid` exists on disk, but no live process holds the lock.
    Stale,
}

/// Exclusive advisory lock for single-instance enforcement, with the holder's PID in
/// `daemon.pid`.
#[derive(Debug)]
pub struct PidLock {
    path: PathBuf,
    _file: File,
}

impl PidLock {
    /// Acquire the daemon lock for the pid file `path` and record the current process PID.
    pub fn acquire(path: &Path) -> Result<Self> {
        Self::acquire_as(path, std::process::id())
    }

    /// [`Self::acquire`], recording `pid`.
    pub(crate) fn acquire_as(path: &Path, pid: u32) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        Ok(Self {
            path: path.to_path_buf(),
            _file: lock_and_record(path, pid)?,
        })
    }

    /// Path of the PID file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        // Runs before `_file` is closed, so the pid file goes while the lock is still held.
        let _ = fs::remove_file(&self.path);
    }
}

/// Open `path`, creating it if missing, and lock it; `None` if another process holds it.
fn lock_file(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;

    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(VaultError::Io(err)),
    }
}

/// `lockfile` is the file the running daemon holds its lock on.
fn already_running(pid: Option<u32>, lockfile: &Path) -> VaultError {
    let lockfile = lockfile.display();
    VaultError::AlreadyRunning(match pid {
        Some(pid) => format!("daemon is already running (pid {pid}, lockfile {lockfile})"),
        None => format!("daemon is already running (lockfile {lockfile})"),
    })
}

/// Lock the pid file and write `pid` into it; the returned file holds the lock.
#[cfg(not(windows))]
fn lock_and_record(path: &Path, pid: u32) -> Result<File> {
    use std::io::{Seek, SeekFrom, Write};

    let Some(mut file) = lock_file(path)? else {
        return Err(already_running(read_pid_from_path(path), path));
    };
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{pid}")?;
    file.flush()?;
    let _ = file.sync_data();
    Ok(file)
}

/// Lock `daemon.lock`, which is never deleted, and write `pid` into the pid file; the
/// returned file holds the lock.
#[cfg(windows)]
fn lock_and_record(path: &Path, pid: u32) -> Result<File> {
    let lock_path = path.with_extension("lock");
    let Some(lock) = lock_file(&lock_path)? else {
        return Err(already_running(read_pid_from_path(path), &lock_path));
    };
    // A daemon up to 0.12.1 locks the pid file itself; only `daemon.json` then names it.
    if is_locked(path)? {
        let info = info::read_daemon_info(&path.with_file_name("daemon.json"));
        return Err(already_running(info.map(|info| info.pid), path));
    }
    fs::write(path, format!("{pid}\n"))?;
    Ok(lock)
}

/// Whether another handle holds a lock on `path`, found by reading one byte of it, so it
/// never gets in the way of a daemon that takes the lock at that moment. A missing file is
/// free.
#[cfg(windows)]
fn is_locked(path: &Path) -> std::io::Result<bool> {
    const ERROR_LOCK_VIOLATION: i32 = 33;

    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    match std::io::Read::read(&mut file, &mut [0]) {
        Ok(_) => Ok(false),
        Err(err) if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) => Ok(true),
        Err(err) => Err(err),
    }
}

#[cfg(not(windows))]
fn read_pid_from_file(file: &mut File) -> Option<u32> {
    use std::io::{Read, Seek, SeekFrom};

    let mut contents = String::new();
    let _ = file.seek(SeekFrom::Start(0));
    file.read_to_string(&mut contents).ok()?;
    contents.trim().parse::<u32>().ok()
}

fn read_pid_from_path(path: &Path) -> Option<u32> {
    let contents = fs::read_to_string(path).ok()?;
    contents.trim().parse::<u32>().ok()
}

/// Inspect the status of the background daemon for `config`.
#[cfg(not(windows))]
pub fn daemon_status(config: &VaultConfig) -> Result<DaemonStatus> {
    let pid_path = config.pid_path();
    if !pid_path.exists() {
        return Ok(DaemonStatus::Stopped);
    }

    // Read-only: status must work on a pid file it may not write (flock needs no write access).
    let mut file = match OpenOptions::new().read(true).open(&pid_path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DaemonStatus::Stopped);
        }
        Err(err) => return Err(VaultError::Io(err)),
    };

    match file.try_lock() {
        Ok(()) => Ok(DaemonStatus::Stale),
        Err(TryLockError::WouldBlock) => {
            let pid = read_pid_from_file(&mut file).unwrap_or(0);
            Ok(DaemonStatus::Running(pid))
        }
        Err(TryLockError::Error(err)) => Err(VaultError::Io(err)),
    }
}

/// Inspect the status of the background daemon for `config`. Only reads.
#[cfg(windows)]
pub fn daemon_status(config: &VaultConfig) -> Result<DaemonStatus> {
    let pid_path = config.pid_path();
    // Before the locks are looked at: a daemon that starts right after writes this file, and
    // must not read as `Stale`.
    let left_behind = pid_path.exists();
    if is_locked(&pid_path.with_extension("lock"))? {
        let pid = read_pid_from_path(&pid_path).unwrap_or(0);
        return Ok(DaemonStatus::Running(pid));
    }
    // A daemon up to 0.12.1 locks the pid file itself; only `daemon.json` then names it.
    if is_locked(&pid_path)? {
        let pid = info::read_daemon_info(&config.daemon_info_path()).map_or(0, |info| info.pid);
        return Ok(DaemonStatus::Running(pid));
    }
    Ok(if left_behind {
        DaemonStatus::Stale
    } else {
        DaemonStatus::Stopped
    })
}

/// Write `daemon.json` for this process. It only feeds `citadel doctor`, so a
/// failure is logged and the daemon runs on without it. Keep the returned guard
/// alive for the daemon's lifetime: dropping it removes the file.
fn write_daemon_info_best_effort(path: &Path) -> Option<DaemonInfoGuard> {
    match DaemonInfo::for_current_process().and_then(|info| DaemonInfoGuard::write(path, &info)) {
        Ok(guard) => Some(guard),
        Err(err) => {
            tracing::warn!(error = %err, "could not write daemon.json; continuing without it");
            None
        }
    }
}

/// Run the daemon in this process, blocking until `SIGINT`/`SIGTERM`. To start it in the
/// background, use [`supervision::Supervision::start`].
pub fn run_daemon(config: &VaultConfig) -> Result<()> {
    config.ensure_data_dir()?;
    let _lock = PidLock::acquire(&config.pid_path())?;
    let _info = write_daemon_info_best_effort(&config.daemon_info_path());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| VaultError::Other(format!("failed to build tokio runtime: {err}")))?;
    rt.block_on(run_daemon_foreground(config.clone()))
}

/// Run the scheduler and local folder watcher concurrently until `SIGINT` or `SIGTERM`.
pub async fn run_daemon_foreground(config: VaultConfig) -> Result<()> {
    until_signal(|cancel| run_daemon_until(config, cancel)).await
}

/// Run the daemon's tasks until `cancel`: open (and migrate) `vault.db` first, then the
/// one-pass background safety replay next to the scheduler and the folder watcher. The
/// replay is cancelled with them and joined for at most 2 s.
pub async fn run_daemon_until(config: VaultConfig, cancel: CancellationToken) -> Result<()> {
    let db_config = config.clone();
    tokio::task::spawn_blocking(move || {
        db_config.ensure_data_dir()?;
        open_rw_db(&db_config.db_path()).map(drop)
    })
    .await
    .map_err(|err| VaultError::Other(format!("vault open task failed: {err}")))??;

    let tasks = async {
        tokio::join!(
            run_scheduler(config.clone(), cancel.clone()),
            run_watcher(config.clone(), cancel.clone()),
        )
    };
    let (sched_res, watch_res) = with_background_replay(&config, &cancel, tasks).await;

    sched_res?;
    watch_res?;
    Ok(())
}

/// Run the background web refresh scheduler with default cadence (60s tick, concurrency 2, 0–30s jitter).
pub async fn run_scheduler(config: VaultConfig, cancel: CancellationToken) -> Result<()> {
    run_scheduler_with_options(
        config,
        DEFAULT_SCHEDULER_TICK,
        DEFAULT_MAX_CONCURRENT_SYNCS,
        DEFAULT_MAX_JITTER_SECS,
        cancel,
    )
    .await
}

/// Run the web refresh scheduler with configurable tick interval, concurrency bound, and jitter.
pub async fn run_scheduler_with_options(
    config: VaultConfig,
    tick_interval: Duration,
    max_concurrency: usize,
    max_jitter_secs: u64,
    cancel: CancellationToken,
) -> Result<()> {
    let semaphore = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let lifecycle = SourceLifecycle::new(config.clone());
    // Sources this scheduler has already queued, so each tick does not queue them again.
    // This is not exclusion: the Sync claim, taken once a slot is free, decides who syncs.
    let queued: Arc<std::sync::Mutex<HashSet<i64>>> = Arc::default();
    let mut tasks: JoinSet<()> = JoinSet::new();

    let mut ticker = tokio::time::interval(tick_interval.max(Duration::from_millis(10)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                break;
            }
            _ = ticker.tick() => {
                // Reap any finished sync tasks to keep memory bounded.
                while tasks.try_join_next().is_some() {}

                let due_sources = match load_due_web_sources(&config) {
                    Ok(sources) => sources,
                    Err(err) => {
                        tracing::warn!(error = %err, "scheduler failed to query due web sources");
                        continue;
                    }
                };

                for source in due_sources {
                    if cancel.is_cancelled() {
                        break;
                    }
                    if !queued.lock().map(|mut q| q.insert(source.id)).unwrap_or(false) {
                        continue;
                    }

                    let sem = Arc::clone(&semaphore);
                    let task_cancel = cancel.clone();
                    let lifecycle = lifecycle.clone();
                    let queued = Arc::clone(&queued);

                    tasks.spawn(async move {
                        scheduled_sync(&lifecycle, source.clone(), &sem, max_jitter_secs, &task_cancel).await;
                        if let Ok(mut q) = queued.lock() {
                            q.remove(&source.id);
                        }
                    });
                }
            }
        }
    }

    // Drain in-flight tasks so any active SQLite transactions finish cleanly.
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// Wait for a free slot and the jitter delay, then claim and sync one due Source.
/// Claiming only now means a Source waiting in the queue is not reported as syncing.
async fn scheduled_sync(
    lifecycle: &SourceLifecycle,
    source: SourceRecord,
    semaphore: &Arc<Semaphore>,
    max_jitter_secs: u64,
    cancel: &CancellationToken,
) {
    let permit = tokio::select! {
        _ = cancel.cancelled() => None,
        acquired = Arc::clone(semaphore).acquire_owned() => acquired.ok(),
    };
    let Some(_permit) = permit else {
        return;
    };

    let jitter = compute_jitter(max_jitter_secs, source.id);
    if !jitter.is_zero() {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(jitter) => {}
        }
    }
    if cancel.is_cancelled() {
        return;
    }

    let name = source.name.clone();
    let origin = source.origin.clone();
    let running = match lifecycle.start_sync_record(source, false).claimed().await {
        Ok(Some(running)) => running,
        Ok(None) => {
            tracing::debug!(source = %name, "skipped: already syncing");
            return;
        }
        Err(err) => {
            tracing::warn!(source = %name, error = %err, "scheduler failed to claim source");
            return;
        }
    };
    tracing::info!(source = %name, origin = %origin, "starting scheduled web sync");
    // Waiting for the end keeps the semaphore permit until the Sync finishes.
    match running.finish().await {
        Ok(summary) => log_sync_summary(&summary, "scheduled web sync complete"),
        Err(err) => {
            tracing::warn!(source = %name, error = %err, "scheduled web sync failed");
        }
    }
}

/// Log a finished Sync with its safety fields: `INFO`, or `WARN` when the Origin served new
/// content the policy strips (`new_safety_signals > 0`). The level logged is the one the
/// Sync ran at (`summary.safety_level`), never a caller's possibly stale Source snapshot.
fn log_sync_summary(summary: &SyncSummary, message: &str) {
    macro_rules! summary_event {
        ($log:ident) => {
            tracing::$log!(
                source = %summary.source_name,
                added = summary.pages_added,
                updated = summary.pages_updated,
                unchanged = summary.pages_unchanged,
                stale = summary.pages_stale,
                failed = summary.pages_failed,
                safety_level = summary.safety_level.as_str(),
                pages_with_strips = summary.pages_with_strips,
                new_safety_signals = summary.new_safety_signals,
                "{message}"
            )
        };
    }
    if summary.new_safety_signals > 0 {
        summary_event!(warn);
    } else {
        summary_event!(info);
    }
    for line in sync_warning_lines(summary) {
        tracing::warn!("{line}");
    }
}

/// One log line per warning in a Sync summary, each starting with the Source name.
fn sync_warning_lines(summary: &SyncSummary) -> Vec<String> {
    summary
        .warnings
        .iter()
        .map(|warning| format!("{}: {warning}", summary.source_name))
        .collect()
}

fn load_due_web_sources(config: &VaultConfig) -> Result<Vec<SourceRecord>> {
    ingest::due_web_sources(config, current_unix_secs())
}

fn compute_jitter(max_jitter_secs: u64, source_id: i64) -> Duration {
    if max_jitter_secs == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let mix = nanos ^ (source_id.unsigned_abs().wrapping_mul(2_654_435_761));
    Duration::from_secs(mix % (max_jitter_secs + 1))
}

/// Run the local Markdown folder watcher with the default 2-second debounce window.
pub async fn run_watcher(config: VaultConfig, cancel: CancellationToken) -> Result<()> {
    run_watcher_with_debounce(config, DEFAULT_WATCHER_DEBOUNCE, cancel).await
}

/// Run the local Markdown folder watcher with a custom debounce duration.
pub async fn run_watcher_with_debounce(
    config: VaultConfig,
    debounce: Duration,
    cancel: CancellationToken,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<DebounceEventResult>();
    let mut debouncer = new_debouncer(debounce, move |res: DebounceEventResult| {
        let _ = tx.send(res);
    })
    .map_err(|err| VaultError::Other(format!("failed to initialize file watcher: {err}")))?;

    let lifecycle = SourceLifecycle::new(config.clone());
    let mut watched_roots: HashMap<PathBuf, SourceRecord> = HashMap::new();
    refresh_watched_local_sources(&config, &mut debouncer, &mut watched_roots);
    // Sources that changed while another Sync held their claim; each gets one follow-up.
    let mut dirty: HashSet<i64> = HashSet::new();

    let mut refresh_ticker = tokio::time::interval(WATCHER_SOURCE_REFRESH_INTERVAL);
    refresh_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate initial tick since we already loaded sources above.
    refresh_ticker.tick().await;

    let mut retry_ticker = tokio::time::interval(debounce.max(Duration::from_millis(10)));
    retry_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                break;
            }
            _ = refresh_ticker.tick() => {
                refresh_watched_local_sources(&config, &mut debouncer, &mut watched_roots);
                dirty.retain(|id| watched_roots.values().any(|s| s.id == *id));
            }
            _ = retry_ticker.tick(), if !dirty.is_empty() => {
                let pending: Vec<i64> = dirty.iter().copied().collect();
                for source_id in pending {
                    if watcher_sync(&lifecycle, &watched_roots, source_id).await {
                        dirty.remove(&source_id);
                    }
                }
            }
            maybe_res = rx.recv() => {
                let Some(event_res) = maybe_res else {
                    break;
                };
                match event_res {
                    Ok(events) => {
                        for source_id in match_affected_sources(&events, &watched_roots) {
                            if !watcher_sync(&lifecycle, &watched_roots, source_id).await {
                                dirty.insert(source_id);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "file watcher reported error");
                    }
                }
            }
        }
    }

    drop(debouncer);
    Ok(())
}

/// Sync one watched Source. Returns `false` when another Sync holds its claim, so the
/// caller can queue one follow-up pass.
async fn watcher_sync(
    lifecycle: &SourceLifecycle,
    watched_roots: &HashMap<PathBuf, SourceRecord>,
    source_id: i64,
) -> bool {
    let Some(name) = watched_roots
        .values()
        .find(|s| s.id == source_id)
        .map(|s| s.name.clone())
    else {
        return true;
    };
    match lifecycle.sync(&name, false).await {
        Ok(SyncOutcome::Synced(summary)) => {
            log_sync_summary(&summary, "watcher re-indexed local source");
            true
        }
        Ok(SyncOutcome::AlreadySyncing) => {
            tracing::debug!(source = %name, "already syncing; queued a follow-up pass");
            false
        }
        Err(err) => {
            tracing::warn!(source = %name, error = %err, "watcher local sync failed");
            true
        }
    }
}

fn load_local_sources(config: &VaultConfig) -> Result<Vec<SourceRecord>> {
    let mut sources = ingest::all_sources(config)?;
    sources.retain(|source| source.kind == SourceKind::Local);
    // Watch in id order, as before the read module (all_sources is by name).
    sources.sort_by_key(|source| source.id);
    Ok(sources)
}

fn refresh_watched_local_sources(
    config: &VaultConfig,
    debouncer: &mut notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>,
    watched_roots: &mut HashMap<PathBuf, SourceRecord>,
) {
    let sources = match load_local_sources(config) {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(error = %err, "watcher failed to load local sources");
            return;
        }
    };

    let mut desired: HashMap<PathBuf, SourceRecord> = HashMap::new();
    for source in sources {
        match canonicalize_local_dir(Path::new(&source.origin)) {
            Ok(canon) => {
                desired.insert(canon, source);
            }
            Err(err) => {
                tracing::warn!(
                    source = %source.name,
                    origin = %source.origin,
                    error = %err,
                    "skipping unavailable local source directory in watcher"
                );
            }
        }
    }

    // Unwatch directories that are no longer registered.
    let stale_roots: Vec<PathBuf> = watched_roots
        .keys()
        .filter(|path| !desired.contains_key(*path))
        .cloned()
        .collect();
    for path in stale_roots {
        let _ = debouncer.watcher().unwatch(&path);
        watched_roots.remove(&path);
    }

    // Watch newly registered directories and keep SourceRecord metadata fresh.
    for (path, source) in desired {
        if !watched_roots.contains_key(&path) {
            if let Err(err) = debouncer.watcher().watch(&path, RecursiveMode::Recursive) {
                tracing::warn!(
                    source = %source.name,
                    path = %path.display(),
                    error = %err,
                    "failed to register directory with file watcher"
                );
                continue;
            }
            tracing::debug!(source = %source.name, path = %path.display(), "watching local source");
        }
        watched_roots.insert(path, source);
    }
}

/// The Sources whose Pages the changed paths can belong to: Markdown below the root as the
/// walk sees it, by its own name or behind a symlink the walk follows.
fn match_affected_sources(
    events: &[notify_debouncer_mini::DebouncedEvent],
    watched_roots: &HashMap<PathBuf, SourceRecord>,
) -> Vec<i64> {
    let changed: HashSet<PathBuf> = events
        .iter()
        .flat_map(|event| real_paths(&event.path))
        .collect();
    let mut ids: Vec<i64> = watched_roots
        .iter()
        .filter(|(root, _)| {
            let below_root: Vec<&PathBuf> = changed
                .iter()
                .filter(|path| path.starts_with(root))
                .collect();
            // The links are only looked up for a change that nothing simpler explains.
            below_root.iter().any(|path| is_indexed_below(path, root))
                || !below_root.is_empty() && {
                    let targets = linked_targets(root);
                    below_root.iter().any(|path| {
                        targets.iter().any(|target| {
                            is_indexed_below(path, target) || *path == target && !path.is_dir()
                        })
                    })
                }
        })
        .map(|(_, source)| source.id)
        .collect();
    ids.sort_unstable();
    ids
}

fn is_indexed_below(path: &Path, dir: &Path) -> bool {
    path.strip_prefix(dir).is_ok_and(is_indexed_path)
}

/// Where a changed `path` really is: with every symlink resolved, and, since a change can be
/// to a link itself, with only those of its folder resolved. A path that is gone stays as
/// reported as far as nothing of it is left.
fn real_paths(path: &Path) -> Vec<PathBuf> {
    let itself = match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    };
    let mut paths: Vec<PathBuf> = fs::canonicalize(path).into_iter().collect();
    if !paths.contains(&itself) {
        paths.push(itself);
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_rw_db;
    use crate::error::VaultError;
    use crate::ingest::SafetyLevel;
    use crate::sources::{AddSourceParams, SourceLifecycle};
    use tempfile::tempdir;

    fn summary_with_warnings(warnings: Vec<String>) -> SyncSummary {
        SyncSummary {
            source_name: "dlthub".to_string(),
            warnings,
            ..Default::default()
        }
    }

    #[test]
    fn sync_warning_lines_name_the_source() {
        assert!(sync_warning_lines(&summary_with_warnings(Vec::new())).is_empty());

        let lines = sync_warning_lines(&summary_with_warnings(vec![
            "first warning".to_string(),
            "second warning".to_string(),
        ]));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("dlthub") && lines[0].contains("first warning"));
        assert!(lines[1].starts_with("dlthub") && lines[1].contains("second warning"));
    }

    #[test]
    fn daemon_info_write_failure_is_not_fatal() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("missing-dir").join("daemon.json");
        assert!(write_daemon_info_best_effort(&path).is_none());
        let ok_path = dir.path().join("daemon.json");
        let guard = write_daemon_info_best_effort(&ok_path);
        assert!(guard.is_some() && ok_path.exists());
        drop(guard);
        assert!(!ok_path.exists());
    }

    #[test]
    fn pid_lock_prevents_second_instance() {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path().join("nested"));
        let pid_path = config.pid_path();

        assert_eq!(
            daemon_status(&config).expect("stopped status"),
            DaemonStatus::Stopped
        );

        let lock = PidLock::acquire(&pid_path).expect("first lock should succeed");
        assert!(pid_path.exists());
        let recorded = std::fs::read_to_string(&pid_path).expect("read pid file");
        assert_eq!(recorded.trim(), std::process::id().to_string());
        assert_eq!(
            daemon_status(&config).expect("running status"),
            DaemonStatus::Running(std::process::id())
        );

        let err = PidLock::acquire(&pid_path).expect_err("second lock must fail");
        assert!(
            matches!(err, VaultError::AlreadyRunning(ref msg) if msg.contains(&std::process::id().to_string())),
            "expected AlreadyRunning mentioning PID, got: {err:?}"
        );

        let holder = if cfg!(windows) {
            "daemon.lock"
        } else {
            "daemon.pid"
        };
        assert!(err.to_string().contains(holder), "{err}");

        drop(lock);
        assert!(!pid_path.exists(), "daemon.pid should be removed on drop");
        assert_eq!(
            daemon_status(&config).expect("stopped after drop"),
            DaemonStatus::Stopped
        );

        // Write a stale unlocked pid file and verify DaemonStatus::Stale
        std::fs::write(&pid_path, "999999\n").expect("write stale pid");
        assert_eq!(
            daemon_status(&config).expect("stale status"),
            DaemonStatus::Stale
        );

        let reacquired = PidLock::acquire(&pid_path).expect("lock should succeed over stale file");
        drop(reacquired);
    }

    #[test]
    fn looking_at_the_status_creates_nothing() {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        assert_eq!(
            daemon_status(&config).expect("status"),
            DaemonStatus::Stopped
        );
        assert_eq!(fs::read_dir(dir.path()).expect("read dir").count(), 0);
    }

    /// Up to 0.12.1 the daemon locked `daemon.pid` itself, so nobody else could read it.
    #[cfg(windows)]
    #[test]
    fn a_daemon_of_an_older_version_still_counts() {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        let pid_path = config.pid_path();
        fs::write(&pid_path, "4321\n").expect("write pid");
        let old = File::open(&pid_path).expect("open pid file");
        old.try_lock().expect("lock pid file");

        let status = || daemon_status(&config).expect("status");
        assert_eq!(status(), DaemonStatus::Running(0));
        let info = DaemonInfo {
            pid: 4321,
            version: "0.12.1".to_string(),
            exe: PathBuf::from("citadel.exe"),
            exe_mtime_secs: None,
            started_at: "2026-11-25T00:00:00Z".to_string(),
        };
        let _info = DaemonInfoGuard::write(&config.daemon_info_path(), &info).expect("daemon.json");
        assert_eq!(status(), DaemonStatus::Running(4321));

        let err = PidLock::acquire(&pid_path).expect_err("the old daemon runs");
        assert!(matches!(err, VaultError::AlreadyRunning(_)), "{err:?}");
        let text = err.to_string();
        assert!(
            text.contains("pid 4321") && text.contains("daemon.pid"),
            "{text}"
        );
        drop(old);
        PidLock::acquire(&pid_path).expect("lock once the old daemon is gone");
    }

    #[cfg(windows)]
    #[test]
    fn the_lock_file_stays_when_the_pid_file_goes() {
        let dir = tempdir().expect("tempdir");
        let config = VaultConfig::new(dir.path());
        drop(PidLock::acquire(&config.pid_path()).expect("lock"));
        assert!(!config.pid_path().exists());
        assert!(dir.path().join("daemon.lock").exists());
        assert_eq!(
            daemon_status(&config).expect("status"),
            DaemonStatus::Stopped
        );
    }

    #[tokio::test]
    async fn local_watcher_reindexes_modified_markdown_file() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        let md_path = docs_dir.path().join("guide.md");
        std::fs::write(&md_path, "# Guide\n\nInitial version.\n").expect("write initial md");

        let config = VaultConfig::new(vault_dir.path());
        SourceLifecycle::new(config.clone())
            .add(
                AddSourceParams {
                    origin: docs_dir.path().to_string_lossy().into_owned(),
                    name: Some("watched-docs".to_string()),
                    ..Default::default()
                },
                true,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("add should succeed");

        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        let initial_hash: String = conn
            .query_row(
                "SELECT content_hash FROM pages WHERE uri = 'guide.md'",
                [],
                |r| r.get(0),
            )
            .expect("initial hash");
        drop(conn);

        let cancel = CancellationToken::new();
        let watcher_handle = tokio::spawn(run_watcher_with_debounce(
            config.clone(),
            Duration::from_millis(150),
            cancel.clone(),
        ));

        // Give watcher a brief moment to register the directory.
        tokio::time::sleep(Duration::from_millis(200)).await;

        std::fs::write(
            &md_path,
            "# Guide\n\nUpdated version with new watcher content.\n",
        )
        .expect("update md");

        // Poll up to 4 seconds for the debounced re-index to complete.
        let mut updated_hash = initial_hash.clone();
        let mut revision_count: i64 = 0;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
            updated_hash = conn
                .query_row(
                    "SELECT content_hash FROM pages WHERE uri = 'guide.md'",
                    [],
                    |r| r.get(0),
                )
                .expect("query updated hash");
            revision_count = conn
                .query_row("SELECT COUNT(*) FROM page_revisions", [], |r| r.get(0))
                .expect("query revisions");
            if updated_hash != initial_hash && revision_count > 0 {
                break;
            }
        }

        cancel.cancel();
        watcher_handle
            .await
            .expect("watcher task join")
            .expect("watcher clean shutdown");

        assert_ne!(
            updated_hash, initial_hash,
            "content_hash should change after file edit"
        );
        assert_eq!(
            revision_count, 1,
            "page_revisions should record the change diff"
        );
    }

    /// A folder whose Markdown is reached through links: `docs` to a hidden folder, `a.md`
    /// to a file with another ending, `out` to a folder outside and `out.md` to a file there.
    /// The links to files are made on Unix only: Windows needs a right for them.
    fn linked_folder(outside: &Path) -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().expect("docs tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical root");
        fs::create_dir_all(root.join(".store/docs/.git")).expect("store");
        fs::write(root.join(".store/docs/guide.md"), "# Guide\n\nFirst.\n").expect("guide");
        fs::write(root.join(".store/loose.md"), "# Loose\n").expect("loose");
        fs::write(root.join("notes.txt"), "# Notes\n\nFirst.\n").expect("notes");
        fs::write(outside.join("secret.md"), "# Secret\n").expect("secret");
        crate::testing::link_dir(&root.join(".store/docs"), &root.join("docs"));
        crate::testing::link_dir(outside, &root.join("out"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("notes.txt"), root.join("a.md")).expect("file link");
            symlink(outside.join("secret.md"), root.join("out.md")).expect("outside file link");
        }
        (dir, root)
    }

    #[test]
    fn an_edit_behind_a_symlink_inside_the_root_affects_its_source() {
        let outside = tempdir().expect("outside tempdir");
        let outside = fs::canonicalize(outside.path()).expect("canonical outside");
        let (_dir, root) = linked_folder(&outside);
        let source = SourceRecord {
            id: 7,
            name: "linked".to_string(),
            kind: SourceKind::Local,
            origin: root.to_string_lossy().into_owned(),
            tags: Vec::new(),
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            max_pages: 0,
            max_depth: 0,
            render_js: false,
            refresh_interval_secs: 0,
            status: "ok".to_string(),
            last_synced_at: None,
            last_error: None,
            created_at: String::new(),
            safety_level: SafetyLevel::Low,
        };
        let watched = HashMap::from([(root.clone(), source)]);
        let affected = |path: PathBuf| {
            let event = notify_debouncer_mini::DebouncedEvent {
                path,
                kind: notify_debouncer_mini::DebouncedEventKind::Any,
            };
            !match_affected_sources(&[event], &watched).is_empty()
        };
        // FSEvents names the real path, inotify the way it came to it.
        for path in [
            ".store/docs/guide.md",
            "docs/guide.md",
            ".store/docs/deleted.md",
        ] {
            assert!(affected(root.join(path)), "{path}");
        }
        #[cfg(unix)]
        for path in ["notes.txt", "a.md"] {
            assert!(affected(root.join(path)), "{path}");
        }
        for path in [
            ".store/loose.md",
            ".store/docs/image.png",
            ".store/docs/.git/x.md",
            "other.txt",
            "out/secret.md",
        ] {
            assert!(!affected(root.join(path)), "{path}");
        }
        assert!(!affected(outside.join("secret.md")));
        // The link itself, which a Sync judges.
        #[cfg(unix)]
        assert!(affected(root.join("out.md")));

        // A link whose target is gone: its Page is no longer current.
        #[cfg(unix)]
        {
            fs::remove_file(root.join("notes.txt")).expect("remove notes");
        }
        fs::remove_dir_all(root.join(".store/docs")).expect("remove docs");
        #[cfg(unix)]
        assert!(affected(root.join("notes.txt")));
        assert!(affected(root.join(".store/docs/guide.md")));
    }

    #[tokio::test]
    async fn the_watcher_reindexes_an_edit_behind_a_symlink() {
        let vault_dir = tempdir().expect("vault tempdir");
        let outside = tempdir().expect("outside tempdir");
        let (_dir, root) = linked_folder(outside.path());
        let config = VaultConfig::new(vault_dir.path());
        SourceLifecycle::new(config.clone())
            .add(
                AddSourceParams {
                    origin: root.to_string_lossy().into_owned(),
                    name: Some("linked".to_string()),
                    ..Default::default()
                },
                true,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("add");
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        let content = |uri: &str| -> String {
            conn.query_row(
                "SELECT content_md FROM pages WHERE uri = ?1",
                [uri],
                |row| row.get(0),
            )
            .expect(uri)
        };
        assert!(content("docs/guide.md").contains("First."));
        #[cfg(unix)]
        assert!(content("a.md").contains("First."));

        let cancel = CancellationToken::new();
        let watcher = tokio::spawn(run_watcher_with_debounce(
            config.clone(),
            Duration::from_millis(150),
            cancel.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;

        let mut missed = Vec::new();
        for (real, uri) in [
            (".store/docs/guide.md", "docs/guide.md"),
            #[cfg(unix)]
            ("notes.txt", "a.md"),
        ] {
            fs::write(root.join(real), "# Edited\n\nSecond.\n").expect("edit");
            let mut seen = false;
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                seen = content(uri).contains("Second.");
                if seen {
                    break;
                }
            }
            if !seen {
                missed.push(uri);
            }
        }
        cancel.cancel();
        watcher.await.expect("join").expect("watcher shutdown");
        assert!(missed.is_empty(), "not re-indexed: {missed:?}");
        let secrets: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages WHERE uri LIKE 'out%'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(secrets, 0, "a link that leaves the root is never followed");
    }

    #[tokio::test]
    async fn scheduler_picks_source_with_dead_claim() {
        use axum::{Router, response::Html, routing::get};

        let app = Router::new().route(
            "/docs/",
            get(|| async {
                Html("<html><body><main><h1>Docs</h1><p>Up.</p></main></body></html>")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let vault_dir = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault_dir.path()).allowing_private_origins();
        let added = SourceLifecycle::new(config.clone())
            .add(
                AddSourceParams {
                    origin: format!("http://{addr}/docs/"),
                    name: Some("crashed".into()),
                    ..Default::default()
                },
                false,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("register");

        // A Sync that crashed: status stuck at 'syncing' and a claim held by a dead pid.
        let mut crashed = crate::testing::LiveProcess::start();
        crashed.end();
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute(
            "UPDATE sources SET status = 'syncing' WHERE id = ?1",
            [added.source.id],
        )
        .expect("stuck status");
        conn.execute(
            "INSERT INTO sync_claims (source_id, pid, instance_token, claimed_at)
             VALUES (?1, ?2, 'crashed-run', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
            rusqlite::params![added.source.id, crashed.pid()],
        )
        .expect("dead claim");
        drop(conn);

        let cancel = CancellationToken::new();
        let scheduler = tokio::spawn(run_scheduler_with_options(
            config.clone(),
            Duration::from_millis(20),
            1,
            0,
            cancel.clone(),
        ));

        let mut state = (String::new(), 1_i64);
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
            state = conn
                .query_row(
                    "SELECT s.status, (SELECT COUNT(*) FROM sync_claims c WHERE c.source_id = s.id)
                     FROM sources s WHERE s.id = ?1",
                    [added.source.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("query state");
            if state == ("ok".to_string(), 0) {
                break;
            }
        }
        cancel.cancel();
        scheduler.await.expect("join").expect("scheduler shutdown");
        server.abort();
        assert_eq!(state, ("ok".to_string(), 0));
    }

    #[tokio::test]
    async fn watcher_runs_follow_up_after_already_syncing() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        let md_path = docs_dir.path().join("guide.md");
        std::fs::write(&md_path, "# Guide\n\nInitial version.\n").expect("write md");

        let config = VaultConfig::new(vault_dir.path());
        let lifecycle = SourceLifecycle::new(config.clone());
        lifecycle
            .add(
                AddSourceParams {
                    origin: docs_dir.path().to_string_lossy().into_owned(),
                    name: Some("busy-docs".to_string()),
                    ..Default::default()
                },
                true,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("add");

        // Another Sync holds the claim while the file changes.
        let held = lifecycle
            .claim("busy-docs")
            .await
            .expect("claim")
            .expect("claim is free");

        let cancel = CancellationToken::new();
        let watcher = tokio::spawn(run_watcher_with_debounce(
            config.clone(),
            Duration::from_millis(100),
            cancel.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::fs::write(&md_path, "# Guide\n\nChanged while busy.\n").expect("update md");

        // Let the watcher see the change and get AlreadySyncing.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let read_body = || -> String {
            open_rw_db(&config.db_path())
                .expect("open_rw_db")
                .query_row(
                    "SELECT content_md FROM pages WHERE uri = 'guide.md'",
                    [],
                    |r| r.get(0),
                )
                .expect("body")
        };
        assert!(
            read_body().contains("Initial version"),
            "claim held: no sync yet"
        );

        drop(held);
        let mut body = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            body = read_body();
            if body.contains("Changed while busy") {
                break;
            }
        }
        cancel.cancel();
        watcher.await.expect("join").expect("watcher shutdown");
        assert!(
            body.contains("Changed while busy"),
            "follow-up sync ran: {body}"
        );
    }
}

#[cfg(test)]
pub(crate) mod safety_tests {
    use std::time::Duration;

    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::ingest::SafetyLevel;
    use crate::mcp::safety_tests::Captured;
    use crate::sources::{AddSourceParams, MutationPolicy, SourceLifecycle};

    /// A vault whose one local Source `notes` has a stored page behind its level.
    pub(crate) async fn vault_with_pending_page()
    -> (tempfile::TempDir, tempfile::TempDir, VaultConfig) {
        let vault = tempdir().expect("vault tempdir");
        let docs = tempdir().expect("docs tempdir");
        std::fs::write(docs.path().join("a.md"), "# A\n\nAlpha <span>x</span>.\n").expect("write");
        let config = VaultConfig::new(vault.path());
        SourceLifecycle::new(config.clone())
            .add(
                AddSourceParams {
                    origin: docs.path().to_string_lossy().into_owned(),
                    name: Some("notes".into()),
                    safety_level: Some(SafetyLevel::Low),
                    ..Default::default()
                },
                true,
                MutationPolicy::TrustedHuman,
            )
            .await
            .expect("add notes");
        let conn = crate::db::open_rw_db(&config.db_path()).expect("db");
        conn.execute("UPDATE sources SET safety_level = 'high'", [])
            .expect("raise level behind the pages' back");
        assert_eq!(pending(&config), 1);
        (vault, docs, config)
    }

    pub(crate) fn pending(config: &VaultConfig) -> i64 {
        crate::ingest::show_source(config, "notes")
            .expect("show notes")
            .source
            .pending_resync_pages
    }

    pub(crate) async fn wait_until_replayed(config: &VaultConfig) {
        for _ in 0..200 {
            if pending(config) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("stored pages were never replayed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_migrates_the_vault_before_its_tasks_and_stops_on_cancel() {
        let vault = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault.path());
        let cancel = CancellationToken::new();
        cancel.cancel();
        tokio::time::timeout(
            Duration::from_secs(5),
            run_daemon_until(config.clone(), cancel),
        )
        .await
        .expect("stops promptly")
        .expect("runs cleanly");
        assert!(
            config.db_path().exists(),
            "the daemon creates and migrates vault.db"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_replays_pending_pages_at_startup() {
        let (_vault, _docs, config) = vault_with_pending_page().await;
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_daemon_until(config.clone(), cancel.clone()));
        wait_until_replayed(&config).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops within the join timeout")
            .expect("no panic")
            .expect("runs cleanly");
    }

    fn summary(new_signals: usize, safety_level: SafetyLevel) -> SyncSummary {
        SyncSummary {
            source_name: "notes".into(),
            pages_added: 1,
            pages_updated: 0,
            pages_unchanged: 0,
            pages_stale: 0,
            pages_failed: 0,
            pruned: 0,
            warnings: Vec::new(),
            pages_with_strips: 3,
            new_safety_signals: new_signals,
            safety_level,
        }
    }

    #[test]
    fn sync_summary_logs_carry_safety_fields_and_warn_on_new_signals() {
        let logs = Captured::default();
        {
            let _guard = logs.install();
            log_sync_summary(&summary(0, SafetyLevel::Medium), "quiet sync");
        }
        let quiet = logs.text();
        assert!(quiet.contains("INFO"), "{quiet}");
        assert!(!quiet.contains("WARN"), "{quiet}");
        for needle in [
            "safety_level=\"medium\"",
            "pages_with_strips=3",
            "new_safety_signals=0",
        ] {
            assert!(quiet.contains(needle), "missing `{needle}` in {quiet}");
        }

        let logs = Captured::default();
        {
            let _guard = logs.install();
            log_sync_summary(&summary(2, SafetyLevel::High), "loud sync");
        }
        let loud = logs.text();
        assert!(loud.contains("WARN"), "{loud}");
        assert!(loud.contains("new_safety_signals=2"), "{loud}");
        assert!(loud.contains("safety_level=\"high\""), "{loud}");
    }
}
