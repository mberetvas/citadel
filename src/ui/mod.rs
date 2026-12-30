pub mod api;

use std::net::SocketAddr;

use axum::extract::{Path, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::config::VaultConfig;
use crate::db::open_rw_db;
use crate::error::{Result, VaultError};
use crate::sources::with_background_replay;

/// Default localhost port for `citadel ui`.
pub const DEFAULT_UI_PORT: u16 = 4317;

/// Compile-time embedded offline Web UI assets (`index.html`, `style.css`, `app.js`).
#[derive(RustEmbed)]
#[folder = "src/ui/assets"]
struct UiAssets;

/// Shared state passed to Axum UI handlers.
#[derive(Debug, Clone)]
pub struct UiState {
    pub config: VaultConfig,
    /// Current Unix time in seconds; injectable so tests control cache freshness.
    pub clock: fn() -> i64,
}

impl UiState {
    /// State using the real system clock.
    pub fn new(config: VaultConfig) -> Self {
        Self {
            config,
            clock: crate::clock::current_unix_secs,
        }
    }
}

/// Build the Axum router for the local Web UI REST API and embedded static assets.
pub fn build_router(config: VaultConfig) -> Router {
    build_ui_routes(UiState::new(config))
        .layer(middleware::from_fn(origin_host_guard))
        .layer(middleware::from_fn(security_headers))
}

/// Build the unified `citadel serve` router combining the embedded Web UI (`/`),
/// REST API (`/api/*`), and MCP Streamable HTTP endpoint (`/mcp`).
pub fn build_serve_router(config: VaultConfig) -> Router {
    build_ui_routes(UiState::new(config.clone()))
        .merge(crate::mcp::http::mcp_router(config))
        .layer(middleware::from_fn(origin_host_guard))
        .layer(middleware::from_fn(security_headers))
}

/// `Content-Security-Policy` for every UI, API and MCP response: same-origin scripts and
/// styles only (no inline `style="..."`), no plugins, framing, `<base>` or foreign forms.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

/// Outermost layer: every response, the origin guard's refusals included, carries the CSP,
/// `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`.
async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

fn build_ui_routes(state: UiState) -> Router {
    Router::new()
        .route("/api/health", get(api::health))
        .route("/api/version", get(api::get_version))
        .route("/api/totals", get(api::vault_totals))
        .route(
            "/api/sources",
            get(api::list_sources).post(api::create_source),
        )
        .route(
            "/api/sources/{id}",
            get(api::get_source)
                .patch(api::update_source)
                .delete(api::delete_source),
        )
        .route("/api/sources/{id}/sync", post(api::sync_source))
        .route("/api/sources/{id}/pages", get(api::list_source_pages))
        .route("/api/pages", get(api::list_pages))
        .route("/api/pages/{id}", get(api::get_page))
        .route("/api/pages/{id}/diff", get(api::get_page_diff))
        .route("/api/query", post(api::query))
        .route("/", get(serve_index))
        .route("/{*path}", get(serve_static_asset))
        .with_state(state)
}

async fn serve_index() -> Response {
    serve_embedded_path("index.html")
}

async fn serve_static_asset(Path(path): Path<String>) -> Response {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return serve_embedded_path("index.html");
    }
    if trimmed == "api" || trimmed.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_embedded_path(trimmed)
}

fn serve_embedded_path(asset_path: &str) -> Response {
    match UiAssets::get(asset_path) {
        Some(file) => {
            let content_type = content_type_for_path(asset_path);
            let mut resp = Response::new(axum::body::Body::from(file.data.into_owned()));
            *resp.status_mut() = StatusCode::OK;
            let header_val = HeaderValue::from_str(&content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            resp.headers_mut().insert(header::CONTENT_TYPE, header_val);
            resp
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn content_type_for_path(path: &str) -> String {
    if path.ends_with(".html") {
        "text/html; charset=utf-8".to_string()
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8".to_string()
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8".to_string()
    } else {
        mime_guess::from_path(path)
            .first_or_octet_stream()
            .as_ref()
            .to_string()
    }
}

/// Bind and serve the local Web UI HTTP server strictly on `127.0.0.1`.
pub async fn run_ui_server(config: VaultConfig, port: Option<u16>, no_open: bool) -> Result<()> {
    let listener = bind_loopback_listener(port).await?;
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{actual_port}");

    println!("citadel UI listening on {url}");
    tracing::info!(%url, "started local web UI server");

    if !no_open && let Err(err) = open::that_detached(&url) {
        tracing::warn!(%url, error = %err, "failed to open browser automatically");
    }

    crate::shutdown::until_signal(|cancel| run_ui_with_listener(config, listener, cancel)).await
}

/// Serve the Web UI on `listener` until `cancel`, with the one-pass background safety replay
/// running next to it; shutdown cancels the replay and waits for it at most 2 s.
pub async fn run_ui_with_listener(
    config: VaultConfig,
    listener: TcpListener,
    cancel: CancellationToken,
) -> Result<()> {
    // Ensure vault.db and schema exist on fresh vaults before serving requests.
    drop(open_rw_db(&config.db_path())?);
    let server = axum::serve(listener, build_router(config.clone()))
        .with_graceful_shutdown(cancel.clone().cancelled_owned());
    with_background_replay(&config, &cancel, async { server.await })
        .await
        .map_err(|err| VaultError::Other(format!("UI server error: {err}")))
}

async fn bind_loopback_listener(port: Option<u16>) -> Result<TcpListener> {
    match port {
        Some(explicit_port) => {
            let addr = SocketAddr::from(([127, 0, 0, 1], explicit_port));
            Ok(TcpListener::bind(addr).await?)
        }
        None => {
            let default_addr = SocketAddr::from(([127, 0, 0, 1], DEFAULT_UI_PORT));
            match TcpListener::bind(default_addr).await {
                Ok(listener) => Ok(listener),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                    tracing::warn!(
                        port = DEFAULT_UI_PORT,
                        "default UI port is in use; binding ephemeral loopback port"
                    );
                    let ephemeral = SocketAddr::from(([127, 0, 0, 1], 0));
                    Ok(TcpListener::bind(ephemeral).await?)
                }
                Err(err) => Err(err.into()),
            }
        }
    }
}

/// CSRF and DNS-rebinding guard: refuses every request, reads included, whose `Origin`, any
/// `Host` header or request-URI authority is present and not loopback. The authority is where
/// HTTP/2 (`:authority`) and absolute-form HTTP/1.1 requests carry their host.
async fn origin_host_guard(request: Request, next: Next) -> Response {
    let verdict = validate_request_headers(request.headers()).and_then(|()| {
        request.uri().authority().map_or(Ok(()), |authority| {
            require_loopback_authority(authority.as_str())
        })
    });
    if let Err(msg) = verdict {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response();
    }
    next.run(request).await
}

fn validate_request_headers(headers: &HeaderMap) -> std::result::Result<(), &'static str> {
    if let Some(origin_val) = headers.get(header::ORIGIN) {
        let origin_str = origin_val
            .to_str()
            .map_err(|_| "invalid Origin header encoding")?;
        let parsed = Url::parse(origin_str).map_err(|_| "invalid Origin header URL")?;
        if !matches!(parsed.scheme(), "http" | "https") || !is_loopback_host(parsed.host()) {
            return Err("cross-origin requests are forbidden");
        }
    }

    for host_val in headers.get_all(header::HOST) {
        let host_str = host_val
            .to_str()
            .map_err(|_| "invalid Host header encoding")?;
        require_loopback_authority(host_str)?;
    }

    Ok(())
}

/// The loopback rule for a `host[:port]` value, from a `Host` header or the request URI.
/// Userinfo is refused, whatever host follows it.
fn require_loopback_authority(authority: &str) -> std::result::Result<(), &'static str> {
    let parsed =
        Url::parse(&format!("http://{authority}")).map_err(|_| "invalid Host header value")?;
    if parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !is_loopback_host(parsed.host())
    {
        return Err("non-loopback Host header is forbidden");
    }
    Ok(())
}

fn is_loopback_host(host: Option<Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;
    use crate::db::open_rw_db;

    #[tokio::test]
    async fn totals_endpoint_returns_sources_and_file_bytes() {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault_dir.path());
        let conn = open_rw_db(&config.db_path()).expect("open_rw_db");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES (1, 'docs', 'local', '/tmp/docs');
             INSERT INTO pages (source_id, uri, title, content_md, content_hash)
             VALUES (1, 'a.md', 'A', 'Alpha notes about the vault.', 'h1');",
        )
        .expect("seed");
        drop(conn);

        let resp = build_router(config)
            .oneshot(
                Request::builder()
                    .uri("/api/totals")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        let totals: Value = serde_json::from_slice(&body).expect("json");
        let sources = totals["sources_bytes"].as_u64().expect("sources bytes");
        let file = totals["database_file_bytes"].as_u64().expect("file bytes");
        assert!(sources > 0 && file >= sources, "{totals}");
    }

    #[tokio::test]
    async fn create_source_rejects_private_origin() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"origin": "http://10.0.0.1/", "sync_now": false}).to_string(),
                    ))
                    .expect("build request"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sync_returns_409_when_claimed() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        std::fs::write(docs_dir.path().join("a.md"), "# A\n\nAlpha.\n").expect("write a.md");
        let config = VaultConfig::new(vault_dir.path());
        let lifecycle = crate::sources::SourceLifecycle::new(config.clone());
        lifecycle
            .add(
                crate::sources::AddSourceParams {
                    origin: docs_dir.path().to_string_lossy().into_owned(),
                    name: Some("busy".into()),
                    ..Default::default()
                },
                false,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("register");
        let held = lifecycle
            .claim("busy")
            .await
            .expect("claim")
            .expect("claim is free");

        let app = build_router(config.clone());
        for (method, uri) in [
            (Method::POST, "/api/sources/busy/sync"),
            (Method::DELETE, "/api/sources/busy"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(uri)
                        .body(Body::empty())
                        .expect("build request"),
                )
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{method} {uri}");
        }
        held.release(&crate::db::open_rw_db(&config.db_path()).expect("open db"))
            .expect("release");

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sources/busy/sync")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[test]
    fn add_dialog_enter_defaults_to_save_and_sync() {
        // Enter submits with the form's first submit button in tree order.
        let html = include_str!("assets/index.html");
        let form = html
            .split("id=\"add-source-form\"")
            .nth(1)
            .and_then(|rest| rest.split("</form>").next())
            .expect("add-source form");
        let sync = form
            .find("id=\"btn-submit-add-source\"")
            .expect("sync button");
        let save = form
            .find("id=\"btn-save-add-source\"")
            .expect("save button");
        assert!(sync < save, "Save & Sync must be the default submit button");
    }

    #[tokio::test]
    async fn update_source_rejects_unknown_fields_and_bad_json_with_400() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        std::fs::write(docs_dir.path().join("a.md"), "# A\n\nAlpha.\n").expect("write a.md");
        let config = VaultConfig::new(vault_dir.path());
        crate::sources::SourceLifecycle::new(config.clone())
            .add(
                crate::sources::AddSourceParams {
                    origin: docs_dir.path().to_string_lossy().into_owned(),
                    name: Some("docs".into()),
                    ..Default::default()
                },
                false,
                crate::sources::MutationPolicy::TrustedHuman,
            )
            .await
            .expect("register");

        let app = build_router(config);
        for body in [
            json!({"safetyLevel": "high"}).to_string(),
            "{not json".to_string(),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PATCH)
                        .uri("/api/sources/docs")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.clone()))
                        .expect("build request"),
                )
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
            let json = read_json_body(resp).await;
            assert!(json["error"].is_string(), "{json}");
        }
    }

    async fn read_json_body(resp: axum::response::Response) -> Value {
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect response body")
            .to_bytes();
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "invalid JSON body ({e}): {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    }

    #[tokio::test]
    async fn health_and_sources_crud_api() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");

        std::fs::write(
            docs_dir.path().join("guide.md"),
            "# Vault Guide\n\n## Intro\n\nWelcome to citadel local search.\n\n## Details\n\nFTS5 indexes sections.\n",
        )
        .expect("write guide.md");

        let config = VaultConfig::new(vault_dir.path());
        let app = build_router(config.clone());

        // 1. GET /api/health
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/health")
                    .body(Body::empty())
                    .expect("build health request"),
            )
            .await
            .expect("health response");
        assert_eq!(resp.status(), StatusCode::OK);
        let health = read_json_body(resp).await;
        assert_eq!(health["status"], "ok");
        assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

        // 2. POST /api/sources (local Markdown folder)
        let create_body = json!({
            "origin": docs_dir.path().to_string_lossy(),
            "name": "local-guide",
            "tags": ["docs", "local"]
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_body.to_string()))
                    .expect("build create source request"),
            )
            .await
            .expect("create source response");
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created = read_json_body(resp).await;
        let source_id = created["source"]["id"].as_i64().expect("source id");
        assert_eq!(created["source"]["name"], "local-guide");
        assert_eq!(created["summary"]["pages_added"], 1);

        // 3. GET /api/sources
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/sources")
                    .body(Body::empty())
                    .expect("build list sources request"),
            )
            .await
            .expect("list sources response");
        assert_eq!(resp.status(), StatusCode::OK);
        let sources = read_json_body(resp).await;
        let sources_arr = sources.as_array().expect("sources array");
        assert_eq!(sources_arr.len(), 1);
        assert_eq!(sources_arr[0]["id"], source_id);
        assert_eq!(sources_arr[0]["active_pages"], 1);
        let size = sources_arr[0]["size_bytes"]
            .as_u64()
            .expect("exact size in bytes");
        assert!(size > 0, "{sources}");

        // 3b. GET /api/sources/{id}: the Source detail with its size in four parts
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/sources/{source_id}"))
                    .body(Body::empty())
                    .expect("build source detail request"),
            )
            .await
            .expect("source detail response");
        assert_eq!(resp.status(), StatusCode::OK);
        let detail = read_json_body(resp).await;
        assert_eq!(detail["source"]["name"], "local-guide");
        let parts: u64 = ["page_text", "sections", "search_index", "last_changes"]
            .iter()
            .map(|key| detail["size"][key].as_u64().expect("exact part in bytes"))
            .sum();
        assert_eq!(parts, size, "{detail}");

        // 4. GET /api/sources/{id}/pages (with status and q filter)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/sources/{source_id}/pages?status=active&q=FTS5"
                    ))
                    .body(Body::empty())
                    .expect("build list pages request"),
            )
            .await
            .expect("list pages response");
        assert_eq!(resp.status(), StatusCode::OK);
        let pages = read_json_body(resp).await;
        let pages_arr = pages.as_array().expect("pages array");
        assert_eq!(pages_arr.len(), 1);
        let page_id = pages_arr[0]["id"].as_i64().expect("page id");
        assert_eq!(pages_arr[0]["uri"], "guide.md");

        // 5. GET /api/pages/{id}
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/pages/{page_id}"))
                    .body(Body::empty())
                    .expect("build get page request"),
            )
            .await
            .expect("get page response");
        assert_eq!(resp.status(), StatusCode::OK);
        let page_detail = read_json_body(resp).await;
        assert_eq!(page_detail["id"], page_id);
        assert_eq!(page_detail["uri"], "guide.md");
        assert!(
            page_detail["content_md"]
                .as_str()
                .expect("content_md")
                .contains("FTS5 indexes sections.")
        );
        let sections = page_detail["sections"].as_array().expect("sections array");
        assert!(sections.len() >= 2);

        // 6. GET /api/pages/{id}/diff (initially no revision)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/pages/{page_id}/diff"))
                    .body(Body::empty())
                    .expect("build get diff request"),
            )
            .await
            .expect("get diff response");
        assert_eq!(resp.status(), StatusCode::OK);
        let diff_empty = read_json_body(resp).await;
        assert_eq!(diff_empty["page_id"], page_id);
        assert_eq!(diff_empty["has_revision"], false);
        assert!(diff_empty["unified_diff"].is_null());

        // Modify file and sync to produce a revision diff
        std::fs::write(
            docs_dir.path().join("guide.md"),
            "# Vault Guide\n\n## Intro\n\nWelcome to citadel local search.\n\n## Details\n\nFTS5 indexes sections and diffs.\n",
        )
        .expect("update guide.md");
        crate::sources::SourceLifecycle::new(config.clone())
            .sync("local-guide", false)
            .await
            .expect("sync updated file");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/pages/{page_id}/diff"))
                    .body(Body::empty())
                    .expect("build get diff after edit request"),
            )
            .await
            .expect("get diff after edit response");
        assert_eq!(resp.status(), StatusCode::OK);
        let diff_present = read_json_body(resp).await;
        assert_eq!(diff_present["has_revision"], true);
        assert!(
            diff_present["unified_diff"]
                .as_str()
                .expect("unified_diff string")
                .contains("+FTS5 indexes sections and diffs.")
        );

        // 7. DELETE /api/sources/{id}
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/sources/{source_id}"))
                    .body(Body::empty())
                    .expect("build delete source request"),
            )
            .await
            .expect("delete source response");
        assert_eq!(resp.status(), StatusCode::OK);
        let deleted = read_json_body(resp).await;
        assert_eq!(deleted["id"], source_id);
        assert_eq!(deleted["name"], "local-guide");
        assert_eq!(deleted["pages_deleted"], 1);

        // Deleting again returns 404
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/sources/{source_id}"))
                    .body(Body::empty())
                    .expect("build second delete request"),
            )
            .await
            .expect("second delete response");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn post_query_enforces_readonly_boundary() {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault_dir.path());
        let conn = open_rw_db(&config.db_path()).expect("init db");
        conn.execute(
            "INSERT INTO sources (name, kind, origin, status) VALUES ('demo', 'local', '/tmp/demo', 'ok')",
            [],
        )
        .expect("insert demo source");
        drop(conn);

        let app = build_router(config);

        // Allowed SELECT
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/query")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "sql": "SELECT name FROM v_sources", "limit": 10 }).to_string(),
                    ))
                    .expect("build select query request"),
            )
            .await
            .expect("select query response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json_body(resp).await;
        assert_eq!(body["row_count"], 1);
        assert_eq!(body["rows"][0][0], "demo");

        // Blocked DELETE / DROP
        for bad_sql in ["DELETE FROM sources", "DROP TABLE sources"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/query")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "sql": bad_sql }).to_string()))
                        .expect("build bad query request"),
                )
                .await
                .expect("bad query response");
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for `{bad_sql}`"
            );
            let err_body = read_json_body(resp).await;
            assert!(err_body["error"].as_str().is_some());
        }
    }

    async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("build GET request"),
            )
            .await
            .expect("GET response");
        let status = resp.status();
        (status, read_json_body(resp).await)
    }

    async fn get_pages(app: &Router, uri: &str) -> (StatusCode, bool, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("build GET request"),
            )
            .await
            .expect("GET response");
        let status = resp.status();
        let truncated = resp
            .headers()
            .get("x-citadel-truncated")
            .is_some_and(|v| v == "true");
        (status, truncated, read_json_body(resp).await)
    }

    #[tokio::test]
    async fn all_sources_page_list_has_http_status_and_a_marked_cap() {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault_dir.path());
        let conn = open_rw_db(&config.db_path()).expect("init db");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES
                 (1, 'alpha', 'web', 'https://alpha.example.com/'),
                 (2, 'beta', 'local', '/tmp/beta');
             INSERT INTO pages (source_id, uri, title, content_md, content_hash, status,
                                http_status, error_message)
             VALUES (1, 'https://alpha.example.com/gone', 'Gone', 'Old copy.', 'h', 'error',
                     404, 'HTTP 404');",
        )
        .expect("seed sources");
        for i in 0..120 {
            conn.execute(
                "INSERT INTO pages (source_id, uri, content_md, content_hash)
                 VALUES (2, ?1, 'Body text.', 'h')",
                [format!("bulk/{i:03}.md")],
            )
            .expect("insert bulk page");
        }
        drop(conn);
        let app = build_router(config);

        // All sources: every Page, with http_status, beyond the old 100-row cap; under
        // the default cap, so not marked truncated.
        let (status, truncated, pages) = get_pages(&app, "/api/pages").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!truncated);
        let pages = pages.as_array().expect("pages array");
        assert_eq!(pages.len(), 121);
        let gone = pages
            .iter()
            .find(|p| p["uri"] == "https://alpha.example.com/gone")
            .expect("error page listed");
        assert_eq!(gone["http_status"], 404);
        assert_eq!(gone["error_message"], "HTTP 404");
        assert_eq!(gone["source_name"], "alpha");

        // Status set and search, across Sources; a term FTS5 would reject is fine.
        let (status, pages) = get_json(&app, "/api/pages?status=stale,error&q=old-copy").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pages.as_array().expect("array").len(), 1);

        // A smaller limit cuts the list and marks it truncated; a list that exactly
        // fits is not marked.
        let (_, truncated, pages) = get_pages(&app, "/api/pages?limit=50").await;
        assert_eq!(pages.as_array().expect("array").len(), 50);
        assert!(truncated);
        let (_, truncated, _) = get_pages(&app, "/api/pages?limit=121").await;
        assert!(!truncated);
        for uri in ["/api/pages?limit=0", "/api/pages?limit=10001"] {
            let (status, _) = get_json(&app, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }

        // One Source, by query parameter (surrounding blanks ignored) or by path.
        let (status, _) = get_json(&app, "/api/pages?source=beta%20").await;
        assert_eq!(status, StatusCode::OK);
        let (_, by_param) = get_json(&app, "/api/pages?source=beta&status=active").await;
        let (_, by_path) = get_json(&app, "/api/sources/2/pages?status=active").await;
        assert_eq!(by_param.as_array().expect("array").len(), 120);
        assert_eq!(by_param, by_path);

        // Same validation on both endpoints.
        for uri in [
            "/api/pages?status=gone",
            "/api/sources/1/pages?status=gone",
            "/api/pages?order=newest",
        ] {
            let (status, _) = get_json(&app, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
        for uri in ["/api/pages?source=nope", "/api/sources/nope/pages"] {
            let (status, _) = get_json(&app, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn rejects_cross_origin_mutating_requests() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        std::fs::write(docs_dir.path().join("doc.md"), "# Doc\n\nBody.\n").expect("write doc.md");

        let config = VaultConfig::new(vault_dir.path());
        let app = build_router(config);

        // Cross-origin POST /api/sources -> 403 Forbidden
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::from(
                        json!({ "origin": docs_dir.path().to_string_lossy() }).to_string(),
                    ))
                    .expect("build evil post request"),
            )
            .await
            .expect("evil post response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Cross-origin DELETE /api/sources/1 -> 403 Forbidden
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/sources/1")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .expect("build evil delete request"),
            )
            .await
            .expect("evil delete response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Non-loopback Host header on mutating request -> 403 Forbidden
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/sources/1")
                    .header(header::HOST, "evil.example:4317")
                    .body(Body::empty())
                    .expect("build evil host request"),
            )
            .await
            .expect("evil host response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Valid loopback Origin: http://127.0.0.1:4317 succeeds
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/sources")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, "http://127.0.0.1:4317")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::from(
                        json!({ "origin": docs_dir.path().to_string_lossy(), "name": "safe-docs" })
                            .to_string(),
                    ))
                    .expect("build loopback post request"),
            )
            .await
            .expect("loopback post response");
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    /// Both routers over one vault holding page 1, labelled for assertion messages.
    fn guarded_routers() -> (tempfile::TempDir, [(&'static str, Router); 2]) {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault_dir.path());
        open_rw_db(&config.db_path())
            .expect("open_rw_db")
            .execute_batch(
                "INSERT INTO sources (id, name, kind, origin) VALUES (1, 'docs', 'local', '/tmp/docs');
                 INSERT INTO pages (id, source_id, uri, title, content_md, content_hash)
                 VALUES (1, 1, 'a.md', 'A', 'Alpha notes about the vault.', 'h1');",
            )
            .expect("seed");
        let routers = [
            ("ui", build_router(config.clone())),
            ("serve", build_serve_router(config)),
        ];
        (vault_dir, routers)
    }

    async fn send_with_headers(
        app: &Router,
        method: Method,
        uri: &str,
        headers: &[(header::HeaderName, &str)],
    ) -> axum::response::Response {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(name, *value);
        }
        app.clone()
            .oneshot(req.body(Body::empty()).expect("build request"))
            .await
            .expect("response")
    }

    #[tokio::test]
    async fn refuses_reads_under_a_foreign_host() {
        let (_vault, routers) = guarded_routers();
        let foreign = [(header::HOST, "evil.example:4317")];
        for (router, app) in &routers {
            let mut uris = vec![
                "/",
                "/app.js",
                "/api/health",
                "/api/sources",
                "/api/pages/1",
            ];
            if *router == "serve" {
                uris.push("/mcp");
            }
            for uri in uris {
                // The route answers without the foreign Host, so the 403 is the guard's.
                let resp = send_with_headers(app, Method::GET, uri, &[]).await;
                assert_eq!(resp.status(), StatusCode::OK, "{router} {uri}");

                let resp = send_with_headers(app, Method::GET, uri, &foreign).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{router} {uri}");
                assert_eq!(
                    resp.headers()["content-security-policy"],
                    CONTENT_SECURITY_POLICY
                );
                assert_eq!(
                    read_json_body(resp).await,
                    json!({"error": "non-loopback Host header is forbidden"})
                );
            }
            for method in [Method::HEAD, Method::OPTIONS] {
                let resp = send_with_headers(app, method.clone(), "/api/sources", &foreign).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{router} {method}");
            }
        }
    }

    #[tokio::test]
    async fn allows_reads_under_a_loopback_or_absent_host() {
        let (_vault, routers) = guarded_routers();
        for (router, app) in &routers {
            for host in [
                Some("127.0.0.1:4317"),
                Some("127.0.0.1"),
                Some("localhost:4317"),
                Some("LOCALHOST:4317"),
                Some("[::1]:4317"),
                None,
            ] {
                let headers: Vec<_> = host.map(|h| (header::HOST, h)).into_iter().collect();
                let resp = send_with_headers(app, Method::GET, "/api/sources", &headers).await;
                assert_eq!(resp.status(), StatusCode::OK, "{router} {host:?}");
            }
        }
    }

    /// HTTP/2 and absolute-form HTTP/1.1 requests carry their host in the request URI.
    #[tokio::test]
    async fn refuses_a_foreign_request_authority() {
        let (_vault, routers) = guarded_routers();
        let loopback_host = [(header::HOST, "127.0.0.1:4317")];
        for (router, app) in &routers {
            for (method, uri, headers) in [
                (Method::GET, "http://evil.example/api/sources", &[][..]),
                (
                    Method::GET,
                    "http://evil.example/api/sources",
                    &loopback_host,
                ),
                (Method::GET, "http://evil.example:4317/api/sources", &[]),
                (
                    Method::GET,
                    "http://127.0.0.1@evil.example/api/sources",
                    &[],
                ),
                (
                    Method::GET,
                    "http://127.0.0.1:4317@evil.example/api/sources",
                    &[],
                ),
                (Method::GET, "http://[2001:db8::1]:4317/api/sources", &[]),
                (Method::POST, "http://evil.example/api/query", &[]),
                (
                    Method::POST,
                    "http://evil.example/api/query",
                    &loopback_host,
                ),
            ] {
                let case = format!("{router} {method} {uri} {headers:?}");
                let resp = send_with_headers(app, method, uri, headers).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{case}");
                assert_eq!(
                    resp.headers()["content-security-policy"],
                    CONTENT_SECURITY_POLICY,
                    "{case}"
                );
                assert_eq!(
                    read_json_body(resp).await,
                    json!({"error": "non-loopback Host header is forbidden"}),
                    "{case}"
                );
            }
        }
    }

    #[tokio::test]
    async fn allows_a_loopback_request_authority() {
        let (_vault, routers) = guarded_routers();
        for (router, app) in &routers {
            for uri in [
                "http://127.0.0.1:4317/api/sources",
                "http://localhost:4317/api/sources",
                "http://[::1]:4317/api/sources",
                "http://[::1]/api/sources",
            ] {
                let resp = send_with_headers(app, Method::GET, uri, &[]).await;
                assert_eq!(resp.status(), StatusCode::OK, "{router} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn refuses_a_foreign_host_among_several() {
        let (_vault, routers) = guarded_routers();
        for (router, app) in &routers {
            for hosts in [
                ["127.0.0.1:4317", "evil.example"],
                ["evil.example", "127.0.0.1:4317"],
                ["127.0.0.1:4317", "not a host"],
            ] {
                let headers = hosts.map(|host| (header::HOST, host));
                let resp = send_with_headers(app, Method::GET, "/api/sources", &headers).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{router} {hosts:?}");
            }
        }
    }

    #[tokio::test]
    async fn refuses_reads_with_a_foreign_origin() {
        let (_vault, routers) = guarded_routers();
        for (router, app) in &routers {
            let resp = send_with_headers(
                app,
                Method::GET,
                "/api/sources",
                &[
                    (header::ORIGIN, "https://evil.example"),
                    (header::HOST, "127.0.0.1:4317"),
                ],
            )
            .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{router}");
            assert_eq!(
                read_json_body(resp).await,
                json!({"error": "cross-origin requests are forbidden"})
            );
        }
    }

    #[tokio::test]
    async fn post_sync_triggers_async_source_refresh() {
        let vault_dir = tempdir().expect("vault tempdir");
        let docs_dir = tempdir().expect("docs tempdir");
        std::fs::write(docs_dir.path().join("a.md"), "# Page A\n\nInitial.\n").expect("write a.md");

        let config = VaultConfig::new(vault_dir.path());
        let crate::sources::Added { source, .. } =
            crate::sources::SourceLifecycle::new(config.clone())
                .add(
                    crate::sources::AddSourceParams {
                        origin: docs_dir.path().to_string_lossy().into_owned(),
                        name: Some("sync-target".into()),
                        ..Default::default()
                    },
                    true,
                    crate::sources::MutationPolicy::TrustedHuman,
                )
                .await
                .expect("add initial source");

        // Add a second markdown file before triggering async sync
        std::fs::write(docs_dir.path().join("b.md"), "# Page B\n\nAdded.\n").expect("write b.md");

        let app = build_router(config.clone());
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/sources/{}/sync", source.id))
                    .body(Body::empty())
                    .expect("build sync request"),
            )
            .await
            .expect("sync response");
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let accepted = read_json_body(resp).await;
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["source"], "sync-target");

        // Poll sync_runs briefly until the background sync finishes (2 total runs: initial + async)
        let mut completed = false;
        for _ in 0..40 {
            let conn = open_rw_db(&config.db_path()).expect("open db for poll");
            let ok_runs: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sync_runs WHERE source_id = ?1 AND status = 'ok'",
                    [source.id],
                    |r| r.get(0),
                )
                .expect("count sync_runs");
            let page_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pages WHERE source_id = ?1 AND status = 'active'",
                    [source.id],
                    |r| r.get(0),
                )
                .expect("count active pages");
            if ok_runs >= 2 && page_count == 2 {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            completed,
            "background sync did not record a completed sync_run and ingest b.md within timeout"
        );
    }

    async fn read_text_body(resp: axum::response::Response) -> String {
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect response body")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("valid utf-8 body")
    }

    #[tokio::test]
    async fn serves_embedded_index_css_and_js_with_correct_mime() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let cases = [
            ("/", "text/html"),
            ("/index.html", "text/html"),
            ("/style.css", "text/css"),
            ("/app.js", "application/javascript"),
            ("/markdown.js", "application/javascript"),
            ("/favicon.svg", "image/svg+xml"),
        ];

        for (uri, expected_mime) in cases {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .expect("build asset request"),
                )
                .await
                .expect("asset response");
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 OK for `{uri}`");
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                content_type.starts_with(expected_mime),
                "expected Content-Type starting with `{expected_mime}` for `{uri}`, got `{content_type}`"
            );
            let body = read_text_body(resp).await;
            assert!(
                !body.trim().is_empty(),
                "expected non-empty body for `{uri}`"
            );
        }
    }

    async fn get_asset_text(app: &Router, uri: &str) -> String {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("build asset request"),
            )
            .await
            .expect("asset response");
        assert_eq!(resp.status(), StatusCode::OK, "expected 200 OK for `{uri}`");
        read_text_body(resp).await
    }

    #[tokio::test]
    async fn ui_assets_include_pages_tooltip_and_accessible_header() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let index_html = get_asset_text(&app, "/").await;
        for expected in [
            "Pages (active)",
            "id=\"pages-tooltip\"",
            "popover=\"hint\"",
            "role=\"tooltip\"",
        ] {
            assert!(
                index_html.contains(expected),
                "index.html missing `{expected}`"
            );
        }

        let app_js = get_asset_text(&app, "/app.js").await;
        for expected in [
            "formatPagesBreakdown",
            "aria-describedby",
            "browse-status",
            "initPagesTooltip",
        ] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }

        let style_css = get_asset_text(&app, "/style.css").await;
        for expected in [".pages-tooltip", ".pages-count-btn"] {
            assert!(
                style_css.contains(expected),
                "style.css missing `{expected}`"
            );
        }
    }

    #[tokio::test]
    async fn ui_assets_include_browser_error_banner_and_drilldown() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let app_js = get_asset_text(&app, "/app.js").await;
        for expected in [
            "renderPageStatusBanner",
            "navigateToBrowser",
            "error_message",
            "status === \"error\"",
        ] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }
    }

    #[tokio::test]
    async fn ui_assets_drop_superseded_or_failed_vault_totals() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let app_js = get_asset_text(&app, "/app.js").await;
        // A slower, older /api/totals response cannot overwrite a newer one, and a
        // failed Source list hides the total line instead of leaving the old one.
        for expected in ["totalsSeq", "hideVaultTotals"] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }
    }

    #[tokio::test]
    async fn ui_assets_read_page_lists_from_the_server() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let app_js = get_asset_text(&app, "/app.js").await;
        assert!(app_js.contains("/api/pages"), "app.js must use /api/pages");
        // A cut list is shown as such, and a superseded Browser search cannot
        // overwrite a newer one.
        for expected in ["X-Citadel-Truncated", "browserSearchSeq", "order=checked"] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }
        // The Browser and the Health list no longer build SQL in the client, and the
        // banner's Error rule is the server's (`pages.status`), not its own.
        for forbidden in [
            "queryAllSourcePages",
            "escapeSqlLiteral",
            "SELECT p.id",
            "hasFailingHttp",
        ] {
            assert!(
                !app_js.contains(forbidden),
                "app.js still has `{forbidden}`"
            );
        }
    }

    #[tokio::test]
    async fn ui_assets_reset_and_hide_pages_tooltip_safely() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let app_js = get_asset_text(&app, "/app.js").await;
        for expected in [
            "hidePagesTooltip()",
            "tooltip.style.left = \"0px\"",
            "tooltip.style.top = \"0px\"",
            "tooltip.hidden = true;",
        ] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }
    }

    #[tokio::test]
    async fn ui_assets_include_modernized_ux_and_responsive_controls() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        let index_html = get_asset_text(&app, "/").await;
        for expected in [
            "popovertarget=\"update-popover\"",
            "id=\"confirm-delete-dialog\"",
            "id=\"btn-toggle-diff-wrap\"",
            "id=\"btn-copy-diff\"",
            "id=\"health-source-select\"",
            "id=\"health-status-select\"",
            "id=\"health-search-input\"",
            "id=\"btn-copy-sql-csv\"",
            "id=\"btn-download-sql-json\"",
            "class=\"schema-details\"",
        ] {
            assert!(
                index_html.contains(expected),
                "index.html missing `{expected}`"
            );
        }

        let style_css = get_asset_text(&app, "/style.css").await;
        for expected in [
            "container-type: inline-size",
            "@container",
            ".md-prose",
            "@starting-style",
        ] {
            assert!(
                style_css.contains(expected),
                "style.css missing `{expected}`"
            );
        }
        assert_eq!(
            style_css.matches(".topbar-actions {").count(),
            1,
            "style.css must declare `.topbar-actions` once"
        );

        let app_js = get_asset_text(&app, "/app.js").await;
        for expected in [
            "renderMarkdown",
            "formatRelativeTime",
            "filterHealthPages",
            "exportSqlCsv",
            "exportSqlJson",
        ] {
            assert!(app_js.contains(expected), "app.js missing `{expected}`");
        }
    }

    #[tokio::test]
    async fn assets_contain_zero_external_cdn_links() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        for uri in ["/", "/style.css", "/app.js", "/markdown.js"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .expect("build asset request"),
                )
                .await
                .expect("asset response");
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 OK for `{uri}`");
            let body = read_text_body(resp).await;
            let lower = body.to_ascii_lowercase();

            // Check that no external script/link/CSS url() references exist
            for forbidden in [
                "<script src=\"http://",
                "<script src=\"https://",
                "<script src='http://",
                "<script src='https://",
                "href=\"http://",
                "href=\"https://",
                "href='http://",
                "href='https://",
                "url(http://",
                "url(https://",
                "url(\"http://",
                "url(\"https://",
                "url('http://",
                "url('https://",
                "@import url(http",
                "@import \"http",
                "@import 'http",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "asset `{uri}` must not contain external CDN link `{forbidden}`"
                );
            }
        }
    }

    #[tokio::test]
    async fn unknown_asset_returns_404() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_router(VaultConfig::new(vault_dir.path()));

        for uri in ["/nonexistent.js", "/assets/missing.css", "/api/nonexistent"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .expect("build unknown asset request"),
                )
                .await
                .expect("unknown asset response");
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "expected 404 Not Found for `{uri}`"
            );
        }
    }

    #[tokio::test]
    async fn serve_router_mounts_ui_api_and_mcp_with_origin_guard() {
        let vault_dir = tempdir().expect("vault tempdir");
        let app = build_serve_router(VaultConfig::new(vault_dir.path()));

        // GET / -> 200 HTML
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/")
                    .body(Body::empty())
                    .expect("GET /"),
            )
            .await
            .expect("GET / resp");
        assert_eq!(resp.status(), StatusCode::OK);

        // GET /api/health -> 200 OK
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/health")
                    .body(Body::empty())
                    .expect("GET /api/health"),
            )
            .await
            .expect("GET /api/health resp");
        assert_eq!(resp.status(), StatusCode::OK);

        // GET /mcp -> 200 JSON (overrides /{*path})
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/mcp")
                    .body(Body::empty())
                    .expect("GET /mcp"),
            )
            .await
            .expect("GET /mcp resp");
        assert_eq!(resp.status(), StatusCode::OK);
        let info = read_json_body(resp).await;
        assert_eq!(info["transport"], "streamable-http");

        // POST /mcp with loopback Host -> 200 OK
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/list",
                            "params": {}
                        })
                        .to_string(),
                    ))
                    .expect("POST /mcp"),
            )
            .await
            .expect("POST /mcp resp");
        assert_eq!(resp.status(), StatusCode::OK);

        // Cross-origin POST /mcp -> 403 Forbidden
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/list",
                            "params": {}
                        })
                        .to_string(),
                    ))
                    .expect("evil POST /mcp"),
            )
            .await
            .expect("evil POST /mcp resp");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// Fixed test clock: 2026-01-01T00:00:00Z.
    const NOW: i64 = 1_767_225_600;

    /// Unroutable release URL: a test that forgets to mock GitHub can never reach it.
    const NO_NETWORK_URL: &str = "http://127.0.0.1:9/never";

    fn version_config(vault_dir: &std::path::Path) -> VaultConfig {
        let mut config = VaultConfig::new(vault_dir);
        config.update_api_url = NO_NETWORK_URL.to_string();
        config
    }

    fn version_router(config: VaultConfig) -> Router {
        build_ui_routes(UiState {
            config,
            clock: || NOW,
        })
    }

    fn seed_cache(config: &VaultConfig, checked_at: i64, latest_version: &str) {
        let cache = crate::update::check::UpdateCheckCache {
            checked_at: crate::clock::format_iso8601_utc(checked_at),
            latest_version: latest_version.to_string(),
            release_url: format!(
                "https://github.com/mberetvas/citadel/releases/tag/{latest_version}"
            ),
        };
        crate::update::check::write_cache_atomic(&config.update_check_path(), &cache)
            .expect("seed update-check.json");
    }

    async fn get_version_json(app: Router) -> Value {
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/version")
                    .body(Body::empty())
                    .expect("GET /api/version"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        read_json_body(resp).await
    }

    #[tokio::test]
    async fn get_version_returns_current_version_when_cache_missing() {
        let vault_dir = tempdir().expect("vault tempdir");
        let mut config = version_config(vault_dir.path());
        config.no_update_check = true;

        let body = get_version_json(version_router(config)).await;
        assert_eq!(body["current_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["update_available"], false);
        assert!(body["latest_version"].is_null());
    }

    #[tokio::test]
    async fn get_version_reports_update_available_when_cache_has_newer_semver() {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = version_config(vault_dir.path());
        seed_cache(&config, NOW - 60, "v99.0.0");

        let body = get_version_json(version_router(config.clone())).await;
        assert_eq!(body["current_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["update_available"], true);
        assert_eq!(body["latest_version"], "99.0.0");
        assert_eq!(
            body["release_url"],
            "https://github.com/mberetvas/citadel/releases/tag/v99.0.0"
        );
        assert!(
            !config
                .update_check_path()
                .with_extension("attempt")
                .exists(),
            "a fresh cache must not claim a refresh"
        );
    }

    #[tokio::test]
    async fn get_version_reports_up_to_date_when_cache_matches_current() {
        let vault_dir = tempdir().expect("vault tempdir");
        let config = version_config(vault_dir.path());
        let current = env!("CARGO_PKG_VERSION");
        seed_cache(&config, NOW - 60, &format!("v{current}"));

        let body = get_version_json(version_router(config)).await;
        assert_eq!(body["current_version"], current);
        assert_eq!(body["latest_version"], current);
        assert_eq!(body["update_available"], false);
    }

    #[tokio::test]
    async fn get_version_refreshes_stale_cache_from_configured_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock github server");
        let addr = listener.local_addr().expect("local addr");
        let github = Router::new().route(
            "/releases/latest",
            get(|| async {
                Json(json!({
                    "tag_name": "v42.0.0",
                    "html_url": "https://github.com/mberetvas/citadel/releases/tag/v42.0.0"
                }))
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, github).await;
        });

        let vault_dir = tempdir().expect("vault tempdir");
        let mut config = version_config(vault_dir.path());
        config.update_api_url = format!("http://{addr}/releases/latest");
        seed_cache(
            &config,
            NOW - crate::update::check::CACHE_TTL_SECS - 1,
            "v0.0.1",
        );

        let body = get_version_json(version_router(config.clone())).await;
        assert_eq!(
            body["latest_version"], "0.0.1",
            "stale data is served while refreshing"
        );

        let mut refreshed = None;
        for _ in 0..50 {
            let raw = std::fs::read_to_string(config.update_check_path()).unwrap_or_default();
            if raw.contains("42.0.0") {
                refreshed = Some(raw);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server.abort();
        assert!(
            refreshed.is_some(),
            "stale cache must be refreshed from the configured release URL"
        );
    }
}

#[cfg(test)]
mod safety_ui_tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;
    use crate::ingest::SafetyLevel;
    use crate::sources::{AddSourceParams, MutationPolicy, SourceLifecycle};

    const CSP: &str = "default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

    async fn send(
        app: &Router,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(json) => {
                req = req.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let resp = app
            .clone()
            .oneshot(req.body(body).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = resp.into_body().collect().await.expect("body").to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn notes_vault(
        level: SafetyLevel,
    ) -> (tempfile::TempDir, tempfile::TempDir, VaultConfig) {
        let vault = tempdir().expect("vault tempdir");
        let docs = tempdir().expect("docs tempdir");
        std::fs::write(
            docs.path().join("a.md"),
            "# A\n\nAlpha <span>x</span> <!-- c -->.\n",
        )
        .expect("write");
        let config = VaultConfig::new(vault.path());
        SourceLifecycle::new(config.clone())
            .add(
                AddSourceParams {
                    origin: docs.path().to_string_lossy().into_owned(),
                    name: Some("notes".into()),
                    safety_level: Some(level),
                    ..Default::default()
                },
                true,
                MutationPolicy::TrustedHuman,
            )
            .await
            .expect("add notes");
        (vault, docs, config)
    }

    #[tokio::test]
    async fn both_routers_send_security_headers_on_every_route() {
        let vault = tempdir().expect("vault tempdir");
        let config = VaultConfig::new(vault.path());
        let ui = build_router(config.clone());
        let serve = build_serve_router(config);
        for (app, uri) in [
            (&ui, "/"),
            (&ui, "/app.js"),
            (&ui, "/api/health"),
            (&ui, "/missing.png"),
            (&serve, "/"),
            (&serve, "/api/health"),
            (&serve, "/mcp"),
        ] {
            let resp = app
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).expect("req"))
                .await
                .expect("resp");
            let headers = resp.headers();
            assert_eq!(
                headers.get("content-security-policy").expect(uri),
                CSP,
                "{uri}"
            );
            assert_eq!(headers.get("x-content-type-options").expect(uri), "nosniff");
            assert_eq!(headers.get("referrer-policy").expect(uri), "no-referrer");
        }
    }

    #[tokio::test]
    async fn create_source_accepts_an_optional_safety_level() {
        let vault = tempdir().expect("vault tempdir");
        let docs = tempdir().expect("docs tempdir");
        let app = build_router(VaultConfig::new(vault.path()));
        let origin = docs.path().to_string_lossy().into_owned();

        let (status, body) = send(
            &app,
            Method::POST,
            "/api/sources",
            Some(json!({"origin": origin, "name": "bad", "safety_level": "extreme", "sync_now": false})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = send(
            &app,
            Method::POST,
            "/api/sources",
            Some(json!({"origin": origin, "name": "notes", "safety_level": "high", "sync_now": false})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["source"]["safety_level"], "high");
    }

    #[tokio::test]
    async fn patch_source_updates_fields_and_reports_the_replay() {
        let (_vault, _docs, config) = notes_vault(SafetyLevel::Low).await;
        let app = build_router(config.clone());
        let (status, _) = send(&app, Method::PATCH, "/api/sources/nope", Some(json!({}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/sources/notes",
            Some(json!({"safety_level": "bogus"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/sources/notes",
            Some(json!({"max_pages": 999_999})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/sources/notes",
            Some(json!({
                "safety_level": "high",
                "tags": ["a", "b"],
                "refresh_interval_secs": 0
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["previous_level"], "low");
        assert_eq!(body["source"]["safety_level"], "high");
        assert_eq!(body["source"]["tags"], json!(["a", "b"]));
        assert_eq!(body["source"]["refresh_interval_secs"], 0);
        assert_eq!(body["replayed_pages"], 1);
        assert!(body["notice"].is_null());

        let id = body["source"]["id"].as_i64().expect("id");
        let (status, body) = send(
            &app,
            Method::PATCH,
            &format!("/api/sources/{id}"),
            Some(json!({"tags": [], "safety_level": "low"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["source"]["tags"], json!([]));
        assert!(body["notice"].as_str().expect("notice").contains("lowered"));
    }

    #[tokio::test]
    async fn patch_with_sync_now_is_accepted_and_conflicts_while_syncing() {
        let (_vault, _docs, config) = notes_vault(SafetyLevel::Low).await;
        let app = build_router(config.clone());
        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/sources/notes",
            Some(json!({"safety_level": "medium", "sync_now": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "syncing");
        assert_eq!(body["previous_level"], "low");
        assert_eq!(body["source"]["name"], "notes");

        // Wait for that Sync to release its claim, then hold the claim from another process.
        let other = crate::testing::LiveProcess::start();
        for _ in 0..200 {
            let detail = crate::ingest::show_source(&config, "notes").expect("show");
            if detail.source.status != "syncing" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let conn = open_rw_db(&config.db_path()).expect("db");
        let mut held = false;
        for _ in 0..200 {
            held = conn
                .execute(
                    "INSERT OR IGNORE INTO sync_claims (source_id, pid, instance_token, claimed_at)
                     SELECT id, ?1, 'other', strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                     FROM sources WHERE name = 'notes'",
                    [other.pid()],
                )
                .expect("claim")
                == 1;
            if held {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(held, "the first Sync never released its claim");
        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/sources/notes",
            Some(json!({"safety_level": "high"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[test]
    fn policy_rejections_map_to_forbidden() {
        let resp = api::ApiError(VaultError::policy_rejected(
            crate::error::policy_reason::LEVEL_DOWNGRADE_FORBIDDEN,
            "no",
        ))
        .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn patch_is_behind_the_origin_guard() {
        let (_vault, _docs, config) = notes_vault(SafetyLevel::Low).await;
        let app = build_router(config);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/api/sources/notes")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({"safety_level": "none"}).to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn page_detail_exposes_safety_fields_and_query_stays_unframed() {
        let (_vault, _docs, config) = notes_vault(SafetyLevel::Medium).await;
        let app = build_router(config);
        let (_, pages) = send(&app, Method::GET, "/api/pages", None).await;
        let id = pages[0]["id"].as_i64().expect("page id");
        let (status, page) = send(&app, Method::GET, &format!("/api/pages/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["applied_md_level"], "medium");
        assert!(
            page["applied_html_level"].is_null(),
            "local pages skip Stage A"
        );
        assert!(
            page["stripped_count"].as_u64().expect("count") >= 2,
            "{page}"
        );
        let rules = page["safety_rule_counts"].as_object().expect("rule counts");
        assert_eq!(rules["html.comment"], 1, "{page}");

        let (status, result) = send(
            &app,
            Method::POST,
            "/api/query",
            Some(json!({"sql": "SELECT name FROM v_sources"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(result.get("untrusted_data_notice").is_none(), "{result}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ui_server_replays_pending_pages_and_stops_on_cancel() {
        let (_vault, _docs, config) = crate::daemon::safety_tests::vault_with_pending_page().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(run_ui_with_listener(
            config.clone(),
            listener,
            cancel.clone(),
        ));
        crate::daemon::safety_tests::wait_until_replayed(&config).await;
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("stops promptly")
            .expect("no panic")
            .expect("runs cleanly");
    }

    fn asset(path: &str) -> String {
        let file = UiAssets::get(path).expect("embedded asset");
        String::from_utf8(file.data.into_owned()).expect("utf-8 asset")
    }

    #[test]
    fn assets_neutralize_nul_placeholders_and_protocol_relative_links() {
        let js = asset("markdown.js");
        let nul = js
            .find("\\u0000/g, \"\\uFFFD\"")
            .expect("NUL bytes replaced with U+FFFD");
        let stash = js
            .find("const key = `\\u0000TOK")
            .expect("placeholder stash");
        assert!(
            nul < stash,
            "NUL must be replaced before placeholders are stashed"
        );
        assert!(
            js.contains("trimmed.startsWith(\"//\")"),
            "sanitizeHref rejects //"
        );
    }

    #[test]
    fn sql_explorer_offers_no_row_limit_above_the_cap() {
        let html = asset("index.html");
        let select = html
            .split("id=\"sql-limit\"")
            .nth(1)
            .and_then(|rest| rest.split("</select>").next())
            .expect("row limit select");
        let limits: Vec<usize> = select
            .split("value=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next()?.parse().ok())
            .collect();
        assert_eq!(
            limits.iter().max(),
            Some(&crate::db::readonly::MAX_QUERY_LIMIT)
        );
    }

    #[test]
    fn assets_carry_safety_controls_with_classes_only() {
        let html = asset("index.html");
        let js = asset("app.js");
        let markdown = asset("markdown.js");
        for (name, text) in [
            ("index.html", &html),
            ("app.js", &js),
            ("markdown.js", &markdown),
        ] {
            assert!(!text.contains("style=\""), "inline style in {name}");
            assert!(!text.contains("style='"), "inline style in {name}");
        }
        for needle in [
            "edit-source-dialog",
            "add-safety-level",
            "edit-safety-level",
            "Save &amp; Sync",
        ] {
            assert!(html.contains(needle), "index.html missing {needle}");
        }
        assert!(html.contains(">Save<"), "a plain Save button");
        for needle in [
            "badge-safety",
            "badge-pending",
            "safety_rule_counts",
            "safety-rule-list",
            "method: \"PATCH\"",
        ] {
            assert!(js.contains(needle), "app.js missing {needle}");
        }
        let css = asset("style.css");
        for class in [
            ".badge-safety",
            ".badge-pending",
            ".safety-panel",
            ".safety-rule-list",
        ] {
            assert!(css.contains(class), "style.css missing {class}");
        }
        // The version comes from `/api/version`: no placeholder that looks like a real one.
        assert!(html.contains("id=\"app-version\" class=\"version-pill\"><"));
    }

    #[test]
    fn assets_drop_late_responses_and_poll_only_during_a_sync() {
        let js = asset("app.js");
        for guard in ["sourcesSeq", "browserSearchSeq", "detailSeq", "sqlSeq"] {
            assert!(
                js.contains(&format!("!== state.{guard}")),
                "app.js never compares {guard}"
            );
        }
        assert!(
            !js.contains("window.setInterval"),
            "no unconditional polling"
        );
        assert!(js.contains("if (document.hidden && !queued) return;"));
    }

    #[test]
    fn add_dialog_never_waits_for_a_whole_sync() {
        let js = asset("app.js");
        assert!(!js.contains("sync_now: syncNow"));
        assert!(js.contains("sync_now: false"));
    }

    #[test]
    fn browser_state_lives_in_the_hash() {
        let js = asset("app.js");
        for key in ["source", "status", "q", "page"] {
            assert!(
                js.contains(&format!("params.set(\"{key}\"")),
                "hash misses {key}"
            );
        }
        assert!(js.contains("aria-current"));
        assert!(!asset("index.html").contains("role=\"listbox\""));
    }

    #[test]
    fn markdown_renderer_loads_before_the_app() {
        let html = asset("index.html");
        let markdown = html.find("/markdown.js").expect("markdown.js script");
        let app = html.find("/app.js").expect("app.js script");
        assert!(markdown < app);
    }
}
