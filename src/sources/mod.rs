//! Source lifecycle: everything that changes a Source (add, update, remove, sync).
//!
//! Every entry point (CLI, MCP, UI, daemon) crosses [`SourceLifecycle`]. The local
//! folder walk and all SQLite work run on Tokio's blocking pool, so the futures
//! returned here never block a runtime worker and are `Send`.

use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::VaultConfig;
use crate::db::open_rw_db;
use crate::error::{Result, VaultError};
use crate::ingest::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_PAGES, SafetyLevel, SafetyPosture, SourceKind, SourceRecord,
    SourceSummary, SyncSummary, load_all_sources, load_source_by_id, load_source_by_name, local,
    show_source, web,
};

mod claim;
mod driver;
pub(crate) mod origin;
mod posture;
mod proxy;
mod replay;
mod sync;
mod sync_run;

use claim::{ClaimEnv, ClaimGuard};
#[cfg(test)]
pub(crate) use driver::FakeDriver;
use driver::{OriginDriver, SyncDriver};

use origin::{OriginGate, check_private_origin, classify_origin, comparable_folder};
pub use replay::{
    REPLAY_STOP_TIMEOUT, join_background_replay, resanitize_stored, spawn_background_replay,
    with_background_replay,
};
use sync::Target;
pub use sync::{RunningSync, SyncHandle};

const DEFAULT_REFRESH_INTERVAL_SECS: i64 = 86_400;
pub(crate) const MAX_ALLOWED_PAGES: u32 = 5_000;
const MAX_ALLOWED_DEPTH: u32 = 20;

/// The one interface for changing Sources.
#[derive(Debug, Clone)]
pub struct SourceLifecycle {
    config: VaultConfig,
    claims: ClaimEnv,
    /// The Private-origin rule, applied on `add` and by the driver before every web Sync.
    gate: Arc<OriginGate>,
    /// How each Sync fetches its pages.
    driver: Arc<dyn SyncDriver>,
    probe: Probe,
}

/// A point inside a Sync's blocking work where tests can pause it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// The Source row was loaded; no claim taken yet.
    Loaded,
    /// The Sync claim row is committed and the Sync run is not yet open.
    Claimed,
    /// The driver collected the pages; they are about to be written.
    Writing,
    /// The driver returned; the final hop is about to open the database.
    Finishing,
    /// Opening the database in the final hop failed; it is about to retry once to record
    /// the failure and release the claim.
    Recording,
}

/// Test seam: called synchronously at each [`Stage`]. Always empty in production.
#[derive(Clone, Default)]
struct Probe(Option<Arc<dyn Fn(Stage) + Send + Sync>>);

impl Probe {
    fn at(&self, stage: Stage) {
        if let Some(probe) = &self.0 {
            probe(stage);
        }
    }
}

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Probe(set)"
        } else {
            "Probe(none)"
        })
    }
}

/// A newly registered Source and, when synced immediately, its first Sync summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Added {
    pub source: SourceRecord,
    pub summary: Option<SyncSummary>,
}

/// Result of asking for a Sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Synced(SyncSummary),
    /// Another Sync of this Source holds the Sync claim; nothing was done.
    AlreadySyncing,
}

/// One Source's result within [`SourceLifecycle::sync_all`].
#[derive(Debug)]
pub struct SourceSyncResult {
    pub name: String,
    pub result: Result<SyncOutcome>,
}

/// Who is asking for a Source mutation: a human surface (CLI, Web UI) is trusted with any
/// posture; an agent (MCP) may never lower one (see [`posture`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationPolicy {
    TrustedHuman,
    UntrustedAgent,
}

/// Result of asking to update a Source.
// One value per update call, moved straight to the caller: boxing the summary buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum UpdateOutcome {
    Updated {
        source: SourceSummary,
        /// The safety level before this update.
        previous_level: SafetyLevel,
        /// Stored pages re-sanitized offline because the level was raised without a Sync.
        replayed_pages: usize,
        /// Something the caller should tell the person, e.g. that a lowered level needs a Sync.
        notice: Option<String>,
        /// The Sync `sync_now` started; it holds the claim the update took.
        running_sync: Option<RunningSync>,
    },
    /// A Sync of this Source holds the Sync claim; nothing was changed.
    AlreadySyncing,
}

/// Told to the caller when a level is lowered without a Sync.
const LOWERED_NOTICE: &str =
    "Safety level lowered; run a Sync to restore previously stripped content.";

/// Result of asking to remove a Source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    Removed(RemovedSource),
    /// A Sync of this Source is running; nothing was removed.
    AlreadySyncing,
}

impl SyncOutcome {
    /// The summary when the Sync ran, `None` when another Sync held the claim.
    pub fn synced(self) -> Option<SyncSummary> {
        match self {
            Self::Synced(summary) => Some(summary),
            Self::AlreadySyncing => None,
        }
    }
}

impl SourceLifecycle {
    pub fn new(config: VaultConfig) -> Self {
        let gate = Arc::new(OriginGate::from_config(&config));
        let driver = Arc::new(OriginDriver {
            gate: Arc::clone(&gate),
        });
        Self {
            config,
            claims: ClaimEnv::current(),
            gate,
            driver,
            probe: Probe::default(),
        }
    }

    /// Check Origins with `gate`, on `add` and before every web Sync. Replaces the driver, so
    /// call it before [`with_driver`](Self::with_driver).
    #[cfg(test)]
    pub(crate) fn with_gate(mut self, gate: OriginGate) -> Self {
        self.gate = Arc::new(gate);
        self.driver = Arc::new(OriginDriver {
            gate: Arc::clone(&self.gate),
        });
        self
    }

    /// Fetch pages with `driver` instead of walking folders and crawling the web.
    #[cfg(test)]
    pub(crate) fn with_driver(mut self, driver: impl SyncDriver + 'static) -> Self {
        self.driver = Arc::new(driver);
        self
    }

    /// Pause points for tests: `probe` runs synchronously at every [`Stage`].
    #[cfg(test)]
    pub(crate) fn with_probe(mut self, probe: impl Fn(Stage) + Send + Sync + 'static) -> Self {
        self.probe = Probe(Some(Arc::new(probe)));
        self
    }

    /// Register a new Source and optionally run its first Sync. A web Origin whose host name
    /// does not resolve is registered; its Sync then fails.
    pub async fn add(
        &self,
        params: AddSourceParams,
        sync_now: bool,
        policy: MutationPolicy,
    ) -> Result<Added> {
        self.gate.check_new(&params.origin).await?;
        let config = self.config.clone();
        let source = blocking(move || register_source_row(&config, params, policy)).await?;
        if !sync_now {
            return Ok(Added {
                source,
                summary: None,
            });
        }

        let id = source.id;
        let summary = self
            .start_sync_record(source, false)
            .finish()
            .await?
            .synced();
        let config = self.config.clone();
        let source = blocking(move || {
            let conn = open_rw_db(&config.db_path())?;
            load_source_by_id(&conn, id)
        })
        .await?;
        Ok(Added { source, summary })
    }

    /// Update mutable configuration fields for an existing Source.
    ///
    /// A change to the Source's posture or coverage (`safety_level`, `render_js`,
    /// `include_patterns`) or a `sync_now` takes the Source's Sync claim *before* the write
    /// transaction, so an in-flight Sync can never store weaker content over a tightened
    /// Source: `AlreadySyncing` when a Sync holds it. Holding the claim, a `sync_now` hands it
    /// straight to the Sync it starts; otherwise a raised level re-sanitizes the stored pages
    /// offline before the claim is released, and a lowered one only sets a `notice` (stripped
    /// text is gone; only a Sync restores it). An agent's `sync_now` is ignored.
    pub async fn update(
        &self,
        name: &str,
        mut params: UpdateSourceParams,
        policy: MutationPolicy,
    ) -> Result<UpdateOutcome> {
        if policy == MutationPolicy::UntrustedAgent {
            params.sync_now = false;
        }
        let sync_now = params.sync_now;
        let needs_claim = params.safety_level.is_some()
            || params.render_js.is_some()
            || params.include_patterns.is_some()
            || sync_now;
        let guard = if needs_claim {
            match self.claim(name).await? {
                Some(guard) => Some(guard),
                None => return Ok(UpdateOutcome::AlreadySyncing),
            }
        } else {
            None
        };

        let config = self.config.clone();
        let owned_name = name.to_string();
        // The guard moves into the hop and back out, so the claim is held throughout.
        let (previous, source, guard) = blocking(move || {
            match update_source(&config, &owned_name, params, policy) {
                Ok((previous, source)) => Ok((previous, source, guard)),
                Err(err) => {
                    // Release before returning, so an immediate retry is not refused.
                    if let Some(guard) = guard {
                        release_now(&config, guard, &owned_name);
                    }
                    Err(err)
                }
            }
        })
        .await?;

        let previous_level = previous.safety_level;
        let mut replayed_pages = 0;
        let mut notice = None;
        let mut running_sync = None;
        let mut summary = None;
        match guard {
            Some(guard) if sync_now => {
                // Read the summary before the claim moves into the Sync, so no error after
                // this point can drop a running Sync's handle. On failure no Sync starts and
                // the claim is released; the update itself is committed.
                let config = self.config.clone();
                let name = source.name.clone();
                let (detail, guard) = blocking(move || match show_source(&config, &name) {
                    Ok(detail) => Ok((detail.source, guard)),
                    Err(err) => {
                        release_now(&config, guard, &name);
                        Err(err)
                    }
                })
                .await?;
                summary = Some(detail);
                running_sync = Some(sync::start_with_claim(self, source.id, false, guard));
            }
            Some(guard) => {
                let raised = source.safety_level > previous_level;
                if source.safety_level < previous_level {
                    notice = Some(LOWERED_NOTICE.to_string());
                }
                let config = self.config.clone();
                let target = source.clone();
                let replayed = blocking(move || {
                    let replayed = if raised {
                        crate::db::open_rw_db(&config.db_path()).and_then(|conn| {
                            replay::resanitize_stored_with_claim(&conn, &target, &guard, None)
                        })
                    } else {
                        Ok(0)
                    };
                    release_now(&config, guard, &target.name);
                    replayed
                })
                .await;
                match replayed {
                    Ok(count) => replayed_pages = count,
                    // The update itself is committed: report the failed sweep, do not undo it.
                    Err(err) => {
                        tracing::warn!(source = %source.name, error = %err, "offline re-sanitization after a level raise failed");
                        notice = Some(format!(
                            "Safety level raised, but re-sanitizing the stored pages failed \
                             ({err}); run a Sync to finish."
                        ));
                    }
                }
            }
            None => {}
        }

        let summary = match summary {
            Some(summary) => summary,
            None => {
                let config = self.config.clone();
                let name = source.name.clone();
                blocking(move || show_source(&config, &name).map(|detail| detail.source)).await?
            }
        };
        Ok(UpdateOutcome::Updated {
            source: summary,
            previous_level,
            replayed_pages,
            notice,
            running_sync,
        })
    }

    /// Remove a Source by name, cascading its stored Pages. Refused while it is syncing.
    pub async fn remove(&self, name: &str, policy: MutationPolicy) -> Result<Removal> {
        let Some(guard) = self.claim(name).await? else {
            return Ok(Removal::AlreadySyncing);
        };
        let config = self.config.clone();
        let name = name.to_string();
        // The guard moves into the hop, so the claim is held until the removal ends.
        blocking(move || match remove_source(&config, &name, policy) {
            Ok(removed) => {
                // Deleting the Source cascaded its claim row away.
                guard.forget();
                Ok(Removal::Removed(removed))
            }
            Err(err) => {
                // Release before returning, so an immediate retry is not refused.
                release_now(&config, guard, &name);
                Err(err)
            }
        })
        .await
    }

    /// Sync one Source by name, unless another Sync of it is running.
    ///
    /// The Sync runs as its own task: dropping this future (an HTTP client that disconnects,
    /// a timed-out caller) neither cancels the Sync nor leaks its claim.
    pub async fn sync(&self, name: &str, prune: bool) -> Result<SyncOutcome> {
        self.start_sync(name, prune).finish().await
    }

    /// Start a Sync of one Source by name as its own task, now. The handle reports whether
    /// it took the Sync claim and how it ended; dropping it does not stop the Sync.
    /// Must be called within a Tokio runtime.
    pub fn start_sync(&self, name: &str, prune: bool) -> SyncHandle {
        sync::start(self, Target::Name(name.to_string()), prune)
    }

    /// [`start_sync`](Self::start_sync) for a Source loaded earlier. A Source removed since
    /// is `NotFound`; the Sync uses the Source's current settings.
    pub(crate) fn start_sync_record(&self, source: SourceRecord, prune: bool) -> SyncHandle {
        let target = Target::Record {
            id: source.id,
            name: source.name,
        };
        sync::start(self, target, prune)
    }

    /// Sync every registered Source in name order. Each Source gets its own result, so
    /// one failure does not stop the others.
    pub async fn sync_all(&self, prune: bool) -> Result<Vec<SourceSyncResult>> {
        let config = self.config.clone();
        let sources = blocking(move || {
            if !config.db_path().exists() {
                return Ok(Vec::new());
            }
            let conn = open_rw_db(&config.db_path())?;
            load_all_sources(&conn)
        })
        .await?;

        let mut results = Vec::with_capacity(sources.len());
        for source in sources {
            let name = source.name.clone();
            // Only a Source removed before its Sync took the claim is skipped; any error
            // from the Sync itself is reported.
            let result = match self.start_sync_record(source, prune).claimed().await {
                Err(VaultError::NotFound(_)) => {
                    tracing::info!(source = %name, "skipped: removed during sync_all");
                    continue;
                }
                Err(err) => Err(err),
                Ok(None) => Ok(SyncOutcome::AlreadySyncing),
                Ok(Some(running)) => running.finish().await.map(SyncOutcome::Synced),
            };
            results.push(SourceSyncResult { name, result });
        }
        Ok(results)
    }

    /// Take the Sync claim on a Source without syncing it; `None` when a Sync holds it.
    /// Dropping the guard releases the claim.
    pub(crate) async fn claim(&self, name: &str) -> Result<Option<ClaimGuard>> {
        let config = self.config.clone();
        let env = self.claims.clone();
        let probe = self.probe.clone();
        let name = name.to_string();
        blocking(move || {
            if !config.db_path().exists() {
                return Err(VaultError::NotFound(format!("source '{name}' not found")));
            }
            let conn = open_rw_db(&config.db_path())?;
            let id = load_source_by_name(&conn, &name)?.id;
            let guard = ClaimGuard::acquire(&conn, config.db_path(), id, &env)?;
            if guard.is_some() {
                probe.at(Stage::Claimed);
            }
            Ok(guard)
        })
        .await
    }
}

/// Release `guard` on a fresh connection now, logging a failure (the row is then an orphan
/// this process may take over; ADR-0001).
fn release_now(config: &VaultConfig, guard: ClaimGuard, name: &str) {
    let released = open_rw_db(&config.db_path()).and_then(|conn| guard.release(&conn));
    if let Err(err) = released {
        tracing::warn!(source = %name, error = %err, "failed to release sync claim");
    }
}

/// Run blocking work (SQLite, folder walks) on Tokio's blocking pool.
async fn blocking<T, F>(work: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| VaultError::Other(format!("blocking task failed: {err}")))?
}

/// Parameters for registering a new source.
#[derive(Debug, Clone, Default)]
pub struct AddSourceParams {
    pub origin: String,
    pub name: Option<String>,
    pub tags: Vec<String>,
    pub refresh_interval_secs: Option<i64>,
    pub max_pages: Option<u32>,
    pub max_depth: Option<u32>,
    pub include_patterns: Vec<String>,
    pub exclude_patterns: Vec<String>,
    pub render_js: bool,
    /// `None` uses the kind's default ([`SafetyLevel::default_for`]).
    pub safety_level: Option<SafetyLevel>,
}

/// Partial update parameters for an existing source.
#[derive(Debug, Clone, Default)]
pub struct UpdateSourceParams {
    pub tags: Option<Vec<String>>,
    pub refresh_interval_secs: Option<i64>,
    pub max_pages: Option<u32>,
    pub max_depth: Option<u32>,
    pub include_patterns: Option<Vec<String>>,
    pub exclude_patterns: Option<Vec<String>>,
    pub render_js: Option<bool>,
    pub safety_level: Option<SafetyLevel>,
    /// Start a Sync with the claim the update holds. Ignored for an untrusted agent.
    pub sync_now: bool,
}

/// Metadata returned when removing a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedSource {
    pub id: i64,
    pub name: String,
    pub pages_deleted: usize,
}

/// Check include/exclude patterns with the parser the Source's Syncs use: a web Source's
/// patterns become its crawl and store filters (`WebScope`), a local Source's are globs.
fn validate_patterns(
    kind: SourceKind,
    origin: &str,
    include_patterns: &[String],
    exclude_patterns: &[String],
) -> Result<()> {
    match kind {
        SourceKind::Web => web::validate_scope_patterns(origin, include_patterns, exclude_patterns),
        SourceKind::Local => {
            local::validate_patterns(include_patterns)?;
            local::validate_patterns(exclude_patterns)
        }
    }
}

fn register_source_row(
    config: &VaultConfig,
    params: AddSourceParams,
    policy: MutationPolicy,
) -> Result<SourceRecord> {
    let (kind, normalized_origin) = classify_origin(&params.origin)?;
    if kind == SourceKind::Web {
        check_private_origin(&normalized_origin, config.allow_private_origins)?;
    }
    let refresh_interval_secs = params
        .refresh_interval_secs
        .unwrap_or(DEFAULT_REFRESH_INTERVAL_SECS);
    let max_pages = params.max_pages.unwrap_or(DEFAULT_MAX_PAGES);
    let max_depth = params.max_depth.unwrap_or(DEFAULT_MAX_DEPTH);

    validate_source_limits(refresh_interval_secs, max_pages, max_depth)?;
    validate_patterns(
        kind,
        &normalized_origin,
        &params.include_patterns,
        &params.exclude_patterns,
    )?;

    let tags = normalize_string_list(params.tags);
    let includes = normalize_string_list(params.include_patterns);
    let excludes = normalize_string_list(params.exclude_patterns);
    let posture = SafetyPosture {
        level: params
            .safety_level
            .unwrap_or_else(|| SafetyLevel::default_for(kind)),
        render_js: params.render_js,
    };

    let mut conn = open_rw_db(&config.db_path())?;
    // The duplicate check, the posture floor and the insert see one state of `sources`.
    let conn = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    if let Some(existing_name) = source_at(&conn, kind, &normalized_origin)? {
        return Err(VaultError::Validation(format!(
            "origin '{normalized_origin}' is already registered as source '{existing_name}'"
        )));
    }

    if policy == MutationPolicy::UntrustedAgent {
        posture::check_add(
            &conn,
            kind,
            &normalized_origin,
            posture,
            !includes.is_empty(),
        )?;
    }

    let slug = resolve_unique_slug(&conn, kind, &normalized_origin, params.name.as_deref())?;
    let tags_json = serialize_json_list(&tags)?;
    let includes_json = serialize_json_list(&includes)?;
    let excludes_json = serialize_json_list(&excludes)?;

    conn.execute(
        "INSERT INTO sources (
             name, kind, origin, tags, include_patterns, exclude_patterns,
             max_pages, max_depth, render_js, refresh_interval_secs, safety_level
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            slug,
            kind.as_str(),
            normalized_origin,
            tags_json,
            includes_json,
            excludes_json,
            i64::from(max_pages),
            i64::from(max_depth),
            i64::from(posture.render_js),
            refresh_interval_secs,
            posture.level,
        ],
    )?;

    let source_id = conn.last_insert_rowid();
    let source = load_source_by_id(&conn, source_id)?;
    conn.commit()?;
    Ok(source)
}

/// The name of the Source already registered at `origin`. A folder is compared through
/// [`comparable_folder`], since an older version may have stored it in another spelling.
fn source_at(conn: &Connection, kind: SourceKind, origin: &str) -> Result<Option<String>> {
    match kind {
        SourceKind::Web => Ok(conn
            .query_row(
                "SELECT name FROM sources WHERE origin = ?1",
                [origin],
                |r| r.get(0),
            )
            .optional()?),
        SourceKind::Local => {
            let dir = comparable_folder(origin);
            Ok(load_all_sources(conn)?
                .into_iter()
                .find(|other| other.kind == kind && comparable_folder(&other.origin) == dir)
                .map(|other| other.name))
        }
    }
}

fn validate_source_limits(
    refresh_interval_secs: i64,
    max_pages: u32,
    max_depth: u32,
) -> Result<()> {
    if refresh_interval_secs < 0 {
        return Err(VaultError::Validation(
            "refresh_interval_secs must be >= 0".into(),
        ));
    }
    if !(1..=MAX_ALLOWED_PAGES).contains(&max_pages) {
        return Err(VaultError::Validation(format!(
            "max_pages must be between 1 and {MAX_ALLOWED_PAGES}"
        )));
    }
    if !(1..=MAX_ALLOWED_DEPTH).contains(&max_depth) {
        return Err(VaultError::Validation(format!(
            "max_depth must be between 1 and {MAX_ALLOWED_DEPTH}"
        )));
    }
    Ok(())
}

fn validate_explicit_slug(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(VaultError::Validation(
            "source name must not be empty".into(),
        ));
    }
    if trimmed.starts_with('.') {
        return Err(VaultError::Validation(
            "source name must not start with '.'".into(),
        ));
    }
    let valid_chars = trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    let has_alnum = trimmed.chars().any(|ch| ch.is_ascii_alphanumeric());
    if !valid_chars || !has_alnum {
        return Err(VaultError::Validation(format!(
            "invalid source name '{trimmed}'; use ASCII letters, digits, '-', '_', or '.'"
        )));
    }
    Ok(trimmed.to_string())
}

fn slugify_text(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_matches('-').to_string()
}

fn derive_slug(kind: SourceKind, origin: &str) -> String {
    let derived = match kind {
        SourceKind::Local => {
            let folder_name = Path::new(origin)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            slugify_text(&folder_name)
        }
        SourceKind::Web => match Url::parse(origin) {
            Ok(url) => {
                let mut parts: Vec<String> = Vec::new();
                if let Some(host) = url.host_str() {
                    parts.push(host.to_string());
                }
                if let Some(segments) = url.path_segments() {
                    for seg in segments.filter(|s| !s.is_empty()).take(2) {
                        parts.push(seg.to_string());
                    }
                }
                slugify_text(&parts.join("-"))
            }
            Err(_) => String::new(),
        },
    };

    if derived.is_empty() {
        match kind {
            SourceKind::Local => "local-source".to_string(),
            SourceKind::Web => "web-source".to_string(),
        }
    } else {
        derived
    }
}

fn resolve_unique_slug(
    conn: &Connection,
    kind: SourceKind,
    origin: &str,
    explicit_name: Option<&str>,
) -> Result<String> {
    if let Some(raw_name) = explicit_name {
        let slug = validate_explicit_slug(raw_name)?;
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM sources WHERE name = ?1",
            [&slug],
            |r| r.get(0),
        )?;
        if exists {
            return Err(VaultError::Validation(format!(
                "source name '{slug}' already exists"
            )));
        }
        return Ok(slug);
    }

    let base = derive_slug(kind, origin);
    let mut candidate = base.clone();
    let mut suffix = 2usize;

    loop {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM sources WHERE name = ?1",
            [&candidate],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(candidate);
        }
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
}

fn normalize_string_list(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn serialize_json_list(items: &[String]) -> Result<String> {
    serde_json::to_string(items)
        .map_err(|err| VaultError::Other(format!("failed to serialize list: {err}")))
}

/// Update mutable configuration fields for an existing source inside one `BEGIN IMMEDIATE`
/// transaction that re-reads it first. Returns the Source before and after.
fn update_source(
    config: &VaultConfig,
    name: &str,
    params: UpdateSourceParams,
    policy: MutationPolicy,
) -> Result<(SourceRecord, SourceRecord)> {
    if !config.db_path().exists() {
        return Err(VaultError::NotFound(format!("source '{name}' not found")));
    }

    let mut conn = open_rw_db(&config.db_path())?;
    let conn = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = load_source_by_name(&conn, name)?;

    let tags = params
        .tags
        .map(normalize_string_list)
        .unwrap_or_else(|| existing.tags.clone());
    validate_patterns(
        existing.kind,
        &existing.origin,
        params.include_patterns.as_deref().unwrap_or_default(),
        params.exclude_patterns.as_deref().unwrap_or_default(),
    )?;
    let includes = params
        .include_patterns
        .map(normalize_string_list)
        .unwrap_or_else(|| existing.include_patterns.clone());
    let excludes = params
        .exclude_patterns
        .map(normalize_string_list)
        .unwrap_or_else(|| existing.exclude_patterns.clone());

    let refresh_interval_secs = params
        .refresh_interval_secs
        .unwrap_or(existing.refresh_interval_secs);
    let max_pages = params.max_pages.unwrap_or(existing.max_pages);
    let max_depth = params.max_depth.unwrap_or(existing.max_depth);
    let render_js = params.render_js.unwrap_or(existing.render_js);
    let safety_level = params.safety_level.unwrap_or(existing.safety_level);

    validate_source_limits(refresh_interval_secs, max_pages, max_depth)?;
    if policy == MutationPolicy::UntrustedAgent {
        posture::check_update(
            &conn,
            &existing,
            SafetyPosture {
                level: safety_level,
                render_js,
            },
            &includes,
            includes != existing.include_patterns,
        )?;
    }

    let tags_json = serialize_json_list(&tags)?;
    let includes_json = serialize_json_list(&includes)?;
    let excludes_json = serialize_json_list(&excludes)?;

    conn.execute(
        "UPDATE sources
         SET tags = ?2,
             include_patterns = ?3,
             exclude_patterns = ?4,
             max_pages = ?5,
             max_depth = ?6,
             render_js = ?7,
             refresh_interval_secs = ?8,
             safety_level = ?9
         WHERE id = ?1",
        params![
            existing.id,
            tags_json,
            includes_json,
            excludes_json,
            i64::from(max_pages),
            i64::from(max_depth),
            i64::from(render_js),
            refresh_interval_secs,
            safety_level,
        ],
    )?;

    let updated = load_source_by_id(&conn, existing.id)?;
    conn.commit()?;
    Ok((existing, updated))
}

/// Remove a source by slug name, cascading stored pages and returning deleted count.
fn remove_source(
    config: &VaultConfig,
    name: &str,
    policy: MutationPolicy,
) -> Result<RemovedSource> {
    if !config.db_path().exists() {
        return Err(VaultError::NotFound(format!("source '{name}' not found")));
    }

    let mut conn = open_rw_db(&config.db_path())?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let source = load_source_by_name(&tx, name)?;
    if policy == MutationPolicy::UntrustedAgent {
        posture::check_remove(&source)?;
    }
    let source_id = source.id;

    let pages_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pages WHERE source_id = ?1",
        [source_id],
        |r| r.get(0),
    )?;

    tx.execute("DELETE FROM sources WHERE id = ?1", [source_id])?;
    tx.commit()?;

    Ok(RemovedSource {
        id: source_id,
        name: name.to_string(),
        pages_deleted: usize::try_from(pages_count).unwrap_or(0),
    })
}

#[cfg(test)]
mod tests;
