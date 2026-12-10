use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::browser::GeminiBrowserController;
use crate::db::{Database, GmailAccount};

tokio::task_local! {
    /// Account a running chat turn is bound to (see `AppState::effective_account_id`).
    pub static PINNED_ACCOUNT: String;
    /// CDP target id of the Gemini tab a parallel build worker drives (unset = the account's main tab).
    pub static WORKER_TAB: String;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngineKind {
    TrustedChrome,
    EmbeddedWebView,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Low,
    Medium,
    High,
}

impl ThinkingLevel {
    pub fn label(&self) -> &'static str {
        match self {
            ThinkingLevel::Low => "Low",
            ThinkingLevel::Medium => "Medium",
            ThinkingLevel::High => "High",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        let lower = s.trim().to_lowercase();
        if lower.contains("high") || lower.contains("thorough") {
            ThinkingLevel::High
        } else if lower.contains("med") || lower.contains("balanced") {
            ThinkingLevel::Medium
        } else {
            ThinkingLevel::Low
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelAvailability {
    Available,
    Locked { reason: String },
    Missing,
    RateLimited {
        retry_at: DateTime<Utc>,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeminiModelInfo {
    /// Canonical ID, e.g. "auto", "4-hydrogen", "4-neon", "4-carbon"
    pub id: String,
    /// Menu primary label, e.g. "Deeper analysis", "Everyday help", "Auto"
    pub menu_title: String,
    /// Subtitle / model tag in Gemini menu, e.g. "4 Neon", "4 Hydrogen", "4 Carbon"
    pub model_tag: String,
    /// Short pill label shown in composer, e.g. "Neon", "Hydrogen", "Auto"
    pub pill_label: String,
    pub is_new: bool,
    pub selected: bool,
    pub availability: ModelAvailability,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    Unknown,
    LoginRequired,
    Authenticated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRuntimeState {
    pub auth_status: AuthStatus,
    pub models: Vec<GeminiModelInfo>,
    pub supported_thinking: Vec<ThinkingLevel>,
    pub cooldowns: HashMap<String, (DateTime<Utc>, String)>,
}

impl Default for AccountRuntimeState {
    fn default() -> Self {
        Self {
            auth_status: AuthStatus::Unknown,
            models: AppState::seed_known_models(),
            supported_thinking: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ],
            cooldowns: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub path: String,
    pub name: String,
    pub mime_type: String,
    pub is_image: bool,
    pub preview_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub plan_tier: Option<String>,
    pub cdp_port: u16,
    pub authuser_index: u32,
    pub active_model_id: String,
    pub thinking_level: ThinkingLevel,
    pub auth: AuthStatus,
    pub background_mode: String,
    pub active: bool,
    pub rate_limited_count: usize,
    pub unlocked_models_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningServerInfo {
    pub workspace_dir: String,
    pub pid: u32,
    pub port: u16,
    pub url: String,
    pub cmd: String,
    pub started_at: DateTime<Utc>,
    pub preview_image_url: Option<String>,
    pub log_tail: String,
}

pub struct ManagedServerProcess {
    pub info: RunningServerInfo,
    pub child: tokio::process::Child,
    pub log_lines: Arc<tokio::sync::Mutex<Vec<String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub engine: BrowserEngineKind,
    pub active_account_id: String,
    pub active_model_id: String,
    pub thinking_level: ThinkingLevel,
    pub agent_mode: bool,
    pub hyper_build_mode: bool,
    pub auto_escalate_model: bool,
    pub auto_approve_commands: bool,
    pub auto_fallback_on_rate_limit: bool,
    pub max_agent_steps: usize,
    pub workspace_dir: PathBuf,
    pub projects_root_dir: PathBuf,
    pub embedded_browser_visible: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let workspace_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let projects_root_dir = dirs::home_dir()
            .unwrap_or_else(|| workspace_dir.clone())
            .join("Developer")
            .join("geminicode-projects");
        Self {
            engine: BrowserEngineKind::TrustedChrome,
            active_account_id: "default".to_string(),
            active_model_id: "auto".to_string(),
            thinking_level: ThinkingLevel::Low,
            agent_mode: true,
            hyper_build_mode: true,
            auto_escalate_model: false,
            auto_approve_commands: true,
            auto_fallback_on_rate_limit: true,
            max_agent_steps: 24,
            workspace_dir,
            projects_root_dir,
            embedded_browser_visible: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    StatusUpdate {
        auth: AuthStatus,
        engine: BrowserEngineKind,
        active_model: String,
        thinking_level: ThinkingLevel,
        browser_connected: bool,
        status_text: String,
    },
    AccountsUpdated {
        accounts: Vec<AccountSummary>,
        active_account_id: String,
    },
    ModelsUpdated {
        models: Vec<GeminiModelInfo>,
        thinking_level: ThinkingLevel,
        supported_thinking_levels: Vec<ThinkingLevel>,
    },
    StreamDelta {
        chat_id: String,
        message_id: String,
        delta: String,
        full_text: String,
    },
    ToolExecutionStart {
        chat_id: String,
        step: usize,
        tool_name: String,
        args_preview: String,
    },
    ToolExecutionResult {
        chat_id: String,
        step: usize,
        tool_name: String,
        success: bool,
        output: String,
        diff: Option<String>,
    },
    AssistantMessageComplete {
        chat_id: String,
        message_id: String,
        db_message_id: String,
        content: String,
        thinking_text: Option<String>,
        model_used: String,
        thinking_used: ThinkingLevel,
        elapsed_ms: u64,
        method: Option<String>,
    },
    TurnNotice {
        chat_id: String,
        kind: String,
        message: String,
    },
    ChatReloaded {
        chat_id: String,
    },
    BuildPhase {
        chat_id: String,
        phase: String,
        title: String,
        detail: String,
        progress_pct: u8,
        model_used: String,
        workspace_dir: String,
        files_done: usize,
        files_total: usize,
    },
    ArtifactHarvested {
        chat_id: String,
        path: String,
        bytes: usize,
        source_kind: String,
        diff: Option<String>,
    },
    ContextCompacted {
        chat_id: String,
        before_tokens: usize,
        after_tokens: usize,
        summary_preview: String,
    },
    ServerReady {
        chat_id: Option<String>,
        workspace_dir: String,
        url: String,
        port: u16,
        pid: u32,
        cmd: String,
        preview_image_url: Option<String>,
        healthy: bool,
        diagnostics: Option<String>,
    },
    TerminalLine {
        chat_id: Option<String>,
        cmd: String,
        line: String,
    },
    RateLimitNotice {
        chat_id: String,
        model_id: String,
        wait_seconds: u64,
        reason: String,
        fallback_model: Option<String>,
    },
    HealerNotice {
        component: String,
        selector_used: String,
        tier: usize,
    },
    Error {
        chat_id: Option<String>,
        message: String,
    },
    DevBrowserState {
        status: DevPaneStatus,
    },
    /// Chats or projects changed (created, renamed, deleted, workspace switched) from anywhere:
    /// the UI refreshes its sidebar without waiting for a click.
    ChatsChanged,
}

#[derive(Debug, Clone)]
pub enum DesktopCommand {
    SetEmbeddedVisible(bool),
    NavigateEmbedded(String),
    EvalEmbedded {
        request_id: String,
        script: String,
    },
    OpenDevtools,
    /// Shows or hides the in-window Dev Browser pane (the agent's and user's shared browser).
    DevPaneShow(bool),
    /// Loads a URL in the Dev Browser pane.
    DevPaneNavigate(String),
    /// Evaluates a script in the Dev Browser pane; replies arrive through `embedded_ipc_Waiters`.
    DevPaneEval { script: String },
    /// Reloads the Dev Browser pane.
    DevPaneReload,
    /// Where the UI drew the browser viewport (logical px). `None` = use the default layout;
    /// a zero-size rect hides the native view (for example while a dialog covers it).
    DevPaneRect(Option<(f64, f64, f64, f64)>),
}

/// Live state of the in-window Dev Browser pane, mirrored to the UI toolbar.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DevPaneStatus {
    pub available: bool,
    pub visible: bool,
    pub url: String,
    pub title: String,
    pub loading: bool,
}

#[allow(non_snake_case)]
pub struct AppState {
    pub db: Database,
    pub config: RwLock<RuntimeConfig>,
    pub auth_status: RwLock<AuthStatus>,
    pub models: RwLock<Vec<GeminiModelInfo>>,
    pub supported_thinking: RwLock<Vec<ThinkingLevel>>,
    pub cooldowns: RwLock<HashMap<String, (DateTime<Utc>, String)>>,
    pub account_states: RwLock<HashMap<String, AccountRuntimeState>>,
    pub running_servers: RwLock<HashMap<String, ManagedServerProcess>>,
    pub events_tx: broadcast::Sender<UiEvent>,
    pub cancel_flag: Arc<AtomicBool>,
    /// Chat turns currently running; account switches from the UI are refused while > 0.
    pub active_turns: std::sync::atomic::AtomicUsize,
    pub browser: Arc<GeminiBrowserController>,
    pub desktop_tx: Option<mpsc::UnboundedSender<DesktopCommand>>,
    pub embedded_ipc_Waiters: RwLock<HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>,
    pub data_dir: PathBuf,
    /// Dev Browser pane status (std Mutex: it is written from the native event-loop thread).
    pub dev_pane: std::sync::Mutex<DevPaneStatus>,
    /// Base URL of the local HTTP server (e.g. `http://127.0.0.1:3847`), set once it is bound.
    pub server_base_url: std::sync::OnceLock<String>,
}

impl AppState {
    pub fn new(
        db: Database,
        data_dir: PathBuf,
        desktop_tx: Option<mpsc::UnboundedSender<DesktopCommand>>,
    ) -> Arc<Self> {
        let has_desktop = desktop_tx.is_some();
        let (events_tx, _) = broadcast::channel(512);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let browser = Arc::new(GeminiBrowserController::new(
            data_dir.clone(),
            events_tx.clone(),
            cancel_flag.clone(),
        ));

        let mut cfg = RuntimeConfig::default();
        let accounts = db.list_accounts().unwrap_or_default();
        let saved_active = db.get_setting("active_account_id").ok().flatten();
        let active_acct = saved_active
            .as_deref()
            .and_then(|id| accounts.iter().find(|a| a.id == id))
            .or_else(|| accounts.first())
            .cloned();

        if let Some(acct) = active_acct {
            cfg.active_account_id = acct.id;
            cfg.active_model_id = acct.active_model_id;
            cfg.thinking_level = ThinkingLevel::from_str_loose(&acct.thinking_level);
        }

        let default_models = Self::seed_known_models();
        let mut acct_states = HashMap::new();
        for acct in &accounts {
            acct_states.insert(acct.id.clone(), AccountRuntimeState::default());
        }

        let state = Arc::new(Self {
            db,
            config: RwLock::new(cfg),
            auth_status: RwLock::new(AuthStatus::Unknown),
            models: RwLock::new(default_models),
            supported_thinking: RwLock::new(vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ]),
            cooldowns: RwLock::new(HashMap::new()),
            account_states: RwLock::new(acct_states),
            running_servers: RwLock::new(HashMap::new()),
            events_tx,
            cancel_flag,
            active_turns: std::sync::atomic::AtomicUsize::new(0),
            browser,
            desktop_tx,
            embedded_ipc_Waiters: RwLock::new(HashMap::new()),
            data_dir,
            dev_pane: std::sync::Mutex::new(DevPaneStatus {
                available: has_desktop,
                ..Default::default()
            }),
            server_base_url: std::sync::OnceLock::new(),
        });

        state
    }

    /// The account the current code runs as: a running chat turn's own account (pinned for the whole
    /// turn, so switching accounts in the UI never hijacks or aborts it), else the UI's active account.
    pub async fn effective_account_id(&self) -> String {
        if let Ok(pinned) = PINNED_ACCOUNT.try_with(|a| a.clone()) {
            return pinned;
        }
        self.config.read().await.active_account_id.clone()
    }

    /// Model + thinking level the current code should request. A pinned turn whose account is no longer
    /// the UI's active one keeps using that account's own saved model, not the newly selected account's.
    pub async fn effective_model_and_thinking(&self) -> (String, ThinkingLevel) {
        let cfg = self.config.read().await;
        if let Ok(pinned) = PINNED_ACCOUNT.try_with(|a| a.clone()) {
            if pinned != cfg.active_account_id {
                if let Ok(Some(acct)) = self.db.get_account(&pinned) {
                    // workers on another account follow the chat's Auto choice
                    let model = if cfg.active_model_id == "auto" { "auto".to_string() } else { acct.active_model_id.clone() };
                    return (model, ThinkingLevel::from_str_loose(&acct.thinking_level));
                }
            }
        }
        (cfg.active_model_id.clone(), cfg.thinking_level.clone())
    }

    pub async fn active_account(&self) -> anyhow::Result<GmailAccount> {
        let active_id = self.effective_account_id().await;
        if let Some(acct) = self.db.get_account(&active_id)? {
            return Ok(acct);
        }
        let all = self.db.list_accounts()?;
        all.into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No Gmail accounts configured"))
    }

    pub async fn snapshot_active_account_runtime(&self) {
        let active_id = self.config.read().await.active_account_id.clone();
        let snapshot = AccountRuntimeState {
            auth_status: self.auth_status.read().await.clone(),
            models: self.models.read().await.clone(),
            supported_thinking: self.supported_thinking.read().await.clone(),
            cooldowns: self.cooldowns.read().await.clone(),
        };
        self.account_states.write().await.insert(active_id, snapshot);
    }

    pub async fn update_account_runtime(
        &self,
        account_id: &str,
        auth: AuthStatus,
        models: Option<Vec<GeminiModelInfo>>,
        supported_thinking: Option<Vec<ThinkingLevel>>,
    ) {
        let is_active = self.config.read().await.active_account_id == account_id;
        {
            let mut map = self.account_states.write().await;
            let entry = map
                .entry(account_id.to_string())
                .or_insert_with(AccountRuntimeState::default);
            entry.auth_status = auth.clone();
            if let Some(ref m) = models {
                entry.models = m.clone();
            }
            if let Some(ref t) = supported_thinking {
                entry.supported_thinking = t.clone();
            }
        }
        if is_active {
            *self.auth_status.write().await = auth;
            if let Some(m) = models {
                *self.models.write().await = m;
                self.refresh_cooldown_states().await;
            }
            if let Some(t) = supported_thinking {
                *self.supported_thinking.write().await = t;
            }
        }
    }

    pub async fn list_account_summaries(&self) -> Vec<AccountSummary> {
        self.snapshot_active_account_runtime().await;
        let active_id = self.config.read().await.active_account_id.clone();
        let states = self.account_states.read().await.clone();
        let accounts = self.db.list_accounts().unwrap_or_default();
        let now = Utc::now();

        let mut summaries = Vec::with_capacity(accounts.len());
        for acct in accounts {
            let rt = states.get(&acct.id);
            let auth = rt
                .map(|s| s.auth_status.clone())
                .unwrap_or(AuthStatus::Unknown);
            let rate_limited_count = rt
                .map(|s| s.cooldowns.values().filter(|(until, _)| *until > now).count())
                .unwrap_or(0);
            let unlocked_models_count = rt
                .map(|s| {
                    s.models
                        .iter()
                        .filter(|m| matches!(m.availability, ModelAvailability::Available))
                        .count()
                })
                .unwrap_or(0);
            let background_mode = self.browser.account_mode_label(&acct.id).await;
            let active = acct.id == active_id;
            summaries.push(AccountSummary {
                id: acct.id,
                label: acct.label,
                email: acct.email,
                plan_tier: acct.plan_tier,
                cdp_port: acct.cdp_port,
                authuser_index: acct.authuser_index,
                active_model_id: acct.active_model_id,
                thinking_level: ThinkingLevel::from_str_loose(&acct.thinking_level),
                auth,
                background_mode,
                active,
                rate_limited_count,
                unlocked_models_count,
            });
        }
        summaries
    }

    pub async fn emit_accounts_updated(&self) {
        let active_account_id = self.config.read().await.active_account_id.clone();
        let accounts = self.list_account_summaries().await;
        self.emit(UiEvent::AccountsUpdated {
            accounts,
            active_account_id,
        });
    }

    pub async fn switch_account(&self, target_account_id: &str) -> anyhow::Result<GmailAccount> {
        let target = self
            .db
            .get_account(target_account_id)?
            .ok_or_else(|| anyhow::anyhow!("Gmail account '{}' not found", target_account_id))?;

        // Save outgoing account's live runtime state & model/thinking preferences
        let old_cfg = self.config.read().await.clone();
        if old_cfg.active_account_id != target.id {
            self.snapshot_active_account_runtime().await;
            let _ = self.db.update_account_preferences(
                &old_cfg.active_account_id,
                Some(&old_cfg.active_model_id),
                Some(old_cfg.thinking_level.label()),
            );
        }

        // Load target account's cached runtime state (or seed defaults)
        let restored = {
            let mut map = self.account_states.write().await;
            map.entry(target.id.clone())
                .or_insert_with(AccountRuntimeState::default)
                .clone()
        };

        *self.auth_status.write().await = restored.auth_status.clone();
        *self.models.write().await = restored.models.clone();
        *self.supported_thinking.write().await = restored.supported_thinking.clone();
        *self.cooldowns.write().await = restored.cooldowns;

        {
            let mut cfg = self.config.write().await;
            cfg.active_account_id = target.id.clone();
            // Auto is chosen for the whole chat: switching accounts never moves it to a fixed model
            // (Gemini answers "I encountered an error…" far more often on mid-chat model changes).
            if cfg.active_model_id != "auto" {
                cfg.active_model_id = target.active_model_id.clone();
            }
            cfg.thinking_level = ThinkingLevel::from_str_loose(&target.thinking_level);
        }

        let _ = self.db.set_setting("active_account_id", &target.id);
        self.refresh_cooldown_states().await;

        let models_snap = self.models.read().await.clone();
        let thinking_snap = self.supported_thinking.read().await.clone();
        let cfg_snap = self.config.read().await.clone();
        let auth_snap = self.auth_status.read().await.clone();
        let display = target
            .email
            .as_deref()
            .unwrap_or(&target.label)
            .to_string();

        self.emit(UiEvent::ModelsUpdated {
            models: models_snap,
            thinking_level: cfg_snap.thinking_level.clone(),
            supported_thinking_levels: thinking_snap,
        });
        self.emit(UiEvent::StatusUpdate {
            auth: auth_snap.clone(),
            engine: cfg_snap.engine,
            active_model: cfg_snap.active_model_id,
            thinking_level: cfg_snap.thinking_level,
            browser_connected: matches!(auth_snap, AuthStatus::Authenticated),
            status_text: match auth_snap {
                AuthStatus::Authenticated => format!("Active: {display}"),
                AuthStatus::LoginRequired => format!("Sign in required for {display}"),
                AuthStatus::Unknown => format!("Switched to {display}"),
            },
        });
        self.emit_accounts_updated().await;

        Ok(target)
    }

    pub fn seed_known_models() -> Vec<GeminiModelInfo> {
        vec![
            GeminiModelInfo {
                id: "auto".into(),
                menu_title: "Auto".into(),
                model_tag: "Adapts to your needs".into(),
                pill_label: "Auto".into(),
                is_new: false,
                selected: true,
                availability: ModelAvailability::Available,
            },
            GeminiModelInfo {
                id: "4-hydrogen".into(),
                menu_title: "Everyday help".into(),
                model_tag: "4 Hydrogen".into(),
                pill_label: "Hydrogen".into(),
                is_new: false,
                selected: false,
                availability: ModelAvailability::Available,
            },
            GeminiModelInfo {
                id: "4-neon".into(),
                menu_title: "Deeper analysis".into(),
                model_tag: "4 Neon".into(),
                pill_label: "Neon".into(),
                is_new: true,
                selected: false,
                availability: ModelAvailability::Available,
            },
            GeminiModelInfo {
                id: "4-carbon".into(),
                menu_title: "Code & complex work".into(),
                model_tag: "4 Carbon".into(),
                pill_label: "Carbon".into(),
                is_new: false,
                selected: false,
                availability: ModelAvailability::Locked {
                    reason: "Pending account capability scan".into(),
                },
            },
        ]
    }

    /// Returns a copy of the Dev Browser pane status.
    pub fn dev_pane_status(&self) -> DevPaneStatus {
        self.dev_pane
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Mutates the Dev Browser pane status and broadcasts it to the UI.
    pub fn update_dev_pane(&self, f: impl FnOnce(&mut DevPaneStatus)) {
        let snapshot = match self.dev_pane.lock() {
            Ok(mut g) => {
                f(&mut g);
                g.clone()
            }
            Err(_) => return,
        };
        self.emit(UiEvent::DevBrowserState { status: snapshot });
    }

    pub fn emit(&self, event: UiEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn request_stop(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }

    pub fn clear_stop(&self) {
        self.cancel_flag.store(false, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }

    /// Record a rate-limit cooldown (e.g. 5 minutes or 5 hours) for a specific model
    /// and sync its availability status.
    pub async fn mark_model_rate_limited(&self, model_id: &str, wait_secs: u64, reason: String) {
        let retry_at = Utc::now() + Duration::seconds(wait_secs as i64);
        {
            let mut cd = self.cooldowns.write().await;
            cd.insert(model_id.to_string(), (retry_at, reason.clone()));
        }
        self.refresh_cooldown_states().await;
    }

    /// Clear expired cooldowns and update model availability badges.
    pub async fn refresh_cooldown_states(&self) {
        let now = Utc::now();
        let mut cd = self.cooldowns.write().await;
        cd.retain(|_, (until, _)| *until > now);

        let mut models = self.models.write().await;
        for m in models.iter_mut() {
            if let Some((retry_at, reason)) = cd.get(&m.id) {
                m.availability = ModelAvailability::RateLimited {
                    retry_at: *retry_at,
                    reason: reason.clone(),
                };
            } else if matches!(m.availability, ModelAvailability::RateLimited { .. }) {
                m.availability = ModelAvailability::Available;
            }
        }
    }

    /// Select the best unlocked, non-rate-limited fallback model for this Google account.
    pub async fn choose_fallback_model(&self, failed_model_id: &str) -> Option<GeminiModelInfo> {
        self.refresh_cooldown_states().await;
        let models = self.models.read().await;

        // Preference order for coding tasks: 4-carbon -> 4-neon -> auto -> 4-hydrogen -> any available
        let priority = ["4-carbon", "4-neon", "auto", "4-hydrogen"];
        for pref in priority {
            if pref == failed_model_id {
                continue;
            }
            if let Some(found) = models.iter().find(|m| {
                m.id == pref && matches!(m.availability, ModelAvailability::Available)
            }) {
                return Some(found.clone());
            }
        }

        models
            .iter()
            .find(|m| {
                m.id != failed_model_id && matches!(m.availability, ModelAvailability::Available)
            })
            .cloned()
    }

    /// Selects the highest-quality unlocked, non-rate-limited model on the active Google account:
    /// `4-carbon` (Ultra) -> `4-neon` (Pro Deeper Analysis) -> `4-argon` -> `4-hydrogen` -> `auto`.
    pub async fn choose_highest_available_model(&self) -> Option<GeminiModelInfo> {
        self.refresh_cooldown_states().await;
        let models = self.models.read().await;
        let priority = ["4-carbon", "4-neon", "4-argon", "4-hydrogen", "auto"];
        for pref in priority {
            if let Some(found) = models
                .iter()
                .find(|m| m.id == pref && matches!(m.availability, ModelAvailability::Available))
            {
                return Some(found.clone());
            }
        }
        models
            .iter()
            .find(|m| matches!(m.availability, ModelAvailability::Available))
            .cloned()
    }

    pub async fn list_running_servers(&self) -> Vec<RunningServerInfo> {
        let mut map = self.running_servers.write().await;
        // Reap any exited servers cleanly
        let mut dead_keys = Vec::new();
        for (k, proc) in map.iter_mut() {
            if let Ok(Some(_)) = proc.child.try_wait() {
                dead_keys.push(k.clone());
            }
        }
        for k in dead_keys {
            map.remove(&k);
        }

        let mut out = Vec::with_capacity(map.len());
        for proc in map.values() {
            let mut info = proc.info.clone();
            let lines = proc.log_lines.lock().await;
            let tail_start = lines.len().saturating_sub(40);
            info.log_tail = lines[tail_start..].join("\n");
            out.push(info);
        }
        out
    }
}
