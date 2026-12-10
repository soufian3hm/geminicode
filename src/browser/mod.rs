pub mod bundled;
pub mod cdp;
pub mod devpane;
pub mod healer;

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};
use uuid::Uuid;

use crate::browser::cdp::{ChromeRunMode, TrustedChromeEngine};
use crate::browser::healer::{
    normalize_discovered_models, parse_rate_limit_message, parse_thinking_levels, RawDomModelItem,
};
use crate::db::GmailAccount;
use crate::state::{
    AppState, AuthStatus, BrowserEngineKind, DesktopCommand, GeminiModelInfo, ThinkingLevel,
    UiEvent,
};

pub const GEMINI_DOM_BRIDGE_JS: &str = include_str!("gemini_dom.js");

pub struct GeminiBrowserController {
    data_dir: PathBuf,
    chrome_pool: RwLock<HashMap<String, Arc<TrustedChromeEngine>>>,
    /// Per-account mutex so probes, model syncs, sends, retries, and edits never race on the same tab
    account_locks: RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Accounts currently in interactive visible login flow (watcher auto-tucks them once signed in)
    awaiting_login: RwLock<HashMap<String, bool>>,
    events_tx: broadcast::Sender<UiEvent>,
    cancel_flag: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub struct GeminiTurnResponse {
    pub markdown: String,
    pub thinking_text: Option<String>,
    pub gemini_url: Option<String>,
    pub model_used: String,
    pub thinking_used: ThinkingLevel,
    pub elapsed_ms: u64,
    pub method: String,
}

impl GeminiBrowserController {
    pub fn new(
        data_dir: PathBuf,
        events_tx: broadcast::Sender<UiEvent>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        Self {
            data_dir,
            chrome_pool: RwLock::new(HashMap::new()),
            account_locks: RwLock::new(HashMap::new()),
            awaiting_login: RwLock::new(HashMap::new()),
            events_tx,
            cancel_flag,
        }
    }

    pub async fn lock_for_account(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        // Each parallel worker tab is its own lane; the main tab keeps the per-account lock.
        let lane = match crate::state::WORKER_TAB.try_with(|t| t.clone()) {
            Ok(tab) => format!("{account_id}#{tab}"),
            Err(_) => account_id.to_string(),
        };
        let account_id = lane.as_str();
        {
            let map = self.account_locks.read().await;
            if let Some(m) = map.get(account_id) {
                return m.clone();
            }
        }
        let mut map = self.account_locks.write().await;
        map.entry(account_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Returns (or lazily initializes) the isolated TrustedChromeEngine for a specific Gmail account.
    pub async fn chrome_for_account(&self, account: &GmailAccount) -> Arc<TrustedChromeEngine> {
        {
            let pool = self.chrome_pool.read().await;
            if let Some(eng) = pool.get(&account.id) {
                return eng.clone();
            }
        }
        let profile_path = self.data_dir.join(&account.profile_dir);
        let eng = Arc::new(TrustedChromeEngine::new(profile_path, account.cdp_port));
        let mut pool = self.chrome_pool.write().await;
        pool.entry(account.id.clone()).or_insert(eng).clone()
    }

    pub async fn account_mode_label(&self, account_id: &str) -> String {
        let eng_opt = self.chrome_pool.read().await.get(account_id).cloned();
        if let Some(eng) = eng_opt {
            eng.mode_label().await
        } else {
            "idle".to_string()
        }
    }

    pub async fn active_chrome(&self, state: &Arc<AppState>) -> Result<Arc<TrustedChromeEngine>> {
        let acct = state.active_account().await?;
        Ok(self.chrome_for_account(&acct).await)
    }

    pub async fn shutdown_account(&self, account_id: &str) {
        self.awaiting_login.write().await.remove(account_id);
        let removed = self.chrome_pool.write().await.remove(account_id);
        if let Some(eng) = removed {
            eng.close().await;
        }
    }

    pub async fn shutdown_all(&self) {
        let engines: Vec<Arc<TrustedChromeEngine>> =
            self.chrome_pool.read().await.values().cloned().collect();
        for eng in engines {
            eng.close().await;
        }
    }

    pub fn gemini_home_url_for(account: &GmailAccount, engine: &BrowserEngineKind) -> String {
        match engine {
            BrowserEngineKind::TrustedChrome => "https://gemini.google.com/app".to_string(),
            BrowserEngineKind::EmbeddedWebView => {
                format!("https://gemini.google.com/u/{}/app", account.authuser_index)
            }
        }
    }

    /// Switches Chrome between visible interactive window and 100% invisible `--headless=new` background mode.
    pub async fn set_chrome_visibility(&self, state: &Arc<AppState>, visible: bool) -> Result<()> {
        let acct = state.active_account().await?;
        let chrome = self.chrome_for_account(&acct).await;
        if visible {
            chrome.open_visible_window().await?;
            // Mark for watcher if not yet authenticated
            let is_authed = matches!(*state.auth_status.read().await, AuthStatus::Authenticated);
            if !is_authed {
                self.awaiting_login.write().await.insert(acct.id.clone(), true);
            }
        } else {
            self.awaiting_login.write().await.remove(&acct.id);
            chrome.switch_to_headless().await?;
        }
        state.emit_accounts_updated().await;
        Ok(())
    }

    /// Evaluates an expression on the active browser engine (Trusted Chrome CDP or Embedded Wry WebView).
    pub async fn eval_bridge(&self, state: &Arc<AppState>, js_expr: &str) -> Result<Value> {
        let engine = state.config.read().await.engine.clone();
        match engine {
            BrowserEngineKind::TrustedChrome => {
                let chrome = self.active_chrome(state).await?;
                chrome.eval_js_on_gemini(GEMINI_DOM_BRIDGE_JS, js_expr).await
            }
            BrowserEngineKind::EmbeddedWebView => {
                let Some(tx) = &state.desktop_tx else {
                    return Err(anyhow!(
                        "Embedded WebView is only available in Desktop GUI mode; switch engine to TrustedChrome."
                    ));
                };
                let req_id = Uuid::new_v4().to_string();
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                {
                    let mut waiters = state.embedded_ipc_Waiters.write().await;
                    waiters.insert(req_id.clone(), reply_tx);
                }

                let wrapped = format!(
                    "(async () => {{
                        try {{
                            if (!location.hostname.includes('accounts.google.com')) {{
                                {bridge}
                            }}
                            const res = location.hostname.includes('accounts.google.com')
                                ? {{ __login_required: true, url: location.href }}
                                : await ({expr});
                            window.ipc.postMessage(JSON.stringify({{ request_id: '{req_id}', ok: true, value: res }}));
                        }} catch (err) {{
                            window.ipc.postMessage(JSON.stringify({{ request_id: '{req_id}', ok: false, error: String(err) }}));
                        }}
                    }})();",
                    bridge = GEMINI_DOM_BRIDGE_JS,
                    expr = js_expr,
                    req_id = req_id
                );

                tx.send(DesktopCommand::EvalEmbedded {
                    request_id: req_id.clone(),
                    script: wrapped,
                })
                .map_err(|_| anyhow!("Desktop event loop closed"))?;

                let val = tokio::time::timeout(Duration::from_secs(20), reply_rx)
                    .await
                    .map_err(|_| anyhow!("Timed out waiting for Embedded WebView response"))??;

                if let Some(err) = val.get("__ipc_error").and_then(|v| v.as_str()) {
                    return Err(anyhow!("Embedded WebView JS error: {}", err));
                }

                if val.get("__login_required").and_then(|v| v.as_bool()) == Some(true) {
                    return Err(anyhow!(
                        "LOGIN_REQUIRED: Complete Google Sign-In inside the Embedded Browser pane."
                    ));
                }
                Ok(val)
            }
        }
    }

    pub async fn navigate_to(&self, state: &Arc<AppState>, url: &str) -> Result<()> {
        let engine = state.config.read().await.engine.clone();
        match engine {
            BrowserEngineKind::TrustedChrome => {
                let chrome = self.active_chrome(state).await?;
                chrome.navigate(url).await
            }
            BrowserEngineKind::EmbeddedWebView => {
                if let Some(tx) = &state.desktop_tx {
                    let _ = tx.send(DesktopCommand::NavigateEmbedded(url.to_string()));
                }
                Ok(())
            }
        }
    }

    pub async fn open_login_window(&self, state: &Arc<AppState>) -> Result<()> {
        let engine = state.config.read().await.engine.clone();
        let acct = state.active_account().await?;
        match engine {
            BrowserEngineKind::TrustedChrome => {
                let chrome = self.chrome_for_account(&acct).await;
                chrome.open_visible_window().await?;
                // Watcher will automatically detect login completion & switch Chrome to invisible background mode!
                self.awaiting_login.write().await.insert(acct.id.clone(), true);
                state.emit_accounts_updated().await;
            }
            BrowserEngineKind::EmbeddedWebView => {
                state.config.write().await.embedded_browser_visible = true;
                if let Some(tx) = &state.desktop_tx {
                    let _ = tx.send(DesktopCommand::SetEmbeddedVisible(true));
                    let target_url = if acct.authuser_index > 0 && acct.email.is_none() {
                        format!(
                            "https://accounts.google.com/AddSession?continue=https://gemini.google.com/u/{}/app",
                            acct.authuser_index
                        )
                    } else {
                        Self::gemini_home_url_for(&acct, &engine)
                    };
                    let _ = tx.send(DesktopCommand::NavigateEmbedded(target_url));
                }
            }
        }
        Ok(())
    }

    /// Probes a specific Gmail account directly via its isolated Chrome engine (without needing it to be active).
    /// When `auto_headless_on_auth` is true and Chrome is Visible, automatically switches it to invisible `--headless=new`
    /// once login succeeds!
    pub async fn probe_account_chrome(
        &self,
        state: &Arc<AppState>,
        account: &GmailAccount,
        launch_if_idle: bool,
        auto_headless_on_auth: bool,
    ) -> Result<AuthStatus> {
        let acct_lock = self.lock_for_account(&account.id).await;
        let _op_guard = acct_lock.lock().await;

        let chrome = self.chrome_for_account(account).await;
        let live_mode = chrome.detect_live_mode().await;
        if live_mode == ChromeRunMode::Idle && !launch_if_idle {
            return Ok(AuthStatus::Unknown);
        }

        // Launch invisibly (`--headless=new`) if idle
        if live_mode == ChromeRunMode::Idle {
            chrome.ensure_launched(false).await?;
        }

        let auth_val = match chrome
            .eval_js_on_gemini(
                GEMINI_DOM_BRIDGE_JS,
                "window.__GEMINICODE_BRIDGE__.checkAuthState()",
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("LOGIN_REQUIRED") {
                    state
                        .update_account_runtime(&account.id, AuthStatus::LoginRequired, None, None)
                        .await;
                    state.emit_accounts_updated().await;
                    return Ok(AuthStatus::LoginRequired);
                }
                return Err(e);
            }
        };

        let is_authed = auth_val
            .get("authenticated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !is_authed {
            state
                .update_account_runtime(&account.id, AuthStatus::LoginRequired, None, None)
                .await;
            state.emit_accounts_updated().await;
            return Ok(AuthStatus::LoginRequired);
        }

        // Authenticated! Grab email + models + thinking levels + plan tier
        let mut detected_email = auth_val
            .get("account_email")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| s.contains('@'));
        let mut detected_tier = auth_val
            .get("plan_tier")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let scan_res = chrome
            .eval_js_on_gemini(
                GEMINI_DOM_BRIDGE_JS,
                "window.__GEMINICODE_BRIDGE__.scanModelsAndThinking(null, null, false)",
            )
            .await
            .ok();

        let mut discovered_models: Option<Vec<GeminiModelInfo>> = None;
        let mut discovered_thinking: Option<Vec<ThinkingLevel>> = None;

        if let Some(ref sr) = scan_res {
            if detected_email.is_none() {
                detected_email = sr
                    .get("account_email")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| s.contains('@'));
            }
            if let Some(t) = sr.get("plan_tier").and_then(|v| v.as_str()) {
                detected_tier = Some(t.to_string());
            }
            if let Some(raw_arr) = sr.get("models") {
                if let Ok(raw_items) = serde_json::from_value::<Vec<RawDomModelItem>>(raw_arr.clone()) {
                    if !raw_items.is_empty() {
                        discovered_models = Some(normalize_discovered_models(&raw_items));
                    }
                }
            }
            if let Some(raw_lvls) = sr.get("thinking_levels") {
                if let Ok(lvls) = serde_json::from_value::<Vec<String>>(raw_lvls.clone()) {
                    discovered_thinking = Some(parse_thinking_levels(&lvls));
                }
            }
        }

        if let Some(ref em) = detected_email {
            let _ = state.db.update_account_identity(&account.id, Some(em), None);
        }
        if let Some(ref tier) = detected_tier {
            let _ = state.db.update_account_tier(&account.id, tier);
        }

        state
            .update_account_runtime(
                &account.id,
                AuthStatus::Authenticated,
                discovered_models.clone(),
                discovered_thinking.clone(),
            )
            .await;

        // If this account was waiting in Visible Login mode, seamlessly transition to invisible --headless=new!
        let was_awaiting = self
            .awaiting_login
            .write()
            .await
            .remove(&account.id)
            .unwrap_or(false);
        if auto_headless_on_auth && (was_awaiting || chrome.detect_live_mode().await == ChromeRunMode::Visible) {
            let _ = chrome.switch_to_headless().await;
        }

        let cfg = state.config.read().await.clone();
        if cfg.active_account_id == account.id {
            let models_snap = state.models.read().await.clone();
            let thinking_snap = state.supported_thinking.read().await.clone();
            let label = detected_email
                .as_deref()
                .or(account.email.as_deref())
                .unwrap_or(&account.label);
            state.emit(UiEvent::ModelsUpdated {
                models: models_snap,
                thinking_level: cfg.thinking_level.clone(),
                supported_thinking_levels: thinking_snap,
            });
            state.emit(UiEvent::StatusUpdate {
                auth: AuthStatus::Authenticated,
                engine: cfg.engine,
                active_model: cfg.active_model_id,
                thinking_level: cfg.thinking_level,
                browser_connected: true,
                status_text: format!("Connected in background · {label}"),
            });
        }
        state.emit_accounts_updated().await;

        Ok(AuthStatus::Authenticated)
    }

    /// Background watcher: probes all linked accounts silently on startup in `--headless=new` mode,
    /// then watches any account in visible Login mode every 2.5s so login is detected automatically
    /// and transitioned seamlessly into invisible background execution.
    pub fn start_background_watcher(state: Arc<AppState>) {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;

            // Initial silent discovery for ALL configured accounts (active account first!)
            if let Ok(mut accounts) = state.db.list_accounts() {
                let active_id = state.effective_account_id().await;
                accounts.sort_by_key(|a| if a.id == active_id { 0 } else { 1 });

                for acct in accounts {
                    let eng = state.config.read().await.engine.clone();
                    if eng != BrowserEngineKind::TrustedChrome {
                        break;
                    }
                    let _ = state
                        .browser
                        .probe_account_chrome(&state, &acct, true, true)
                        .await;
                }
            }

            // Continuous lightweight watcher for accounts completing login in visible Chrome
            loop {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                let eng = state.config.read().await.engine.clone();
                if eng != BrowserEngineKind::TrustedChrome {
                    continue;
                }

                let awaiting_ids: Vec<String> = state
                    .browser
                    .awaiting_login
                    .read()
                    .await
                    .keys()
                    .cloned()
                    .collect();

                for acct_id in awaiting_ids {
                    if let Ok(Some(acct)) = state.db.get_account(&acct_id) {
                        let _ = state
                            .browser
                            .probe_account_chrome(&state, &acct, false, true)
                            .await;
                    }
                }
            }
        });
    }

    /// Checks Google login state and auto-discovers available/locked models + thinking levels for the active account.
    pub async fn sync_auth_and_models(
        &self,
        state: &Arc<AppState>,
        apply_selection: bool,
    ) -> Result<Vec<GeminiModelInfo>> {
        let active_id = state.effective_account_id().await;
        let acct_lock = self.lock_for_account(&active_id).await;
        let _op_guard = acct_lock.lock().await;

        let auth_val = match self
            .eval_bridge(state, "window.__GEMINICODE_BRIDGE__.checkAuthState()")
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("LOGIN_REQUIRED") {
                    *state.auth_status.write().await = AuthStatus::LoginRequired;
                    state.snapshot_active_account_runtime().await;
                    let cfg = state.config.read().await;
                    state.emit(UiEvent::StatusUpdate {
                        auth: AuthStatus::LoginRequired,
                        engine: cfg.engine.clone(),
                        active_model: cfg.active_model_id.clone(),
                        thinking_level: cfg.thinking_level.clone(),
                        browser_connected: true,
                        status_text: "Sign in required — click Login next to your Gmail account"
                            .into(),
                    });
                    state.emit_accounts_updated().await;
                }
                return Err(e);
            }
        };

        let is_authed = auth_val
            .get("authenticated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !is_authed {
            *state.auth_status.write().await = AuthStatus::LoginRequired;
            state.snapshot_active_account_runtime().await;
            let cfg = state.config.read().await;
            state.emit(UiEvent::StatusUpdate {
                auth: AuthStatus::LoginRequired,
                engine: cfg.engine.clone(),
                active_model: cfg.active_model_id.clone(),
                thinking_level: cfg.thinking_level.clone(),
                browser_connected: true,
                status_text: "Sign in to Gemini to activate background mode".into(),
            });
            state.emit_accounts_updated().await;
            return Ok(state.models.read().await.clone());
        }

        *state.auth_status.write().await = AuthStatus::Authenticated;

        let active_account_id = state.effective_account_id().await;
        let mut detected_email = auth_val
            .get("account_email")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| s.contains('@'));
        let mut detected_tier = auth_val
            .get("plan_tier")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let (target_model, target_thinking) = if apply_selection {
            let cfg = state.config.read().await;
            (
                serde_json::to_string(&cfg.active_model_id)?,
                serde_json::to_string(cfg.thinking_level.label())?,
            )
        } else {
            ("null".to_string(), "null".to_string())
        };

        let scan_expr = format!(
            "window.__GEMINICODE_BRIDGE__.scanModelsAndThinking({}, {}, false)",
            target_model, target_thinking
        );
        let scan_res = self.eval_bridge(state, &scan_expr).await?;

        if detected_email.is_none() {
            detected_email = scan_res
                .get("account_email")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| s.contains('@'));
        }
        if let Some(t) = scan_res.get("plan_tier").and_then(|v| v.as_str()) {
            detected_tier = Some(t.to_string());
        }
        if let Some(ref em) = detected_email {
            let _ = state
                .db
                .update_account_identity(&active_account_id, Some(em), None);
        }
        if let Some(ref tier) = detected_tier {
            let _ = state.db.update_account_tier(&active_account_id, tier);
        }

        if let Some(raw_arr) = scan_res.get("models") {
            if let Ok(raw_items) = serde_json::from_value::<Vec<RawDomModelItem>>(raw_arr.clone()) {
                if !raw_items.is_empty() {
                    let discovered = normalize_discovered_models(&raw_items);
                    *state.models.write().await = discovered;
                    state.refresh_cooldown_states().await;
                }
            }
        }

        if let Some(raw_lvls) = scan_res.get("thinking_levels") {
            if let Ok(lvls) = serde_json::from_value::<Vec<String>>(raw_lvls.clone()) {
                let parsed = parse_thinking_levels(&lvls);
                *state.supported_thinking.write().await = parsed;
            }
        }

        state.snapshot_active_account_runtime().await;
        let models_snapshot = state.models.read().await.clone();
        let supported_thinking = state.supported_thinking.read().await.clone();
        let cfg = state.config.read().await.clone();
        let status_label = detected_email
            .as_deref()
            .map(|e| format!("Connected in background · {e}"))
            .unwrap_or_else(|| "Connected to Gemini Subscription".into());

        state.emit(UiEvent::ModelsUpdated {
            models: models_snapshot.clone(),
            thinking_level: cfg.thinking_level.clone(),
            supported_thinking_levels: supported_thinking,
        });

        state.emit(UiEvent::StatusUpdate {
            auth: AuthStatus::Authenticated,
            engine: cfg.engine,
            active_model: cfg.active_model_id,
            thinking_level: cfg.thinking_level,
            browser_connected: true,
            status_text: status_label,
        });

        state.emit_accounts_updated().await;

        Ok(models_snapshot)
    }

    pub async fn stop_active_generation(&self, state: &Arc<AppState>) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        let _ = self
            .eval_bridge(state, "window.__GEMINICODE_BRIDGE__.clickStopGeneration()")
            .await;
    }

    async fn ensure_thread_url(&self, state: &Arc<AppState>, gemini_thread_url: Option<&str>) -> Result<()> {
        let current = self
            .eval_bridge(state, "location.href")
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();

        if let Some(url) = gemini_thread_url {
            if current != url {
                self.navigate_to(state, url).await?;
                tokio::time::sleep(Duration::from_millis(550)).await;
            }
        } else {
            // Fresh conversation: if browser is currently sitting on an old thread (/app/<id>) or has existing turns,
            // navigate cleanly to a fresh Gemini composer before sending.
            let has_old_turns = self
                .eval_bridge(state, "document.querySelectorAll('model-response, user-query').length")
                .await
                .ok()
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                > 0;
            let on_specific_thread = current.contains("/app/") && !current.ends_with("/app/");
            if on_specific_thread || has_old_turns {
                if let Ok(acct) = state.active_account().await {
                    let eng = state.config.read().await.engine.clone();
                    let home = Self::gemini_home_url_for(&acct, &eng);
                    self.navigate_to(state, &home).await?;
                    tokio::time::sleep(Duration::from_millis(550)).await;
                }
            }
        }
        Ok(())
    }

    /// Tier 1: Native Gemini Redo (`try_again` | `longer` | `shorter`) on the latest assistant message.
    pub async fn try_native_redo(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        message_id: &str,
        gemini_thread_url: Option<&str>,
        mode: &str,
    ) -> Result<GeminiTurnResponse> {
        let active_id = state.effective_account_id().await;
        let acct_lock = self.lock_for_account(&active_id).await;
        let _op_guard = acct_lock.lock().await;

        let started = std::time::Instant::now();
        self.ensure_thread_url(state, gemini_thread_url).await?;

        let (desired_model, desired_thinking) = state.effective_model_and_thinking().await;

        let redo_expr = format!(
            "window.__GEMINICODE_BRIDGE__.triggerNativeRedo({})",
            serde_json::to_string(mode)?
        );
        let redo_val = self.eval_bridge(state, &redo_expr).await?;

        if let Some(rl) = redo_val.get("rate_limit").and_then(|v| v.as_str()) {
            return Err(anyhow!("RATE_LIMITED: {}", rl));
        }
        if redo_val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let reason = redo_val
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Native Redo failed");
            return Err(anyhow!("{}", reason));
        }

        let before_count = redo_val
            .get("before_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        self.poll_stream_to_completion(
            state,
            chat_id,
            message_id,
            before_count,
            desired_model,
            desired_thinking,
            started,
            "native_redo".to_string(),
        )
        .await
    }

    /// Tier 2: Native Gemini In-Place Edit & Revert on any user turn (0-based index).
    pub async fn try_edit_turn_in_place(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        message_id: &str,
        gemini_thread_url: Option<&str>,
        turn_index: usize,
        new_prompt: &str,
    ) -> Result<GeminiTurnResponse> {
        let active_id = state.effective_account_id().await;
        let acct_lock = self.lock_for_account(&active_id).await;
        let _op_guard = acct_lock.lock().await;

        let started = std::time::Instant::now();
        self.ensure_thread_url(state, gemini_thread_url).await?;

        let (desired_model, desired_thinking) = state.effective_model_and_thinking().await;

        let edit_expr = format!(
            "window.__GEMINICODE_BRIDGE__.triggerEditTurn({}, {})",
            turn_index,
            serde_json::to_string(new_prompt)?
        );
        let edit_val = self.eval_bridge(state, &edit_expr).await?;

        if let Some(rl) = edit_val.get("rate_limit").and_then(|v| v.as_str()) {
            return Err(anyhow!("RATE_LIMITED: {}", rl));
        }
        if edit_val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let reason = edit_val
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("In-place edit failed");
            return Err(anyhow!("{}", reason));
        }

        let before_count = edit_val
            .get("before_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(turn_index as u64);

        self.poll_stream_to_completion(
            state,
            chat_id,
            message_id,
            before_count,
            desired_model,
            desired_thinking,
            started,
            "edit_in_place".to_string(),
        )
        .await
    }

    /// Sends a prompt (plus optional local file/image attachments) to Gemini with automatic model/thinking selection,
    /// fast-path skip if already selected, live streaming, auto-healing selector telemetry, rate-limit recovery & fallback.
    /// Deletes the conversation currently open in this tab from the user's Gemini history.
    /// Best effort: returns false when Gemini's menu could not be found.
    pub async fn delete_current_gemini_conversation(&self, state: &Arc<AppState>) -> bool {
        const JS: &str = r#"(async () => {
  const sleep = ms => new Promise(r => setTimeout(r, ms));
  const m = location.pathname.match(/\/app\/([0-9a-f]+)/);
  if (!m) return { ok: false, why: "no conversation open" };
  const visible = el => el && el.offsetParent !== null;
  let trigger = [...document.querySelectorAll('button[aria-label]')].find(b => /conversation actions/i.test(b.getAttribute('aria-label')) && visible(b));
  if (!trigger) {
    const item = document.querySelector(`gem-nav-list-item[data-conversation-id="c_${m[1]}"]`);
    trigger = item && item.querySelector('button[aria-label^="More options"]');
  }
  if (!trigger) return { ok: false, why: "menu button not found" };
  trigger.click();
  let del = null;
  for (let i = 0; i < 20 && !del; i++) { await sleep(150); del = document.querySelector('.cdk-overlay-container [data-test-id="delete-button"]') || [...document.querySelectorAll('.cdk-overlay-container [role=menuitem]')].find(e => /^\s*delete\s*$/i.test(e.innerText)); }
  if (!del) { document.querySelector('.cdk-overlay-backdrop')?.click(); return { ok: false, why: "delete item not found" }; }
  del.click();
  let confirm = null;
  for (let i = 0; i < 20 && !confirm; i++) { await sleep(150); confirm = document.querySelector('mat-dialog-container [data-test-id="confirm-button"]') || [...document.querySelectorAll('mat-dialog-container button, [role=dialog] button')].find(b => /^\s*delete\s*$/i.test(b.innerText)); }
  if (!confirm) return { ok: false, why: "confirm button not found" };
  confirm.click();
  await sleep(900);
  return { ok: true };
})()"#;
        match self.eval_bridge(state, JS).await {
            Ok(v) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()) == Some(true);
                crate::eventlog::record("gemini_chat_delete", serde_json::json!({ "ok": ok, "detail": v }));
                ok
            }
            Err(e) => {
                crate::eventlog::record("gemini_chat_delete", serde_json::json!({ "ok": false, "error": format!("{e:#}") }));
                false
            }
        }
    }

    pub async fn send_prompt_with_auto_heal(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        message_id: &str,
        gemini_thread_url: Option<&str>,
        prompt: &str,
        attachment_paths: &[String],
        method_label: &str,
    ) -> Result<GeminiTurnResponse> {
        crate::eventlog::record(
            "gemini_prompt",
            serde_json::json!({
                "chat_id": chat_id, "message_id": message_id, "method": method_label,
                "thread": gemini_thread_url, "attachments": attachment_paths, "prompt": prompt,
            }),
        );
        let res = self
            .send_prompt_inner(state, chat_id, message_id, gemini_thread_url, prompt, attachment_paths, method_label)
            .await;
        match &res {
            Ok(r) => crate::eventlog::record(
                "gemini_reply",
                serde_json::json!({
                    "chat_id": chat_id, "message_id": message_id, "method": method_label,
                    "model": r.model_used, "elapsed_ms": r.elapsed_ms, "reply": r.markdown,
                }),
            ),
            Err(e) => crate::eventlog::record(
                "gemini_error",
                serde_json::json!({ "chat_id": chat_id, "message_id": message_id, "method": method_label, "error": format!("{e:#}") }),
            ),
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_prompt_inner(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        message_id: &str,
        gemini_thread_url: Option<&str>,
        prompt: &str,
        attachment_paths: &[String],
        method_label: &str,
    ) -> Result<GeminiTurnResponse> {
        let active_id = state.effective_account_id().await;
        let acct_lock = self.lock_for_account(&active_id).await;
        let _op_guard = acct_lock.lock().await;

        let started = std::time::Instant::now();
        self.ensure_thread_url(state, gemini_thread_url).await?;

        let (mut desired_model, desired_thinking) = state.effective_model_and_thinking().await;
        let mut attempts = 0usize;

        loop {
            if state.is_stopped() {
                return Err(anyhow!("Generation stopped by user"));
            }
            attempts += 1;
            if attempts > 6 {
                return Err(anyhow!(
                    "Exceeded maximum retry/fallback attempts due to rate limits or unavailable models"
                ));
            }

            // Ensure requested model & thinking level are selected (fast-skips if already matched!)
            let switch_expr = format!(
                "window.__GEMINICODE_BRIDGE__.scanModelsAndThinking({}, {}, true)",
                serde_json::to_string(&desired_model)?,
                serde_json::to_string(desired_thinking.label())?
            );
            if let Ok(scan_val) = self.eval_bridge(state, &switch_expr).await {
                if scan_val.get("locked").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(fallback) = state.choose_fallback_model(&desired_model).await {
                        let _ = self.events_tx.send(UiEvent::RateLimitNotice {
                            chat_id: chat_id.to_string(),
                            model_id: desired_model.clone(),
                            wait_seconds: 0,
                            reason: format!(
                                "{} is locked on this account; switching to {}",
                                desired_model, fallback.model_tag
                            ),
                            fallback_model: Some(fallback.id.clone()),
                        });
                        desired_model = fallback.id;
                        state.config.write().await.active_model_id = desired_model.clone();
                        continue;
                    }
                }
            }

            // Upload local files/images directly via CDP DOM.setFileInputFiles if attached
            if !attachment_paths.is_empty() {
                let engine = state.config.read().await.engine.clone();
                if engine == BrowserEngineKind::TrustedChrome {
                    let chrome = self.active_chrome(state).await?;
                    let uploaded = chrome.attach_files(attachment_paths).await?;
                    if uploaded > 0 {
                        let wait_expr = format!(
                            "window.__GEMINICODE_BRIDGE__.waitForAttachmentChips({})",
                            uploaded
                        );
                        let _ = self.eval_bridge(state, &wait_expr).await;
                    }
                }
            }

            let submit_expr = format!(
                "window.__GEMINICODE_BRIDGE__.submitPrompt({})",
                serde_json::to_string(prompt)?
            );
            let submit_val = self.eval_bridge(state, &submit_expr).await?;

            // Record healed selector telemetry
            if let Some(sel) = submit_val.get("healed_selector").and_then(|v| v.as_str()) {
                let tier = submit_val
                    .get("healed_tier")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as usize;
                let _ = state.db.save_healed_selector("composer_input", sel);
                if tier > 1 {
                    let _ = self.events_tx.send(UiEvent::HealerNotice {
                        component: "composer_input".into(),
                        selector_used: sel.to_string(),
                        tier,
                    });
                }
            }

            if let Some(rl_text) = submit_val.get("rate_limit").and_then(|v| v.as_str()) {
                desired_model = self
                    .handle_rate_limit_and_wait(state, chat_id, &desired_model, rl_text)
                    .await?;
                continue;
            }

            if submit_val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let err_msg = submit_val
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown submit failure");
                return Err(anyhow!("{}", err_msg));
            }

            let before_count = submit_val
                .get("before_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            match self
                .poll_stream_to_completion(
                    state,
                    chat_id,
                    message_id,
                    before_count,
                    desired_model.clone(),
                    desired_thinking.clone(),
                    started,
                    method_label.to_string(),
                )
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(rl_banner) = msg.strip_prefix("RATE_LIMITED:") {
                        desired_model = self
                            .handle_rate_limit_and_wait(
                                state,
                                chat_id,
                                &desired_model,
                                rl_banner.trim(),
                            )
                            .await?;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    async fn poll_stream_to_completion(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        message_id: &str,
        before_count: u64,
        model_used: String,
        thinking_used: ThinkingLevel,
        started: std::time::Instant,
        method: String,
    ) -> Result<GeminiTurnResponse> {
        let mut last_text = String::new();
        let mut stable_ticks = 0u32;
        let poll_start = tokio::time::Instant::now();

        while poll_start.elapsed() < Duration::from_secs(300) {
            if state.is_stopped() {
                let _ = self
                    .eval_bridge(state, "window.__GEMINICODE_BRIDGE__.clickStopGeneration()")
                    .await;
                return Err(anyhow!("Generation stopped by user"));
            }

            tokio::time::sleep(Duration::from_millis(140)).await;
            let poll_expr = format!(
                "window.__GEMINICODE_BRIDGE__.pollGenerationState({})",
                before_count
            );
            let poll_val = self.eval_bridge(state, &poll_expr).await?;
            let status = poll_val
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("waiting");

            if status == "rate_limited" {
                let rl = poll_val
                    .get("rate_limit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Rate limit reached");
                return Err(anyhow!("RATE_LIMITED: {}", rl));
            }

            if status == "stopped" {
                return Err(anyhow!("Gemini reported: You stopped this response"));
            }

            let current_text = poll_val
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if current_text.len() > last_text.len() && current_text.starts_with(&last_text) {
                let delta = current_text[last_text.len()..].to_string();
                last_text = current_text;
                stable_ticks = 0;
                let _ = self.events_tx.send(UiEvent::StreamDelta {
                    chat_id: chat_id.to_string(),
                    message_id: message_id.to_string(),
                    delta,
                    full_text: last_text.clone(),
                });
            } else if !current_text.is_empty() && current_text != last_text {
                last_text = current_text;
                stable_ticks = 0;
                let _ = self.events_tx.send(UiEvent::StreamDelta {
                    chat_id: chat_id.to_string(),
                    message_id: message_id.to_string(),
                    delta: String::new(),
                    full_text: last_text.clone(),
                });
            } else if status == "maybe_complete" {
                let has_toolbar = poll_val
                    .get("has_toolbar")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                stable_ticks += 1;
                if has_toolbar || stable_ticks >= 4 {
                    let final_expr = format!(
                        "window.__GEMINICODE_BRIDGE__.finalizeLatestResponse({})",
                        before_count
                    );
                    let final_val = self.eval_bridge(state, &final_expr).await?;
                    let final_md = final_val
                        .get("text")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&last_text)
                        .to_string();
                    let thinking_text = final_val
                        .get("thinking")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty());
                    let thread_url = final_val
                        .get("url")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    return Ok(GeminiTurnResponse {
                        markdown: final_md,
                        thinking_text,
                        gemini_url: thread_url,
                        model_used,
                        thinking_used,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        method,
                    });
                }
            }
        }

        Err(anyhow!("Timed out waiting for Gemini response to finish"))
    }

    async fn handle_rate_limit_and_wait(
        &self,
        state: &Arc<AppState>,
        chat_id: &str,
        limited_model: &str,
        raw_banner: &str,
    ) -> Result<String> {
        let parsed = parse_rate_limit_message(raw_banner).unwrap_or(healer::ParsedRateLimit {
            wait_seconds: 300,
            reason: raw_banner.to_string(),
            is_hard_quota: false,
        });

        state
            .mark_model_rate_limited(limited_model, parsed.wait_seconds, parsed.reason.clone())
            .await;
        state.emit_accounts_updated().await;

        let auto_fallback = state.config.read().await.auto_fallback_on_rate_limit;
        // Never leave Auto mid-chat; wait out the limit (or rotate accounts) instead.
        let on_auto = limited_model == "auto" || state.config.read().await.active_model_id == "auto";
        if auto_fallback && !on_auto {
            if let Some(fallback) = state.choose_fallback_model(limited_model).await {
                let _ = self.events_tx.send(UiEvent::RateLimitNotice {
                    chat_id: chat_id.to_string(),
                    model_id: limited_model.to_string(),
                    wait_seconds: parsed.wait_seconds,
                    reason: parsed.reason,
                    fallback_model: Some(fallback.id.clone()),
                });
                state.config.write().await.active_model_id = fallback.id.clone();
                return Ok(fallback.id);
            }
        }

        let mut remaining = parsed.wait_seconds;
        while remaining > 0 {
            if state.is_stopped() {
                return Err(anyhow!("Rate-limit wait cancelled by user"));
            }
            if remaining == parsed.wait_seconds || remaining % 5 == 0 || remaining <= 5 {
                let _ = self.events_tx.send(UiEvent::RateLimitNotice {
                    chat_id: chat_id.to_string(),
                    model_id: limited_model.to_string(),
                    wait_seconds: remaining,
                    reason: parsed.reason.clone(),
                    fallback_model: None,
                });
            }
            let step = remaining.min(1);
            tokio::time::sleep(Duration::from_secs(step)).await;
            remaining -= step;
        }

        state.refresh_cooldown_states().await;
        Ok(limited_model.to_string())
    }
}
