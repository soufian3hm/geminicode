use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Path, Query, State,
    },
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

use crate::agent::{edit_and_resend_turn, retry_message_turn, run_chat_turn};
use crate::browser::GeminiBrowserController;
use crate::state::{
    AppState, AttachmentRef, BrowserEngineKind, DesktopCommand, ThinkingLevel, UiEvent,
};

const INDEX_HTML: &str = include_str!("ui/index.html");

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(serve_ui_index))
        .route("/classic", get(serve_index))
        .route("/_next/*path", get(serve_ui_next))
        .route("/favicon.ico", get(|| serve_ui_file("favicon.ico".into())))
        .route("/api/state", get(get_state))
        .route("/api/config", post(update_config))
        .route("/api/config/escalate", post(escalate_model_endpoint))
        .route("/api/clipboard", get(read_clipboard).post(write_clipboard))
        .route("/api/projects", get(list_projects).post(select_or_create_project))
        .route("/api/workspace/pick", post(pick_workspace_folder))
        .route("/api/workspace/files", get(list_workspace_files))
        .route("/api/workspace/file", get(read_workspace_file))
        .route("/api/servers", get(list_servers))
        .route("/api/servers/verify", post(verify_workspace_endpoint))
        .route("/api/servers/stop", post(stop_server_endpoint))
        .route("/api/servers/kill_all", post(kill_all_servers_endpoint))
        .route("/api/servers/open", post(open_preview_url))
        .route("/api/log", post(ui_log_endpoint))
        .route("/api/devbrowser", get(dev_browser_status).post(dev_browser_action))
        .route("/preview/*path", get(serve_workspace_preview))
        .route("/api/git/status", get(git_status_endpoint))
        .route("/api/git/action", post(git_action_endpoint))
        .route("/api/accounts", get(list_accounts).post(create_account))
        .route("/api/accounts/sync-all", post(sync_all_accounts))
        .route("/api/accounts/:id", delete(delete_account))
        .route("/api/accounts/:id/select", post(select_account))
        .route("/api/accounts/:id/login", post(login_account))
        .route("/api/accounts/:id/mode", post(set_account_mode))
        .route("/api/browser/login", post(open_browser_login))
        .route("/api/browser/visibility", post(toggle_browser_visibility))
        .route("/api/browser/sync-models", post(sync_models))
        .route("/api/attachments", post(upload_attachment))
        .route("/api/attachments/:filename", get(serve_attachment))
        .route("/api/chats", get(list_chats).post(create_chat))
        .route(
            "/api/chats/:id",
            get(get_chat_messages)
                .patch(rename_chat)
                .delete(delete_chat),
        )
        .route("/api/chats/:id/send", post(send_message))
        .route("/api/chats/:id/retry", post(retry_message))
        .route("/api/chats/:id/edit", post(edit_message))
        .route("/api/chats/:id/compact", post(compact_chat_endpoint))
        .route("/api/stop", post(stop_generation))
        .route("/ws", get(ws_handler))
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(state.clone(), announce_sidebar_changes))
        .with_state(state)
}

/// After any successful write to chats, projects, config or the workspace picker, tell every open
/// window to refresh its sidebar, so changes made elsewhere (API, agent, another window) show instantly.
async fn announce_sidebar_changes(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    let is_write = req.method() != axum::http::Method::GET;
    let res = next.run(req).await;
    if is_write
        && res.status().is_success()
        && (path.starts_with("/api/chats") || path.starts_with("/api/projects") || path == "/api/config" || path.starts_with("/api/workspace/pick"))
        && !path.ends_with("/send")
        && !path.ends_with("/retry")
        && !path.ends_with("/edit")
    {
        state.emit(UiEvent::ChatsChanged);
    }
    res
}

pub async fn spawn_http_server(state: Arc<AppState>, preferred_port: u16) -> anyhow::Result<SocketAddr> {
    crate::eventlog::start(&state);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
    };
    let addr = listener.local_addr()?;
    let _ = state.server_base_url.set(format!("http://{addr}"));
    let app = build_router(state);

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("Axum server error: {}", e);
        }
    });

    Ok(addr)
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

/// The new UI is a static Next.js export copied to `src/ui/next` (see `scripts/build-ui.sh`).
/// Without it the classic single-file UI is served, so the app always opens.
fn ui_dir() -> PathBuf {
    std::env::var_os("GEMINICODE_UI_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/ui/next"))
}

/// The built UI is compiled into the binary, so a packaged app needs no files beside it.
/// Set GEMINICODE_UI_DIR to serve a fresh build from disk while developing the UI.
static EMBEDDED_UI: include_dir::Dir<'static> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/ui/next");

async fn read_ui(rel: &str) -> Option<Vec<u8>> {
    if std::env::var_os("GEMINICODE_UI_DIR").is_some() {
        return tokio::fs::read(ui_dir().join(rel)).await.ok();
    }
    EMBEDDED_UI.get_file(rel).map(|f| f.contents().to_vec())
}

async fn serve_ui_index() -> axum::response::Response {
    match read_ui("index.html").await {
        Some(html) => Html(String::from_utf8_lossy(&html).into_owned()).into_response(),
        None => Html(INDEX_HTML).into_response(),
    }
}

async fn serve_ui_next(Path(path): Path<String>) -> axum::response::Response {
    serve_ui_file(format!("_next/{path}")).await
}

async fn serve_ui_file(rel: String) -> axum::response::Response {
    use axum::http::header;
    if rel.split('/').any(|seg| seg == ".." || seg.is_empty()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let path = std::path::PathBuf::from(&rel);
    let Some(bytes) = read_ui(&rel).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "json" | "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        _ => "application/octet-stream",
    };
    // hashed build assets never change; the HTML is always re-read
    let cache = if rel.starts_with("_next/static/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)], bytes).into_response()
}

async fn get_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    state.refresh_cooldown_states().await;
    let cfg = state.config.read().await.clone();
    let auth = state.auth_status.read().await.clone();
    let models = state.models.read().await.clone();
    let thinking = state.supported_thinking.read().await.clone();
    let healed = state.db.load_healed_selectors().unwrap_or_default();
    let accounts = state.list_account_summaries().await;
    let projects = state.db.list_projects().unwrap_or_default();
    let running_servers = state.list_running_servers().await;

    Json(json!({
        "config": cfg,
        "auth": auth,
        "models": models,
        "supported_thinking": thinking,
        "healed_selectors": healed,
        "accounts": accounts,
        "projects": projects,
        "running_servers": running_servers,
        "active_account_id": cfg.active_account_id,
        "chrome_detected": crate::browser::cdp::TrustedChromeEngine::find_chrome_binary()
            .map(|p| p.display().to_string())
    }))
}

#[derive(Debug, Deserialize)]
struct CreateAccountReq {
    label: Option<String>,
    email: Option<String>,
    open_login: Option<bool>,
}

async fn list_accounts(State(state): State<Arc<AppState>>) -> Json<Value> {
    let active_account_id = state.config.read().await.active_account_id.clone();
    let accounts = state.list_account_summaries().await;
    Json(json!({
        "accounts": accounts,
        "active_account_id": active_account_id
    }))
}

async fn create_account(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateAccountReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    // Allow passing either an email or custom label in a single field gracefully
    let (label, email) = match (req.label.as_deref(), req.email.as_deref()) {
        (Some(l), None) if l.trim().contains('@') => (Some(l.trim()), Some(l.trim())),
        (l, e) => (l, e),
    };

    let acct = state
        .db
        .create_account(label, email)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    state
        .switch_account(&acct.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let should_open = req.open_login.unwrap_or(true);
    let mut login_error: Option<String> = None;
    if should_open {
        if let Err(e) = state.browser.open_login_window(&state).await {
            login_error = Some(e.to_string());
        }
    }

    let accounts = state.list_account_summaries().await;
    let cfg = state.config.read().await.clone();
    let models = state.models.read().await.clone();
    let auth = state.auth_status.read().await.clone();
    let chats = state
        .db
        .list_chats_for_account(&acct.id)
        .unwrap_or_default();

    Ok(Json(json!({
        "ok": true,
        "account": acct,
        "accounts": accounts,
        "active_account_id": cfg.active_account_id,
        "config": cfg,
        "models": models,
        "auth": auth,
        "chats": chats,
        "login_error": login_error
    })))
}

async fn select_account(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let acct = state
        .switch_account(&account_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;

    let engine = state.config.read().await.engine.clone();
    if engine == BrowserEngineKind::EmbeddedWebView {
        let home_url = GeminiBrowserController::gemini_home_url_for(&acct, &engine);
        let _ = state.browser.navigate_to(&state, &home_url).await;
    } else {
        // If this Gmail account's background Chrome is running, refresh its auth/models quietly
        let state_bg = state.clone();
        let acct_bg = acct.clone();
        tokio::spawn(async move {
            let chrome = state_bg.browser.chrome_for_account(&acct_bg).await;
            if chrome.is_running().await {
                let _ = state_bg
                    .browser
                    .probe_account_chrome(&state_bg, &acct_bg, false, true)
                    .await;
            }
        });
    }

    let accounts = state.list_account_summaries().await;
    let cfg = state.config.read().await.clone();
    let models = state.models.read().await.clone();
    let auth = state.auth_status.read().await.clone();
    let chats = state
        .db
        .list_chats_for_account(&acct.id)
        .unwrap_or_default();

    Ok(Json(json!({
        "ok": true,
        "account": acct,
        "accounts": accounts,
        "active_account_id": cfg.active_account_id,
        "config": cfg,
        "models": models,
        "auth": auth,
        "chats": chats
    })))
}

async fn sync_all_accounts(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let accounts_db = state
        .db
        .list_accounts()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    for acct in accounts_db {
        let _ = state
            .browser
            .probe_account_chrome(&state, &acct, true, true)
            .await;
    }
    let accounts = state.list_account_summaries().await;
    let models = state.models.read().await.clone();
    let auth = state.auth_status.read().await.clone();
    Ok(Json(json!({
        "ok": true,
        "accounts": accounts,
        "models": models,
        "auth": auth
    })))
}

#[derive(Debug, Deserialize)]
struct AccountModeReq {
    visible: bool,
}

async fn set_account_mode(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<String>,
    Json(req): Json<AccountModeReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let acct = state
        .db
        .get_account(&account_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Account not found".into()))?;
    let chrome = state.browser.chrome_for_account(&acct).await;
    if req.visible {
        chrome
            .open_visible_window()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        chrome
            .switch_to_headless()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    state.emit_accounts_updated().await;
    let accounts = state.list_account_summaries().await;
    Ok(Json(json!({ "ok": true, "visible": req.visible, "accounts": accounts })))
}

async fn login_account(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    state
        .switch_account(&account_id)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    state
        .browser
        .open_login_window(&state)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let accounts = state.list_account_summaries().await;
    let cfg = state.config.read().await.clone();
    let chats = state
        .db
        .list_chats_for_account(&account_id)
        .unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "accounts": accounts,
        "active_account_id": cfg.active_account_id,
        "config": cfg,
        "chats": chats
    })))
}

async fn delete_account(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let was_active = state.config.read().await.active_account_id == account_id;
    state
        .db
        .delete_account(&account_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    state.browser.shutdown_account(&account_id).await;
    state.account_states.write().await.remove(&account_id);

    if was_active {
        let remaining = state
            .db
            .list_accounts()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(next_acct) = remaining.first() {
            let _ = state.switch_account(&next_acct.id).await;
        }
    } else {
        state.emit_accounts_updated().await;
    }

    let accounts = state.list_account_summaries().await;
    let cfg = state.config.read().await.clone();
    let models = state.models.read().await.clone();
    let auth = state.auth_status.read().await.clone();
    let chats = state
        .db
        .list_chats_for_account(&cfg.active_account_id)
        .unwrap_or_default();

    Ok(Json(json!({
        "ok": true,
        "accounts": accounts,
        "active_account_id": cfg.active_account_id,
        "config": cfg,
        "models": models,
        "auth": auth,
        "chats": chats
    })))
}

#[derive(Debug, Deserialize)]
struct UpdateConfigReq {
    engine: Option<BrowserEngineKind>,
    active_model_id: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    agent_mode: Option<bool>,
    hyper_build_mode: Option<bool>,
    auto_escalate_model: Option<bool>,
    auto_approve_commands: Option<bool>,
    auto_fallback_on_rate_limit: Option<bool>,
    workspace_dir: Option<String>,
    create_if_missing: Option<bool>,
    embedded_browser_visible: Option<bool>,
}

async fn update_config(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateConfigReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut model_or_effort_changed = false;
    let mut switched_workspace: Option<String> = None;
    let active_acct_id: String;
    let new_model_opt: Option<String>;
    let new_thinking_opt: Option<String>;
    {
        let mut cfg = state.config.write().await;
        if let Some(eng) = req.engine {
            cfg.engine = eng;
        }
        new_model_opt = req.active_model_id.clone();
        if let Some(m) = req.active_model_id {
            cfg.active_model_id = m;
            model_or_effort_changed = true;
        }
        new_thinking_opt = req.thinking_level.as_ref().map(|t| t.label().to_string());
        if let Some(t) = req.thinking_level {
            cfg.thinking_level = t;
            model_or_effort_changed = true;
        }
        if let Some(am) = req.agent_mode {
            cfg.agent_mode = am;
        }
        if let Some(hb) = req.hyper_build_mode {
            cfg.hyper_build_mode = hb;
            if hb {
                cfg.agent_mode = true;
            }
        }
        if let Some(ae) = req.auto_escalate_model {
            cfg.auto_escalate_model = ae;
        }
        if let Some(aa) = req.auto_approve_commands {
            cfg.auto_approve_commands = aa;
        }
        if let Some(af) = req.auto_fallback_on_rate_limit {
            cfg.auto_fallback_on_rate_limit = af;
        }
        if let Some(ws) = req.workspace_dir {
            let expanded = if let Some(rest) = ws.strip_prefix("~/") {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(rest)
            } else {
                PathBuf::from(&ws)
            };
            if !expanded.exists() && req.create_if_missing == Some(true) {
                std::fs::create_dir_all(&expanded)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("Cannot create '{}': {e}", ws)))?;
            }
            if expanded.exists() && expanded.is_dir() {
                let canon = expanded.canonicalize().unwrap_or(expanded);
                switched_workspace = Some(canon.display().to_string());
                cfg.workspace_dir = canon;
            } else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("Directory '{}' does not exist", ws),
                ));
            }
        }
        if let Some(vis) = req.embedded_browser_visible {
            cfg.embedded_browser_visible = vis;
            if let Some(tx) = &state.desktop_tx {
                let _ = tx.send(DesktopCommand::SetEmbeddedVisible(vis));
            }
        }
        active_acct_id = cfg.active_account_id.clone();
    }

    if model_or_effort_changed {
        let _ = state.db.update_account_preferences(
            &active_acct_id,
            new_model_opt.as_deref(),
            new_thinking_opt.as_deref(),
        );
        state.emit_accounts_updated().await;
    }

    // Zero-Spam Project Continuity: if switching to a project folder that already has a chat on this Gmail, resume it!
    let mut resumed_chat = None;
    if let Some(ref ws_str) = switched_workspace {
        let folder_name = PathBuf::from(ws_str)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Project")
            .to_string();
        let slug = crate::agent::orchestrator::slugify_project_name(&folder_name);
        if let Ok(Some(existing)) = state
            .db
            .find_latest_chat_for_workspace(&active_acct_id, ws_str)
        {
            let _ = state
                .db
                .upsert_project(&folder_name, &slug, ws_str, Some(&existing.id), None, None);
            resumed_chat = Some(existing);
        } else {
            let _ = state
                .db
                .upsert_project(&folder_name, &slug, ws_str, None, None, None);
        }
    }

    let updated = state.config.read().await.clone();
    let projects = state.db.list_projects().unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "config": updated,
        "resumed_chat": resumed_chat,
        "projects": projects
    })))
}

async fn escalate_model_endpoint(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let best = state
        .choose_highest_available_model()
        .await
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "No unlocked models available".into()))?;
    let active_acct_id = {
        let mut cfg = state.config.write().await;
        cfg.active_model_id = best.id.clone();
        cfg.thinking_level = ThinkingLevel::High;
        cfg.active_account_id.clone()
    };
    let _ = state
        .db
        .update_account_preferences(&active_acct_id, Some(&best.id), Some("High"));
    let models_snap = state.models.read().await.clone();
    let thinking_snap = state.supported_thinking.read().await.clone();
    state.emit(UiEvent::ModelsUpdated {
        models: models_snap,
        thinking_level: ThinkingLevel::High,
        supported_thinking_levels: thinking_snap,
    });
    state.emit_accounts_updated().await;
    let updated = state.config.read().await.clone();
    Ok(Json(json!({
        "ok": true,
        "escalated_to": best.id,
        "model_tag": best.model_tag,
        "config": updated
    })))
}

async fn open_browser_login(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    state
        .browser
        .open_login_window(&state)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct VisibilityReq {
    visible: bool,
    target: Option<String>, // "chrome" | "embedded"
}

async fn toggle_browser_visibility(
    State(state): State<Arc<AppState>>,
    Json(req): Json<VisibilityReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let target = req.target.unwrap_or_else(|| "embedded".into());
    if target == "chrome" {
        state
            .browser
            .set_chrome_visibility(&state, req.visible)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        state.config.write().await.embedded_browser_visible = req.visible;
        if let Some(tx) = &state.desktop_tx {
            let _ = tx.send(DesktopCommand::SetEmbeddedVisible(req.visible));
        }
    }
    Ok(Json(json!({ "ok": true, "visible": req.visible })))
}

async fn sync_models(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let models = state
        .browser
        .sync_auth_and_models(&state, false)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    let auth = state.auth_status.read().await.clone();
    let accounts = state.list_account_summaries().await;
    Ok(Json(json!({ "ok": true, "auth": auth, "models": models, "accounts": accounts })))
}

async fn list_chats(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let active_account_id = state.config.read().await.active_account_id.clone();
    let chats = state
        .db
        .list_chats_for_account(&active_account_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "chats": chats, "account_id": active_account_id })))
}

#[derive(Debug, Deserialize)]
struct CreateChatReq {
    title: Option<String>,
    reuse_for_workspace: Option<bool>,
}

async fn create_chat(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateChatReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let cfg = state.config.read().await.clone();
    let ws_str = cfg.workspace_dir.display().to_string();

    if req.reuse_for_workspace == Some(true) {
        if let Ok(Some(existing)) = state
            .db
            .find_latest_chat_for_workspace(&cfg.active_account_id, &ws_str)
        {
            return Ok(Json(json!({ "chat": existing, "resumed": true })));
        }
    }

    let title = req.title.unwrap_or_else(|| "New Coding Session".into());
    let chat = state
        .db
        .create_chat_for_account(
            &cfg.active_account_id,
            &title,
            &cfg.active_model_id,
            cfg.thinking_level.label(),
            cfg.agent_mode,
            &ws_str,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(json!({ "chat": chat, "resumed": false })))
}

async fn get_chat_messages(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let chat = state
        .db
        .get_chat(&chat_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let messages = state
        .db
        .list_messages(&chat_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut estimated_tokens = 0usize;
    if let Some(ref c) = chat {
        let p = PathBuf::from(&c.workspace_dir);
        if p.exists() && p.is_dir() {
            state.config.write().await.workspace_dir = p;
        }
        let uncompacted = state
            .db
            .list_messages_after_rowid(&chat_id, c.compacted_up_to_rowid)
            .unwrap_or_default();
        estimated_tokens =
            crate::agent::context::estimate_active_thread_tokens(c, &uncompacted);
    }

    let cfg = state.config.read().await.clone();
    Ok(Json(json!({
        "chat": chat,
        "messages": messages,
        "estimated_tokens": estimated_tokens,
        "workspace_dir": cfg.workspace_dir
    })))
}

#[derive(Debug, Deserialize)]
struct UploadAttachmentReq {
    filename: String,
    mime_type: Option<String>,
    data_base64: String,
}

async fn upload_attachment(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UploadAttachmentReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let raw_b64 = req
        .data_base64
        .split_once(',')
        .map(|(_, rhs)| rhs)
        .unwrap_or(&req.data_base64);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw_b64.trim())
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid base64 upload: {e}")))?;

    let safe_name: String = req
        .filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_name = if safe_name.is_empty() {
        "attachment.bin".to_string()
    } else {
        safe_name
    };
    let stored_name = format!("{}_{}", &Uuid::new_v4().simple().to_string()[..8], safe_name);
    let attach_dir = state.data_dir.join("attachments");
    tokio::fs::create_dir_all(&attach_dir)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let full_path = attach_dir.join(&stored_name);
    tokio::fs::write(&full_path, &bytes)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mime = req
        .mime_type
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let lower = safe_name.to_lowercase();
    let is_image = mime.starts_with("image/")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif");

    let attachment = AttachmentRef {
        path: full_path.display().to_string(),
        name: req.filename,
        mime_type: mime,
        is_image,
        preview_url: Some(format!("/api/attachments/{stored_name}")),
    };

    Ok(Json(json!({ "ok": true, "attachment": attachment, "size": bytes.len() })))
}

async fn serve_attachment(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err((StatusCode::BAD_REQUEST, "Invalid filename".into()));
    }
    let full_path = state.data_dir.join("attachments").join(&filename);
    let bytes = tokio::fs::read(&full_path)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "Attachment not found".into()))?;
    let lower = filename.to_lowercase();
    let ct = if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    };
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ct)
        .body(Body::from(bytes))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct RenameChatReq {
    title: String,
}

async fn rename_chat(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
    Json(req): Json<RenameChatReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Title cannot be empty".into()));
    }
    state
        .db
        .update_chat_meta(&chat_id, Some(title), None)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "title": title })))
}

async fn delete_chat(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    state
        .db
        .delete_chat(&chat_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct SendMessageReq {
    prompt: String,
    #[serde(default)]
    attachments: Vec<AttachmentRef>,
}

async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
    Json(req): Json<SendMessageReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let prompt = req.prompt.trim().to_string();
    if prompt.is_empty() && req.attachments.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Prompt cannot be empty".into()));
    }

    let state_task = state.clone();
    let cid = chat_id.clone();
    let attachments = req.attachments;
    tokio::spawn(async move {
        if let Err(e) = run_chat_turn(state_task.clone(), cid.clone(), prompt, attachments).await {
            state_task.emit(UiEvent::Error {
                chat_id: Some(cid),
                message: e.to_string(),
            });
        }
    });

    Ok(Json(json!({ "accepted": true })))
}

#[derive(Debug, Deserialize)]
struct RetryMessageReq {
    message_id: String,
    mode: Option<String>, // "try_again" | "shorter" | "longer"
    target_account_id: Option<String>,
    force_branch: Option<bool>,
}

async fn retry_message(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
    Json(req): Json<RetryMessageReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mode = req.mode.unwrap_or_else(|| "try_again".into());
    let force_branch = req.force_branch.unwrap_or(false);
    let state_task = state.clone();
    let cid = chat_id.clone();
    tokio::spawn(async move {
        if let Err(e) = retry_message_turn(
            state_task.clone(),
            cid.clone(),
            req.message_id,
            mode,
            req.target_account_id,
            force_branch,
        )
        .await
        {
            state_task.emit(UiEvent::Error {
                chat_id: Some(cid),
                message: e.to_string(),
            });
        }
    });

    Ok(Json(json!({ "accepted": true })))
}

#[derive(Debug, Deserialize)]
struct EditMessageReq {
    message_id: String,
    prompt: String,
}

async fn edit_message(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
    Json(req): Json<EditMessageReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let prompt = req.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Edited prompt cannot be empty".into()));
    }
    let state_task = state.clone();
    let cid = chat_id.clone();
    tokio::spawn(async move {
        if let Err(e) = edit_and_resend_turn(
            state_task.clone(),
            cid.clone(),
            req.message_id,
            prompt,
        )
        .await
        {
            state_task.emit(UiEvent::Error {
                chat_id: Some(cid),
                message: e.to_string(),
            });
        }
    });

    Ok(Json(json!({ "accepted": true })))
}

#[derive(Debug, Deserialize)]
struct ClipboardWriteReq {
    text: String,
}

async fn read_clipboard() -> Result<Json<Value>, (StatusCode, String)> {
    let text = if cfg!(target_os = "macos") {
        let out = tokio::process::Command::new("pbpaste")
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    } else if cfg!(target_os = "windows") {
        let out = tokio::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-Clipboard"])
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        let out = tokio::process::Command::new("sh")
            .args(["-c", "wl-paste -n 2>/dev/null || xclip -selection clipboard -o 2>/dev/null"])
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    Ok(Json(json!({ "ok": true, "text": text })))
}

async fn write_clipboard(
    Json(req): Json<ClipboardWriteReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    use tokio::io::AsyncWriteExt;
    if cfg!(target_os = "macos") {
        let mut child = tokio::process::Command::new("pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(req.text.as_bytes())
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        let _ = child.wait().await;
    } else if cfg!(target_os = "windows") {
        let mut child = tokio::process::Command::new("clip")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(req.text.as_bytes())
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        let _ = child.wait().await;
    } else {
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(req.text.as_bytes())
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        let _ = child.wait().await;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn list_projects(State(state): State<Arc<AppState>>) -> Json<Value> {
    let projects = state.db.list_projects().unwrap_or_default();
    let cfg = state.config.read().await.clone();
    Json(json!({
        "projects": projects,
        "workspace_dir": cfg.workspace_dir,
        "projects_root_dir": cfg.projects_root_dir
    }))
}

#[derive(Debug, Deserialize)]
struct SelectOrCreateProjectReq {
    name: Option<String>,
    folder_path: Option<String>,
}

async fn select_or_create_project(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SelectOrCreateProjectReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let cfg_snap = state.config.read().await.clone();
    let target_path = if let Some(ref fp) = req.folder_path {
        let expanded = if let Some(rest) = fp.strip_prefix("~/") {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(rest)
        } else {
            PathBuf::from(fp)
        };
        std::fs::create_dir_all(&expanded)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Failed to create folder: {e}")))?;
        expanded.canonicalize().unwrap_or(expanded)
    } else if let Some(ref name) = req.name {
        let slug = crate::agent::orchestrator::slugify_project_name(name);
        let p = cfg_snap.projects_root_dir.join(&slug);
        std::fs::create_dir_all(&p)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Failed to create project folder: {e}")))?;
        p.canonicalize().unwrap_or(p)
    } else {
        return Err((StatusCode::BAD_REQUEST, "Provide 'name' or 'folder_path'".into()));
    };

    let dir_str = target_path.display().to_string();
    let proj_name = req.name.unwrap_or_else(|| {
        target_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Project")
            .to_string()
    });
    let slug = crate::agent::orchestrator::slugify_project_name(&proj_name);

    state.config.write().await.workspace_dir = target_path;

    // Reuse existing chat for this workspace on the active Gmail account, or create ONE clean chat for it!
    let chat = match state
        .db
        .find_latest_chat_for_workspace(&cfg_snap.active_account_id, &dir_str)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        Some(existing) => existing,
        None => state
            .db
            .create_chat_for_account(
                &cfg_snap.active_account_id,
                &proj_name,
                &cfg_snap.active_model_id,
                cfg_snap.thinking_level.label(),
                cfg_snap.agent_mode,
                &dir_str,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
    };

    let project = state
        .db
        .upsert_project(&proj_name, &slug, &dir_str, Some(&chat.id), None, None)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let projects = state.db.list_projects().unwrap_or_default();
    let updated_cfg = state.config.read().await.clone();
    Ok(Json(json!({
        "ok": true,
        "project": project,
        "chat": chat,
        "projects": projects,
        "config": updated_cfg
    })))
}

async fn pick_workspace_folder(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let picked = if cfg!(target_os = "macos") {
        let out = tokio::process::Command::new("osascript")
            .args([
                "-e",
                r#"POSIX path of (choose folder with prompt "Select Project Workspace Folder")"#,
            ])
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !out.status.success() {
            return Ok(Json(json!({ "ok": false, "cancelled": true })));
        }
        String::from_utf8_lossy(&out.stdout).trim().trim_end_matches('/').to_string()
    } else if cfg!(target_os = "windows") {
        let out = tokio::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.FolderBrowserDialog; if ($d.ShowDialog() -eq 'OK') { $d.SelectedPath }",
            ])
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            return Ok(Json(json!({ "ok": false, "cancelled": true })));
        }
        s
    } else {
        let out = tokio::process::Command::new("sh")
            .args(["-c", "zenity --file-selection --directory 2>/dev/null || kdialog --getexistingdirectory 2>/dev/null"])
            .output()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            return Ok(Json(json!({ "ok": false, "cancelled": true })));
        }
        s
    };

    if picked.is_empty() {
        return Ok(Json(json!({ "ok": false, "cancelled": true })));
    }

    select_or_create_project(
        State(state),
        Json(SelectOrCreateProjectReq {
            name: None,
            folder_path: Some(picked),
        }),
    )
    .await
}

async fn list_workspace_files(State(state): State<Arc<AppState>>) -> Json<Value> {
    let ws = state.config.read().await.workspace_dir.clone();
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(&ws)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                ".git" | "node_modules" | "target" | "dist" | "build" | ".next" | ".venv" | "__pycache__" | ".ui-scout"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&ws)
            .unwrap_or(entry.path())
            .display()
            .to_string()
            .replace('\\', "/");
        let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        files.push(json!({ "path": rel, "bytes": bytes }));
        if files.len() >= 250 {
            break;
        }
    }
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    Json(json!({ "workspace_dir": ws, "files": files }))
}

#[derive(Debug, Deserialize)]
struct ReadFileQuery {
    path: String,
}

async fn read_workspace_file(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ReadFileQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let ws = state.config.read().await.workspace_dir.clone();
    let target = crate::agent::tools::resolve_sandboxed_path(&ws, &q.path)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let content = tokio::fs::read_to_string(&target)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(json!({ "path": q.path, "content": content })))
}

async fn list_servers(State(state): State<Arc<AppState>>) -> Json<Value> {
    let servers = state.list_running_servers().await;
    Json(json!({ "servers": servers }))
}

#[derive(Debug, Deserialize)]
struct VerifyWorkspaceReq {
    chat_id: Option<String>,
}

async fn verify_workspace_endpoint(
    State(state): State<Arc<AppState>>,
    Json(req): Json<VerifyWorkspaceReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let ws = state.config.read().await.workspace_dir.clone();
    let cid = req.chat_id.unwrap_or_else(|| "manual_verify".into());
    let outcome = crate::agent::runner::verify_project_end_to_end(&state, &cid, &ws)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let servers = state.list_running_servers().await;
    Ok(Json(json!({ "ok": true, "outcome": outcome, "servers": servers })))
}

#[derive(Debug, Deserialize)]
struct StopServerReq {
    workspace_dir: Option<String>,
}

async fn stop_server_endpoint(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StopServerReq>,
) -> Json<Value> {
    let ws = req
        .workspace_dir
        .map(PathBuf::from)
        .unwrap_or(state.config.read().await.workspace_dir.clone());
    let stopped = crate::agent::runner::stop_project_server(&state, &ws).await;
    let servers = state.list_running_servers().await;
    Json(json!({ "ok": true, "stopped": stopped, "servers": servers }))
}

#[derive(Debug, Deserialize)]
struct OpenPreviewReq {
    url: String,
    in_split_pane: Option<bool>,
}

async fn open_preview_url(
    State(state): State<Arc<AppState>>,
    Json(req): Json<OpenPreviewReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if req.in_split_pane == Some(true) && state.desktop_tx.is_some() {
        let st = state.clone();
        let url = req.url.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::browser::devpane::navigate(&st, &url).await {
                tracing::warn!("Dev browser navigate to {url}: {e}");
            }
        });
        return Ok(Json(json!({ "ok": true, "opened": "dev_browser" })));
    }
    let open_bin = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = tokio::process::Command::new(open_bin).arg(&req.url).spawn();
    Ok(Json(json!({ "ok": true, "opened": "external_browser" })))
}

async fn git_status_endpoint(State(state): State<Arc<AppState>>) -> Json<Value> {
    let ws = state.config.read().await.workspace_dir.clone();
    let is_repo = ws.join(".git").exists();
    if !is_repo {
        return Json(json!({ "is_repo": false, "branch": null, "status": "", "changed_count": 0 }));
    }
    let res = crate::agent::runner::run_logged_command(
        None,
        None,
        &ws,
        "git status --porcelain -b",
        15,
    )
    .await;
    match res {
        Ok(r) => {
            let mut lines = r.output.lines();
            let head_line = lines.next().unwrap_or("");
            let branch = head_line
                .strip_prefix("## ")
                .unwrap_or(head_line)
                .split("...")
                .next()
                .unwrap_or("main")
                .to_string();
            let rest: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).collect();
            Json(json!({
                "is_repo": true,
                "branch": branch,
                "changed_count": rest.len(),
                "status": rest.join("\n")
            }))
        }
        Err(e) => Json(json!({ "is_repo": true, "error": e.to_string(), "changed_count": 0 })),
    }
}

#[derive(Debug, Deserialize)]
struct GitActionReq {
    action: String, // "init" | "commit" | "pull" | "push" | "diff"
    message: Option<String>,
    remote_url: Option<String>,
}

async fn git_action_endpoint(
    State(state): State<Arc<AppState>>,
    Json(req): Json<GitActionReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let ws = state.config.read().await.workspace_dir.clone();
    let out = match req.action.as_str() {
        "init" => {
            let r = crate::agent::runner::run_logged_command(
                Some(&state),
                None,
                &ws,
                "git init -b main",
                20,
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if let Some(remote) = req.remote_url.as_deref().filter(|s| !s.trim().is_empty()) {
                let _ = tokio::process::Command::new("git")
                    .args(["remote", "add", "origin", remote.trim()])
                    .current_dir(&ws)
                    .env("PATH", crate::agent::runner::enriched_env_path())
                    .output()
                    .await;
            }
            r.output
        }
        "diff" => {
            crate::agent::runner::run_logged_command(None, None, &ws, "git diff", 20)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .output
        }
        "commit" => {
            let msg = req
                .message
                .as_deref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("Update via GeminiCode");
            let _ =
                crate::agent::runner::run_logged_command(Some(&state), None, &ws, "git add -A", 25)
                    .await;
            let o = tokio::process::Command::new("git")
                .args(["commit", "-m", msg])
                .current_dir(&ws)
                .env("PATH", crate::agent::runner::enriched_env_path())
                .output()
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&o.stdout).trim(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
            if !o.status.success() {
                return Err((StatusCode::BAD_REQUEST, combined.trim().to_string()));
            }
            combined
        }
        "pull" => {
            let r = crate::agent::runner::run_logged_command(
                Some(&state),
                None,
                &ws,
                "git pull --rebase",
                60,
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if !r.success {
                return Err((StatusCode::BAD_REQUEST, r.output));
            }
            r.output
        }
        "push" => {
            let r = crate::agent::runner::run_logged_command(
                Some(&state),
                None,
                &ws,
                "git push -u origin HEAD",
                60,
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if !r.success {
                return Err((StatusCode::BAD_REQUEST, r.output));
            }
            r.output
        }
        other => return Err((StatusCode::BAD_REQUEST, format!("Unknown git action '{other}'"))),
    };

    Ok(Json(json!({ "ok": true, "output": out.trim() })))
}

async fn compact_chat_endpoint(
    State(state): State<Arc<AppState>>,
    Path(chat_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let ws = state.config.read().await.workspace_dir.clone();
    let ledger = crate::agent::orchestrator::maybe_compact_chat_context(&state, &chat_id, &ws, true)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let tokens_after = ledger.as_deref().map(|s| (s.len() + 3) / 4).unwrap_or(0);
    Ok(Json(json!({
        "ok": true,
        "compacted_tokens": tokens_after,
        "ledger": ledger
    })))
}

async fn stop_generation(State(state): State<Arc<AppState>>) -> Json<Value> {
    // The build, repair and agent loops watch the app-wide flag; the browser has its own.
    // Set both, or parallel repair waves keep running after Stop.
    state.request_stop();
    state.browser.stop_active_generation(&state).await;
    Json(json!({ "stopped": true }))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_client(socket, state))
}

async fn handle_ws_client(mut socket: WebSocket, state: Arc<AppState>) {
    let mut rx = state.events_tx.subscribe();
    while let Ok(evt) = rx.recv().await {
        if let Ok(txt) = serde_json::to_string(&evt) {
            if socket.send(Message::Text(txt)).await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_multi_gmail_http_api_flow() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let state = AppState::new(db, dir.path().to_path_buf(), None);
        let addr = spawn_http_server(state, 0).await.unwrap();
        let base = format!("http://{}", addr);
        let client = reqwest::Client::new();

        // 1. UI serves with Gmail Accounts sidebar switcher
        let html = client.get(format!("{base}/classic")).send().await.unwrap().text().await.unwrap();
        assert!(html.contains("Gmail Accounts"));
        assert!(html.contains("switchGmailAccount"));

        // 2. Initial state has default account
        let st: Value = client
            .get(format!("{base}/api/state"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["active_account_id"], "default");
        assert_eq!(st["accounts"].as_array().unwrap().len(), 1);

        // 3. Add a second Gmail account (without launching Chrome in unit test)
        let created: Value = client
            .post(format!("{base}/api/accounts"))
            .json(&json!({ "label": "work@gmail.com", "open_login": false }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created["ok"], true);
        let acct2_id = created["account"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["active_account_id"], acct2_id);
        assert_eq!(created["accounts"].as_array().unwrap().len(), 2);

        // 4. Create a chat under account 2 and verify chat isolation
        let chat_resp: Value = client
            .post(format!("{base}/api/chats"))
            .json(&json!({ "title": "Work Repo" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(chat_resp["chat"]["account_id"], acct2_id);

        let acct2_chats: Value = client
            .get(format!("{base}/api/chats"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(acct2_chats["chats"].as_array().unwrap().len(), 1);

        // 5. Switch back to default account -> sees 0 chats
        let sw: Value = client
            .post(format!("{base}/api/accounts/default/select"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sw["active_account_id"], "default");
        assert_eq!(sw["chats"].as_array().unwrap().len(), 0);

        // 6. Delete second account
        let del: Value = client
            .delete(format!("{base}/api/accounts/{acct2_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del["ok"], true);
        assert_eq!(del["accounts"].as_array().unwrap().len(), 1);
    }
}


async fn dev_browser_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "status": state.dev_pane_status() }))
}

#[derive(Debug, Deserialize)]
struct DevBrowserActionReq {
    action: String,
    url: Option<String>,
    #[serde(default)]
    rect: Option<[f64; 4]>,
}

/// User-driven controls for the in-window Dev Browser pane (toolbar buttons and URL bar).
async fn dev_browser_action(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DevBrowserActionReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    use crate::browser::devpane;
    let bad = |e: anyhow::Error| (StatusCode::BAD_REQUEST, e.to_string());
    let Some(tx) = state.desktop_tx.clone() else {
        return Err((
            StatusCode::CONFLICT,
            "The in-window browser needs the desktop app.".into(),
        ));
    };
    let send = |cmd: DesktopCommand| {
        tx.send(cmd)
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Desktop event loop closed".to_string()))
    };
    match req.action.as_str() {
        "show" => send(DesktopCommand::DevPaneShow(true))?,
        "hide" => send(DesktopCommand::DevPaneShow(false))?,
        "toggle" => send(DesktopCommand::DevPaneShow(!state.dev_pane_status().visible))?,
        "reload" => send(DesktopCommand::DevPaneReload)?,
        "rect" => send(DesktopCommand::DevPaneRect(req.rect.map(|r| (r[0], r[1], r[2], r[3]))))?,
        "back" | "forward" => {
            let js = if req.action == "back" { "history.back()" } else { "history.forward()" };
            send(DesktopCommand::DevPaneEval { script: js.to_string() })?;
        }
        "navigate" => {
            let raw = req.url.as_deref().unwrap_or("").to_string();
            let ws = state.config.read().await.workspace_dir.clone();
            let url = devpane::normalize_url(&state, &ws, &raw).map_err(bad)?;
            send(DesktopCommand::DevPaneShow(true))?;
            send(DesktopCommand::DevPaneNavigate(url.clone()))?;
            return Ok(Json(json!({ "ok": true, "url": url })));
        }
        other => return Err((StatusCode::BAD_REQUEST, format!("Unknown action '{other}'"))),
    }
    Ok(Json(json!({ "ok": true })))
}

/// Serves files from the active workspace so the Dev Browser can open static builds
/// (`index.html`, `dist/`) with working relative asset paths.
async fn serve_workspace_preview(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let ws = state.config.read().await.workspace_dir.clone();
    let mut full = crate::agent::tools::resolve_sandboxed_path(&ws, &path)
        .map_err(|e| (StatusCode::FORBIDDEN, e.to_string()))?;
    if full.is_dir() {
        full = full.join("index.html");
    }
    let bytes = tokio::fs::read(&full)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, format!("Not found: {path}")))?;
    let ext = full
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ct = match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    Response::builder()
        .header(header::CONTENT_TYPE, ct)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// UI interaction records (clicks, copy, paste, sends, errors) batched by the front-end.
async fn ui_log_endpoint(Json(batch): Json<Value>) -> Json<Value> {
    let items = match batch.get("events").and_then(|v| v.as_array()) {
        Some(a) => a.clone(),
        None => vec![batch],
    };
    let n = items.len().min(500);
    for item in items.into_iter().take(500) {
        crate::eventlog::record("ui", item);
    }
    Json(json!({ "ok": true, "logged": n }))
}

/// The top-bar kill button: stops every server the app started plus anything else listening from the
/// current project folder, then reports what was stopped.
async fn kill_all_servers_endpoint(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut stopped: Vec<String> = Vec::new();
    let tracked: Vec<String> = state.running_servers.read().await.keys().cloned().collect();
    for ws in tracked {
        stopped.extend(crate::agent::procs::stop_workspace_servers(&state, &PathBuf::from(&ws)).await);
    }
    let current = state.config.read().await.workspace_dir.clone();
    stopped.extend(crate::agent::procs::stop_workspace_servers(&state, &current).await);
    stopped.dedup();
    crate::eventlog::record("kill_all_servers", json!({ "stopped": stopped }));
    let servers = state.list_running_servers().await;
    Json(json!({ "ok": true, "stopped": stopped, "servers": servers }))
}

#[cfg(test)]
mod embedded_ui_tests {
    #[tokio::test]
    async fn ui_is_embedded() {
        let html = super::read_ui("index.html").await.expect("index.html embedded");
        let html = String::from_utf8_lossy(&html);
        let asset = html.split("/_next/").nth(1).and_then(|r| r.split('"').next()).expect("asset ref");
        assert!(super::read_ui(&format!("_next/{asset}")).await.is_some(), "asset {asset} missing");
    }
}
