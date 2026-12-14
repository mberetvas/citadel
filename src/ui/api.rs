use std::collections::BTreeMap;
use std::str::FromStr;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::readonly::{execute_readonly_query, QueryResult};
use crate::error::{Result, VaultError};
use crate::ingest::{
    self, PageListItem, PageOrder, PageQuery, PageStatuses, SafetyLevel, SourceDetail,
    SourceRecord, SourceSummary, SyncSummary,
};
use crate::sources::{
    AddSourceParams, MutationPolicy, Removal, RemovedSource, SourceLifecycle, UpdateOutcome,
    UpdateSourceParams,
};
use crate::ui::UiState;
use crate::update::check::{read_status_and_claim_refresh, spawn_background_refresh, UpdateStatus};

/// HTTP error wrapper mapping [`VaultError`] variants to structured JSON responses.
#[derive(Debug)]
pub struct ApiError(pub VaultError);

impl From<VaultError> for ApiError {
    fn from(err: VaultError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            VaultError::NotFound(_) => StatusCode::NOT_FOUND,
            VaultError::Validation(_) | VaultError::InvalidQuery(_) => StatusCode::BAD_REQUEST,
            VaultError::QueryTimeout(_) => StatusCode::REQUEST_TIMEOUT,
            VaultError::AlreadyRunning(_) => StatusCode::CONFLICT,
            VaultError::PolicyRejected { .. } => StatusCode::FORBIDDEN,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({ "error": self.0.to_string() }))).into_response()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
}

#[derive(Debug, Deserialize)]
pub struct CreateSourceRequest {
    pub origin: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub refresh_interval_secs: Option<i64>,
    #[serde(default)]
    pub max_pages: Option<u32>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub include_patterns: Vec<String>,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    #[serde(default)]
    pub render_js: bool,
    #[serde(default = "default_sync_now")]
    pub sync_now: bool,
    /// `none`, `low`, `medium` or `high`; the kind's default when absent.
    #[serde(default)]
    pub safety_level: Option<String>,
}

fn default_sync_now() -> bool {
    true
}

/// `PATCH /api/sources/{id}` body: `None` leaves a field unchanged, `[]` clears a list and
/// `refresh_interval_secs: 0` disables scheduled Syncs.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UpdateSourceRequest {
    #[serde(default)]
    pub safety_level: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub max_pages: Option<u32>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub render_js: Option<bool>,
    #[serde(default)]
    pub include_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_patterns: Option<Vec<String>>,
    #[serde(default)]
    pub refresh_interval_secs: Option<i64>,
    #[serde(default)]
    pub sync_now: Option<bool>,
}

/// `200 OK` reply to a `PATCH` without a Sync.
#[derive(Debug, Serialize)]
pub struct UpdateSourceResponse {
    pub source: SourceSummary,
    pub previous_level: SafetyLevel,
    pub replayed_pages: usize,
    pub notice: Option<String>,
}

/// `202 Accepted` reply to a `PATCH` with `sync_now`: the Sync runs in the background.
#[derive(Debug, Serialize)]
pub struct UpdateSyncingResponse {
    pub status: &'static str,
    pub source: SourceSummary,
    pub previous_level: SafetyLevel,
}

/// A request's `safety_level`: `None` when absent, `400` for an unknown name.
fn parse_safety_level(raw: Option<&str>) -> Result<Option<SafetyLevel>> {
    raw.map(SafetyLevel::from_str)
        .transpose()
        .map_err(VaultError::Validation)
}

#[derive(Debug, Serialize)]
pub struct CreateSourceResponse {
    pub source: SourceRecord,
    pub summary: Option<SyncSummary>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SyncQuery {
    #[serde(default)]
    pub prune: bool,
}

#[derive(Debug, Serialize)]
pub struct SyncAcceptedResponse {
    pub status: &'static str,
    pub source_id: i64,
    pub source: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListPagesQuery {
    /// Source id or name; every Source when absent. `GET /api/sources/{id}/pages`
    /// takes it from the path instead.
    pub source: Option<String>,
    /// Comma-separated subset of `active,stale,error`.
    pub status: Option<String>,
    pub q: Option<String>,
    /// At most this many Pages (1..=10000, default 1000).
    pub limit: Option<u32>,
    /// `uri` (default; search rank first when searching) or `checked` (newest check first).
    pub order: Option<String>,
}

/// Default and largest `limit` for a Page list.
const DEFAULT_PAGE_LIMIT: u32 = 1000;
const MAX_PAGE_LIMIT: u32 = 10_000;

/// Header set to `true` when a Page list was cut at its `limit`.
const TRUNCATED_HEADER: &str = "x-citadel-truncated";

type PageListResponse = ([(&'static str, &'static str); 1], Json<Vec<PageListItem>>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageSectionItem {
    pub id: i64,
    pub ordinal: i64,
    pub heading: String,
    pub heading_path: String,
    pub level: i64,
    pub content_md: String,
    pub word_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageDetailResponse {
    pub id: i64,
    pub source_id: i64,
    pub source_name: String,
    pub uri: String,
    pub title: String,
    pub content_md: String,
    pub content_hash: String,
    pub word_count: i64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub status: String,
    pub http_status: Option<i64>,
    pub error_message: Option<String>,
    pub first_seen_at: String,
    pub last_checked_at: String,
    pub last_changed_at: String,
    /// The Stage B level the stored content was sanitized at.
    pub applied_md_level: SafetyLevel,
    /// The Stage A level, `None` for content that never was HTML (local pages).
    pub applied_html_level: Option<SafetyLevel>,
    pub stripped_count: u64,
    /// Removals per rule id; `None` when nothing was stripped.
    pub safety_rule_counts: Option<BTreeMap<String, u64>>,
    pub sections: Vec<PageSectionItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageDiffResponse {
    pub page_id: i64,
    pub uri: String,
    pub title: String,
    pub has_revision: bool,
    pub previous_hash: Option<String>,
    pub new_hash: Option<String>,
    pub unified_diff: Option<String>,
    pub changed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    pub sql: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `GET /api/health`
pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

/// `GET /api/version`
pub async fn get_version(State(state): State<UiState>) -> Json<UpdateStatus> {
    let (status, refresh) = read_status_and_claim_refresh(&state.config, (state.clock)());
    if refresh {
        spawn_background_refresh(
            state.config.update_check_path(),
            state.config.update_api_url.clone(),
        );
    }
    Json(status)
}

/// Run a blocking vault read off the async workers, which `serve` shares with `/mcp`
/// and the scheduler.
async fn blocking<T, F>(work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| VaultError::Other(format!("vault read task failed: {err}")))?
        .map_err(ApiError)
}

/// `GET /api/sources`
pub async fn list_sources(State(state): State<UiState>) -> ApiResult<Json<Vec<SourceSummary>>> {
    let config = state.config;
    let sources = blocking(move || ingest::list_sources(&config)).await?;
    Ok(Json(sources))
}

/// `GET /api/totals`: the Sources' total size and the database file size, in bytes.
pub async fn vault_totals(State(state): State<UiState>) -> ApiResult<Json<ingest::VaultTotals>> {
    let config = state.config;
    let totals = blocking(move || ingest::vault_totals(&config)).await?;
    Ok(Json(totals))
}

/// `POST /api/sources`
pub async fn create_source(
    State(state): State<UiState>,
    Json(payload): Json<CreateSourceRequest>,
) -> ApiResult<(StatusCode, Json<CreateSourceResponse>)> {
    let params = AddSourceParams {
        origin: payload.origin,
        name: payload.name,
        tags: payload.tags,
        refresh_interval_secs: payload.refresh_interval_secs,
        max_pages: payload.max_pages,
        max_depth: payload.max_depth,
        include_patterns: payload.include_patterns,
        exclude_patterns: payload.exclude_patterns,
        render_js: payload.render_js,
        safety_level: parse_safety_level(payload.safety_level.as_deref())?,
    };

    let added = SourceLifecycle::new(state.config.clone())
        .add(params, payload.sync_now, MutationPolicy::TrustedHuman)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateSourceResponse {
            source: added.source,
            summary: added.summary,
        }),
    ))
}

/// `GET /api/sources/{id}`: one Source with its size in four parts, its recent
/// Sync runs and its Stale and Error pages.
pub async fn get_source(
    State(state): State<UiState>,
    Path(id_or_slug): Path<String>,
) -> ApiResult<Json<SourceDetail>> {
    let name = resolve_source_name(&state, id_or_slug).await?;
    let config = state.config;
    let detail = blocking(move || ingest::show_source(&config, &name)).await?;
    Ok(Json(detail))
}

/// `DELETE /api/sources/{id}`
pub async fn delete_source(
    State(state): State<UiState>,
    Path(id_or_slug): Path<String>,
) -> ApiResult<(StatusCode, Json<RemovedSource>)> {
    let source_name = resolve_source_name(&state, id_or_slug).await?;
    match SourceLifecycle::new(state.config.clone())
        .remove(&source_name, MutationPolicy::TrustedHuman)
        .await?
    {
        Removal::Removed(removed) => Ok((StatusCode::OK, Json(removed))),
        Removal::AlreadySyncing => Err(already_syncing(&source_name)),
    }
}

/// `PATCH /api/sources/{id}`: change a Source's level, tags, limits or patterns, optionally
/// handing the update's Sync claim straight to a background Sync (`202`).
pub async fn update_source(
    State(state): State<UiState>,
    Path(id_or_slug): Path<String>,
    payload: std::result::Result<Json<UpdateSourceRequest>, JsonRejection>,
) -> ApiResult<Response> {
    // A typo'd field (`safetyLevel`) or malformed JSON is a 400, never a silent no-op.
    let Json(payload) = payload.map_err(|rejection| {
        ApiError(VaultError::Validation(format!(
            "invalid update body: {}",
            rejection.body_text()
        )))
    })?;
    let source_name = resolve_source_name(&state, id_or_slug).await?;
    let params = UpdateSourceParams {
        tags: payload.tags,
        refresh_interval_secs: payload.refresh_interval_secs,
        max_pages: payload.max_pages,
        max_depth: payload.max_depth,
        include_patterns: payload.include_patterns,
        exclude_patterns: payload.exclude_patterns,
        render_js: payload.render_js,
        safety_level: parse_safety_level(payload.safety_level.as_deref())?,
        sync_now: payload.sync_now.unwrap_or(false),
    };
    let outcome = SourceLifecycle::new(state.config.clone())
        .update(&source_name, params, MutationPolicy::TrustedHuman)
        .await?;
    let UpdateOutcome::Updated {
        source,
        previous_level,
        replayed_pages,
        notice,
        running_sync,
    } = outcome
    else {
        return Err(already_syncing(&source_name));
    };

    let Some(running) = running_sync else {
        return Ok((
            StatusCode::OK,
            Json(UpdateSourceResponse {
                source,
                previous_level,
                replayed_pages,
                notice,
            }),
        )
            .into_response());
    };
    // The Sync holds the claim the update took; a client that disconnects does not stop it.
    let name_for_task = source_name.clone();
    tokio::spawn(async move {
        if let Err(err) = running.finish().await {
            tracing::error!(
                source = %name_for_task,
                error = %err,
                "background source sync after an update failed"
            );
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(UpdateSyncingResponse {
            status: "syncing",
            source,
            previous_level,
        }),
    )
        .into_response())
}

fn already_syncing(name: &str) -> ApiError {
    ApiError(VaultError::AlreadyRunning(format!(
        "source '{name}' is already syncing; try again when it finishes"
    )))
}

/// `POST /api/sources/{id}/sync`
pub async fn sync_source(
    State(state): State<UiState>,
    Path(id_or_slug): Path<String>,
    Query(query): Query<SyncQuery>,
) -> ApiResult<(StatusCode, Json<SyncAcceptedResponse>)> {
    let config = state.config.clone();
    let source = blocking(move || ingest::find_source(&config, &id_or_slug)).await?;
    let (source_id, source_name) = (source.id, source.name);

    // Wait for the claim before replying, so a second request gets 409 instead of a silent
    // no-op. The Sync runs as its own task: a client that disconnects does not stop it.
    let Some(running) = SourceLifecycle::new(state.config.clone())
        .start_sync(&source_name, query.prune)
        .claimed()
        .await?
    else {
        return Err(already_syncing(&source_name));
    };
    let name_for_task = source_name.clone();
    tokio::spawn(async move {
        if let Err(err) = running.finish().await {
            tracing::error!(
                source = %name_for_task,
                error = %err,
                "background source sync failed"
            );
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(SyncAcceptedResponse {
            status: "accepted",
            source_id,
            source: source_name,
        }),
    ))
}

/// `GET /api/pages`: Pages of one Source (`?source=`) or of every Source.
pub async fn list_pages(
    State(state): State<UiState>,
    Query(query): Query<ListPagesQuery>,
) -> ApiResult<PageListResponse> {
    let source = query
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    read_pages(state, source, query).await
}

/// `GET /api/sources/{id}/pages`: Pages of one Source.
pub async fn list_source_pages(
    State(state): State<UiState>,
    Path(id_or_slug): Path<String>,
    Query(query): Query<ListPagesQuery>,
) -> ApiResult<PageListResponse> {
    read_pages(state, Some(id_or_slug), query).await
}

async fn read_pages(
    state: UiState,
    source: Option<String>,
    query: ListPagesQuery,
) -> ApiResult<PageListResponse> {
    let statuses = PageStatuses::parse(query.status.as_deref().unwrap_or(""))?;
    let order = PageOrder::parse(query.order.as_deref().unwrap_or(""))?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
    if !(1..=MAX_PAGE_LIMIT).contains(&limit) {
        return Err(VaultError::Validation(format!(
            "invalid limit {limit}; expected 1 to {MAX_PAGE_LIMIT}"
        ))
        .into());
    }
    let config = state.config;
    let pages = blocking(move || {
        let source_id = match source {
            Some(key) => Some(ingest::find_source(&config, &key)?.id),
            None => None,
        };
        ingest::list_pages(
            &config,
            &PageQuery {
                source_id,
                statuses,
                search: query.q,
                // One extra row tells a cut list from one that exactly fits.
                limit: Some(limit + 1),
                order,
            },
        )
    })
    .await?;
    let mut pages = pages;
    let truncated = pages.len() > limit as usize;
    pages.truncate(limit as usize);
    let flag = if truncated { "true" } else { "false" };
    Ok(([(TRUNCATED_HEADER, flag)], Json(pages)))
}

/// `GET /api/pages/{id}`
pub async fn get_page(
    State(state): State<UiState>,
    Path(page_id): Path<i64>,
) -> ApiResult<Json<PageDetailResponse>> {
    let config = state.config;
    let page = blocking(move || {
        ingest::read_vault(
            &config,
            || Err(page_not_found(page_id)),
            |conn| select_page_detail(conn, page_id),
        )
    })
    .await?;
    Ok(Json(page))
}

fn page_not_found(page_id: i64) -> VaultError {
    VaultError::NotFound(format!("page {page_id} not found"))
}

fn select_page_detail(conn: &Connection, page_id: i64) -> Result<PageDetailResponse> {
    let not_found = || page_not_found(page_id);
    let page = conn
        .query_row(
            "SELECT p.id, p.source_id, s.name, p.uri, p.title, p.content_md, p.content_hash,
                    p.word_count, p.etag, p.last_modified, p.status, p.http_status,
                    p.error_message, p.first_seen_at, p.last_checked_at, p.last_changed_at,
                    p.applied_md_level, p.applied_html_level, p.stripped_count,
                    p.safety_rule_counts
             FROM pages p
             JOIN sources s ON s.id = p.source_id
             WHERE p.id = ?1",
            [page_id],
            |row| {
                Ok(PageDetailResponse {
                    id: row.get(0)?,
                    source_id: row.get(1)?,
                    source_name: row.get(2)?,
                    uri: row.get(3)?,
                    title: row.get(4)?,
                    content_md: row.get(5)?,
                    content_hash: row.get(6)?,
                    word_count: row.get(7)?,
                    etag: row.get(8)?,
                    last_modified: row.get(9)?,
                    status: row.get(10)?,
                    http_status: row.get(11)?,
                    error_message: row.get(12)?,
                    first_seen_at: row.get(13)?,
                    last_checked_at: row.get(14)?,
                    last_changed_at: row.get(15)?,
                    applied_md_level: level_at(row, 16)?,
                    applied_html_level: row
                        .get::<_, Option<String>>(17)?
                        .map(|raw| parse_level(&raw, 17))
                        .transpose()?,
                    stripped_count: u64::try_from(row.get::<_, i64>(18)?).unwrap_or(0),
                    safety_rule_counts: row
                        .get::<_, Option<String>>(19)?
                        .map(|raw| {
                            serde_json::from_str(&raw).map_err(|err| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    19,
                                    rusqlite::types::Type::Text,
                                    Box::new(err),
                                )
                            })
                        })
                        .transpose()?,
                    sections: Vec::new(),
                })
            },
        )
        .optional()?
        .ok_or_else(not_found)?;

    let mut stmt = conn.prepare(
        "SELECT id, ordinal, heading, heading_path, level, content_md, word_count
         FROM sections
         WHERE page_id = ?1
         ORDER BY ordinal ASC",
    )?;
    let sections = stmt
        .query_map([page_id], |row| {
            Ok(PageSectionItem {
                id: row.get(0)?,
                ordinal: row.get(1)?,
                heading: row.get(2)?,
                heading_path: row.get(3)?,
                level: row.get(4)?,
                content_md: row.get(5)?,
                word_count: row.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(PageDetailResponse { sections, ..page })
}

fn level_at(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<SafetyLevel> {
    parse_level(&row.get::<_, String>(index)?, index)
}

/// A stored level; the column's `CHECK` keeps it to the four names.
fn parse_level(raw: &str, index: usize) -> rusqlite::Result<SafetyLevel> {
    raw.parse().map_err(|err: String| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, err.into())
    })
}

/// `GET /api/pages/{id}/diff`
pub async fn get_page_diff(
    State(state): State<UiState>,
    Path(page_id): Path<i64>,
) -> ApiResult<Json<PageDiffResponse>> {
    let config = state.config;
    let diff = blocking(move || {
        ingest::read_vault(
            &config,
            || Err(page_not_found(page_id)),
            |conn| select_page_diff(conn, page_id),
        )
    })
    .await?;
    Ok(Json(diff))
}

fn select_page_diff(conn: &Connection, page_id: i64) -> Result<PageDiffResponse> {
    let not_found = || page_not_found(page_id);
    let (uri, title): (String, String) = conn
        .query_row(
            "SELECT uri, title FROM pages WHERE id = ?1",
            [page_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(not_found)?;

    let revision: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT previous_hash, new_hash, unified_diff, changed_at
             FROM page_revisions
             WHERE page_id = ?1",
            [page_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let response = match revision {
        Some((previous_hash, new_hash, unified_diff, changed_at)) => PageDiffResponse {
            page_id,
            uri,
            title,
            has_revision: true,
            previous_hash: Some(previous_hash),
            new_hash: Some(new_hash),
            unified_diff: Some(unified_diff),
            changed_at: Some(changed_at),
        },
        None => PageDiffResponse {
            page_id,
            uri,
            title,
            has_revision: false,
            previous_hash: None,
            new_hash: None,
            unified_diff: None,
            changed_at: None,
        },
    };

    Ok(response)
}

/// `POST /api/query`
pub async fn query(
    State(state): State<UiState>,
    Json(payload): Json<QueryRequest>,
) -> ApiResult<Json<QueryResult>> {
    let db_path = state.config.db_path();
    let result =
        blocking(move || execute_readonly_query(&db_path, &payload.sql, payload.limit)).await?;
    Ok(Json(result))
}

async fn resolve_source_name(state: &UiState, id_or_slug: String) -> ApiResult<String> {
    let config = state.config.clone();
    let source = blocking(move || ingest::find_source(&config, &id_or_slug)).await?;
    Ok(source.name)
}
