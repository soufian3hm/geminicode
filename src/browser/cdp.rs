use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[derive(Debug, Deserialize, Clone)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub title: String,
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub ws_url: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WebAppProbeReport {
    pub url: String,
    pub title: String,
    pub visible_text_sample: String,
    pub overlay_errors: String,
    pub console_errors: Vec<String>,
    pub network_errors: Vec<String>,
    pub is_blank: bool,
    pub healthy: bool,
    pub screenshot_saved: bool,
    pub combined_diagnostics: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeRunMode {
    Idle,
    Headless,
    Visible,
}

pub struct TrustedChromeEngine {
    profile_dir: PathBuf,
    debug_port: u16,
    child: Mutex<Option<Child>>,
    launch_lock: Mutex<()>,
    mode: Mutex<ChromeRunMode>,
    cmd_id: AtomicU64,
    http: reqwest::Client,
    worker_tabs: Mutex<Vec<String>>,
}

impl TrustedChromeEngine {
    pub fn new(profile_dir: PathBuf, debug_port: u16) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();

        Self {
            profile_dir,
            debug_port,
            child: Mutex::new(None),
            launch_lock: Mutex::new(()),
            mode: Mutex::new(ChromeRunMode::Idle),
            cmd_id: AtomicU64::new(1),
            http,
            worker_tabs: Mutex::new(Vec::new()),
        }
    }

    pub fn debug_port(&self) -> u16 {
        self.debug_port
    }

    async fn fetch_browser_version(&self) -> Result<Value> {
        let url = format!("http://127.0.0.1:{}/json/version", self.debug_port);
        let resp = self.http.get(&url).send().await?;
        let val: Value = resp.json().await?;
        Ok(val)
    }

    pub async fn detect_live_mode(&self) -> ChromeRunMode {
        match self.fetch_browser_version().await {
            Ok(v) => {
                let ua = v
                    .get("User-Agent")
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                let m = if ua.contains("HeadlessChrome") {
                    ChromeRunMode::Headless
                } else {
                    ChromeRunMode::Visible
                };
                *self.mode.lock().await = m;
                m
            }
            Err(_) => {
                *self.mode.lock().await = ChromeRunMode::Idle;
                ChromeRunMode::Idle
            }
        }
    }

    pub async fn mode_label(&self) -> String {
        match *self.mode.lock().await {
            ChromeRunMode::Headless => "headless".to_string(),
            ChromeRunMode::Visible => "visible".to_string(),
            ChromeRunMode::Idle => "idle".to_string(),
        }
    }

    /// Gracefully asks Chrome to exit via CDP `Browser.close` so cookies & profile DB flush cleanly.
    pub async fn close_gracefully(&self) {
        if let Ok(ver) = self.fetch_browser_version().await {
            if let Some(browser_ws) = ver.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                let _ = self
                    .send_cdp_command(browser_ws, "Browser.close", json!({}))
                    .await;
            }
        }
        // Wait up to 3.5s for Chrome to flush cookies and release the profile lock
        for _ in 0..14 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if self.fetch_browser_version().await.is_err() {
                break;
            }
        }
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        *self.mode.lock().await = ChromeRunMode::Idle;
    }

    /// Switches an authenticated account's Chrome into 100% invisible `--headless=new` background mode.
    pub async fn switch_to_headless(&self) -> Result<()> {
        let _guard = self.launch_lock.lock().await;
        let current = self.detect_live_mode().await;
        if current == ChromeRunMode::Headless {
            let _ = self.ensure_gemini_tab().await?;
            return Ok(());
        }
        if current == ChromeRunMode::Visible {
            self.close_gracefully().await;
        }
        self.spawn_chrome_locked(false).await
    }

    /// Opens a visible interactive Chrome window for Google Sign-In / 2FA / Passkeys.
    pub async fn open_visible_window(&self) -> Result<()> {
        let _guard = self.launch_lock.lock().await;
        let current = self.detect_live_mode().await;
        if current == ChromeRunMode::Headless {
            self.close_gracefully().await;
            return self.spawn_chrome_locked(true).await;
        }
        if current == ChromeRunMode::Idle {
            return self.spawn_chrome_locked(true).await;
        }
        // Already visible: make sure a Gemini tab exists and bring window forward
        let _ = self.ensure_gemini_tab().await?;
        let _ = self.set_window_visibility(true).await;
        Ok(())
    }

    /// Locates the genuine OS-signed Google Chrome (or Brave / Edge / Chromium) binary.
    pub fn find_chrome_binary() -> Option<PathBuf> {
        if let Ok(custom) = std::env::var("GEMINICODE_CHROME_PATH") {
            let p = PathBuf::from(custom);
            if p.exists() {
                return Some(p);
            }
        }

        let candidates: &[&str] = if cfg!(target_os = "macos") {
            &[
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ]
        } else if cfg!(target_os = "windows") {
            &[
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            ]
        } else {
            &[
                "/usr/bin/google-chrome-stable",
                "/usr/bin/google-chrome",
                "/usr/bin/chromium-browser",
                "/usr/bin/chromium",
                "/snap/bin/chromium",
                "/usr/bin/brave-browser",
            ]
        };

        for c in candidates {
            let p = Path::new(c);
            if p.exists() {
                return Some(p.to_path_buf());
            }
        }
        crate::browser::bundled::installed()
    }

    /// Launches genuine Google Chrome WITHOUT `--enable-automation` or WebDriver flags,
    /// preserving 100% authentic TLS/JA4, Client Hints, Passkeys, and trusted Google cookies.
    /// Uses `--headless=new` when `bring_to_front == false` so Chrome runs 100% invisibly in the background.
    pub async fn ensure_launched(&self, bring_to_front: bool) -> Result<()> {
        if bring_to_front {
            return self.open_visible_window().await;
        }
        let _guard = self.launch_lock.lock().await;
        let current = self.detect_live_mode().await;
        if current != ChromeRunMode::Idle {
            let _ = self.ensure_gemini_tab().await?;
            return Ok(());
        }
        self.spawn_chrome_locked(false).await
    }

    async fn spawn_chrome_locked(&self, visible: bool) -> Result<()> {
        std::fs::create_dir_all(&self.profile_dir)?;
        let chrome_bin = match Self::find_chrome_binary() {
            Some(p) => p,
            // No Chrome on this machine: install GeminiCode's own browser once.
            None => crate::browser::bundled::install(|m| tracing::info!("{m}"))
                .await
                .map_err(|e| anyhow!("No Chrome found and the built-in browser could not be installed: {e}"))?,
        };

        let mut cmd = Command::new(&chrome_bin);
        if !visible {
            // Genuine signed Google Chrome invisible background mode (shares cookies & navigator.webdriver === false)
            cmd.arg("--headless=new");
        }
        cmd.arg(format!("--user-data-dir={}", self.profile_dir.display()))
            .arg(format!("--remote-debugging-port={}", self.debug_port))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--disable-renderer-backgrounding")
            .arg("--window-size=1280,860")
            .arg("https://gemini.google.com/app")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let spawned = cmd
            .spawn()
            .with_context(|| format!("Failed to launch Chrome at {}", chrome_bin.display()))?;

        {
            let mut guard = self.child.lock().await;
            *guard = Some(spawned);
        }

        // Wait up to 10 seconds for Chrome's loopback debug socket to become ready
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if self.list_targets().await.is_ok() {
                *self.mode.lock().await = if visible {
                    ChromeRunMode::Visible
                } else {
                    ChromeRunMode::Headless
                };
                let _ = self.ensure_gemini_tab().await;
                let _ = self.configure_downloads().await;
                return Ok(());
            }
        }

        Err(anyhow!(
            "Chrome launched but remote debugging port {} did not respond in time",
            self.debug_port
        ))
    }

    /// Opens an extra background Gemini tab for a parallel build worker; returns its target id.
    pub async fn open_worker_tab(&self) -> Result<String> {
        self.ensure_launched(false).await?;
        let ver = self.fetch_browser_version().await?;
        let bws = ver
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Chrome has no browser websocket"))?
            .to_string();
        let res = self
            .send_cdp_command(&bws, "Target.createTarget", json!({ "url": "https://gemini.google.com/app", "background": true }))
            .await?;
        let id = res
            .pointer("/result/targetId")
            .or_else(|| res.get("targetId"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Chrome did not return a tab id: {res}"))?
            .to_string();
        self.worker_tabs.lock().await.push(id.clone());
        for _ in 0..40 {
            if let Ok(ts) = self.list_targets().await {
                if let Some(t) = ts.iter().find(|t| t.id == id) {
                    if let Some(ws) = &t.ws_url {
                        let _ = self.wait_for_document_ready(ws, true, 12000).await;
                        return Ok(id);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(anyhow!("Worker tab never became ready"))
    }

    pub async fn close_worker_tab(&self, id: &str) {
        let _ = self.http.get(format!("http://127.0.0.1:{}/json/close/{}", self.debug_port, id)).send().await;
        self.worker_tabs.lock().await.retain(|t| t != id);
    }

    pub async fn list_targets(&self) -> Result<Vec<CdpTarget>> {
        let url = format!("http://127.0.0.1:{}/json/list", self.debug_port);
        let resp = self.http.get(&url).send().await?;
        let targets: Vec<CdpTarget> = resp.json().await?;
        Ok(targets)
    }

    pub async fn find_gemini_target(&self) -> Result<Option<CdpTarget>> {
        let targets = self.list_targets().await?;
        // A parallel worker only ever drives its own tab.
        if let Ok(tab) = crate::state::WORKER_TAB.try_with(|t| t.clone()) {
            return Ok(targets.into_iter().find(|t| t.id == tab));
        }
        // The main session never drives a worker tab.
        let workers = self.worker_tabs.lock().await.clone();
        let targets: Vec<CdpTarget> = targets.into_iter().filter(|t| !workers.contains(&t.id)).collect();
        // Prefer an active gemini.google.com or accounts.google.com page tab
        for t in &targets {
            if t.target_type == "page"
                && (t.url.contains("gemini.google.com") || t.url.contains("accounts.google.com"))
            {
                return Ok(Some(t.clone()));
            }
        }
        // Otherwise pick first available non-internal browser tab (skip chrome://omnibox-popup etc.)
        if let Some(t) = targets.iter().find(|t| {
            t.target_type == "page"
                && !t.url.starts_with("chrome://")
                && !t.url.starts_with("devtools://")
                && !t.url.starts_with("chrome-extension://")
        }) {
            return Ok(Some(t.clone()));
        }
        Ok(targets.into_iter().find(|t| t.target_type == "page"))
    }

    /// Guarantees a live Gemini page tab exists — automatically creates one via CDP if all tabs were closed!
    pub async fn ensure_gemini_tab(&self) -> Result<CdpTarget> {
        if let Some(t) = self.find_gemini_target().await? {
            return Ok(t);
        }
        if crate::state::WORKER_TAB.try_with(|_| ()).is_ok() {
            return Err(anyhow!("This worker's Gemini tab was closed"));
        }

        // Auto-recover from zero open tabs (e.g. macOS Chrome window closed with Cmd+W)
        let create_url = format!(
            "http://127.0.0.1:{}/json/new?https://gemini.google.com/app",
            self.debug_port
        );
        let created = self.http.put(&create_url).send().await;
        if created.is_err() || !created.as_ref().map(|r| r.status().is_success()).unwrap_or(false) {
            if let Ok(ver) = self.fetch_browser_version().await {
                if let Some(bws) = ver.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                    let _ = self
                        .send_cdp_command(
                            bws,
                            "Target.createTarget",
                            json!({ "url": "https://gemini.google.com/app" }),
                        )
                        .await;
                }
            }
        }

        for _ in 0..24 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(Some(t)) = self.find_gemini_target().await {
                if t.ws_url.is_some() {
                    return Ok(t);
                }
            }
        }

        Err(anyhow!(
            "Could not create or locate a Gemini page tab on port {}",
            self.debug_port
        ))
    }

    /// Waits until `document.body` is mounted (and optionally Gemini composer/sign-in UI is hydrated).
    pub async fn wait_for_document_ready(
        &self,
        ws_url: &str,
        require_gemini_ui: bool,
        max_wait_ms: u64,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(max_wait_ms);
        let check_js = if require_gemini_ui {
            r#"(() => {
                if (location.hostname.includes("accounts.google.com")) return "LOGIN_PAGE";
                if (!document.body || document.readyState === "loading") return "LOADING";
                const hasInput = Boolean(document.querySelector('rich-textarea .ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], div[contenteditable="true"][role="textbox"]'));
                const hasPill = Boolean(document.querySelector('[data-test-id="bard-mode-menu-button"], button[aria-label*="mode picker" i]'));
                if (hasInput && hasPill) return "READY_AUTH";
                const signIn = Array.from(document.querySelectorAll('a[href*="ServiceLogin"], a[href*="accounts.google.com"], button'))
                    .some(el => /^(sign in|log in)$/i.test((el.innerText || "").trim()));
                if (signIn && !hasInput) return "READY_LOGGED_OUT";
                return "HYDRATING";
            })()"#
        } else {
            r#"(() => {
                if (location.hostname.includes("accounts.google.com")) return "LOGIN_PAGE";
                if (!document.body || document.readyState === "loading") return "LOADING";
                return "READY_BODY";
            })()"#
        };

        while tokio::time::Instant::now() < deadline {
            if let Ok(res) = self
                .send_cdp_command(
                    ws_url,
                    "Runtime.evaluate",
                    json!({ "expression": check_js, "returnByValue": true }),
                )
                .await
            {
                let state = res
                    .pointer("/result/value")
                    .and_then(|v| v.as_str())
                    .unwrap_or("LOADING");
                match state {
                    "LOGIN_PAGE" => {
                        return Err(anyhow!(
                            "LOGIN_REQUIRED: Trusted Chrome is on Google Sign-In. Complete sign-in to continue."
                        ));
                    }
                    "READY_AUTH" => {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        return Ok(());
                    }
                    "READY_LOGGED_OUT" | "READY_BODY" => return Ok(()),
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }

    /// Sends a single CDP command to the active page target over WebSocket.
    pub async fn send_cdp_command(&self, ws_url: &str, method: &str, params: Value) -> Result<Value> {
        let (ws_stream, _) = connect_async(ws_url)
            .await
            .with_context(|| format!("Failed to connect to CDP WebSocket {}", ws_url))?;
        let (mut write, mut read) = ws_stream.split();

        let id = self.cmd_id.fetch_add(1, Ordering::SeqCst);
        let req = json!({
            "id": id,
            "method": method,
            "params": params
        });

        write.send(Message::Text(req.to_string())).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, read.next()).await {
            let msg = msg?;
            if let Message::Text(txt) = msg {
                let parsed: Value = serde_json::from_str(&txt)?;
                if parsed.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    if let Some(err) = parsed.get("error") {
                        return Err(anyhow!("CDP error in {}: {}", method, err));
                    }
                    return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }

        Err(anyhow!("Timed out waiting for CDP response to {}", method))
    }

    /// Uploads local files/images directly into Gemini's hidden file inputs via CDP `DOM.setFileInputFiles`.
    pub async fn attach_files(&self, file_paths: &[String]) -> Result<usize> {
        if file_paths.is_empty() {
            return Ok(0);
        }
        self.ensure_launched(false).await?;
        let target = self.ensure_gemini_tab().await?;
        let ws_url = target
            .ws_url
            .ok_or_else(|| anyhow!("Target missing webSocketDebuggerUrl"))?;

        self.wait_for_document_ready(&ws_url, true, 8000).await?;

        let (ws_stream, _) = connect_async(&ws_url)
            .await
            .with_context(|| format!("Failed to connect to CDP WebSocket {}", ws_url))?;
        let (mut write, mut read) = ws_stream.split();

        let mut next_id = self.cmd_id.fetch_add(10, Ordering::SeqCst);
        let mut call_cdp = |method: &str, params: Value| {
            let id = next_id;
            next_id += 1;
            let req = json!({ "id": id, "method": method, "params": params });
            async move { (id, req.to_string()) }
        };

        macro_rules! cdp_rpc {
            ($method:expr, $params:expr) => {{
                let (id, payload) = call_cdp($method, $params).await;
                write.send(Message::Text(payload)).await?;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                let mut found: Option<Value> = None;
                while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, read.next()).await {
                    let msg = msg?;
                    if let Message::Text(txt) = msg {
                        let parsed: Value = serde_json::from_str(&txt)?;
                        if parsed.get("id").and_then(|v| v.as_u64()) == Some(id) {
                            if let Some(err) = parsed.get("error") {
                                return Err(anyhow!("CDP error in {}: {}", $method, err));
                            }
                            found = Some(parsed.get("result").cloned().unwrap_or(Value::Null));
                            break;
                        }
                    }
                }
                found.ok_or_else(|| anyhow!("Timed out waiting for {}", $method))?
            }};
        }

        let _ = cdp_rpc!("DOM.enable", json!({}));
        let doc = cdp_rpc!("DOM.getDocument", json!({ "depth": -1 }));
        let root_id = doc
            .pointer("/root/nodeId")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow!("Missing DOM root nodeId"))?;

        let mut image_files = Vec::new();
        let mut doc_files = Vec::new();
        for p in file_paths {
            let lower = p.to_lowercase();
            if lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".webp")
                || lower.ends_with(".gif")
                || lower.ends_with(".mp4")
                || lower.ends_with(".mov")
            {
                image_files.push(p.clone());
            } else {
                doc_files.push(p.clone());
            }
        }

        let mut attached = 0usize;
        if !image_files.is_empty() {
            let q = cdp_rpc!(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": "input.hidden-file-input[accept*='image']" })
            );
            let node_id = q.get("nodeId").and_then(|v| v.as_u64()).unwrap_or(0);
            if node_id > 0 {
                let _ = cdp_rpc!(
                    "DOM.setFileInputFiles",
                    json!({ "nodeId": node_id, "files": image_files })
                );
                attached += image_files.len();
            } else {
                doc_files.extend(image_files);
            }
        }

        if !doc_files.is_empty() {
            let q = cdp_rpc!(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": "input.hidden-file-input[accept*='.txt'], input[type='file']" })
            );
            let node_id = q.get("nodeId").and_then(|v| v.as_u64()).unwrap_or(0);
            if node_id > 0 {
                let _ = cdp_rpc!(
                    "DOM.setFileInputFiles",
                    json!({ "nodeId": node_id, "files": doc_files })
                );
                attached += doc_files.len();
            }
        }

        Ok(attached)
    }

    pub async fn is_running(&self) -> bool {
        self.list_targets().await.is_ok()
    }

    pub async fn close(&self) {
        self.close_gracefully().await;
    }

    /// Zero-Interference Guard: refuses to evaluate any JavaScript while the user is on accounts.google.com
    pub async fn eval_js_on_gemini(&self, bridge_init_js: &str, expr: &str) -> Result<Value> {
        self.ensure_launched(false).await?;
        let mut target = self.ensure_gemini_tab().await?;

        if target.url.contains("accounts.google.com") {
            return Err(anyhow!(
                "LOGIN_REQUIRED: Trusted Chrome is currently on Google Sign-In ({}). Complete login in the browser window first.",
                target.url
            ));
        }

        let mut ws_url = target
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("Target missing webSocketDebuggerUrl"))?;

        if !target.url.contains("gemini.google.com") {
            self.send_cdp_command(
                &ws_url,
                "Page.navigate",
                json!({ "url": "https://gemini.google.com/app" }),
            )
            .await?;
            tokio::time::sleep(Duration::from_millis(800)).await;

            // Re-check URL after navigation to uphold Zero-Interference Login Guard
            if let Ok(Some(refreshed)) = self.find_gemini_target().await {
                target = refreshed;
                if target.url.contains("accounts.google.com") {
                    return Err(anyhow!(
                        "LOGIN_REQUIRED: Trusted Chrome redirected to Google Sign-In ({}). Complete login in the browser window first.",
                        target.url
                    ));
                }
                if let Some(u) = target.ws_url.clone() {
                    ws_url = u;
                }
            }
        }

        // Wait until document.body & Gemini UI are hydrated so DOM helpers never hit null document.body
        let need_ui = expr.contains("submitPrompt")
            || expr.contains("scanModelsAndThinking")
            || expr.contains("checkAuthState")
            || expr.contains("triggerNativeRedo")
            || expr.contains("triggerEditTurn");
        self.wait_for_document_ready(&ws_url, need_ui, if need_ui { 9000 } else { 3500 })
            .await?;

        let full_script = format!(
            "(async () => {{ {bridge_init_js}\n return await ({expr}); }})()"
        );

        let res = self
            .send_cdp_command(
                &ws_url,
                "Runtime.evaluate",
                json!({
                    "expression": full_script,
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            return Err(anyhow!("JS evaluation exception: {}", exc));
        }

        Ok(res
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn navigate(&self, url: &str) -> Result<()> {
        self.ensure_launched(false).await?;
        let target = self.ensure_gemini_tab().await?;
        if let Some(ws_url) = target.ws_url {
            self.send_cdp_command(&ws_url, "Page.navigate", json!({ "url": url }))
                .await?;
            tokio::time::sleep(Duration::from_millis(450)).await;
            let _ = self.wait_for_document_ready(&ws_url, true, 8000).await;
        }
        Ok(())
    }

    /// Toggles Chrome between visible interactive login window and unobtrusive background mode.
    pub async fn set_window_visibility(&self, visible: bool) -> Result<()> {
        let Some(target) = self.find_gemini_target().await? else {
            return Ok(());
        };
        let Some(ws_url) = target.ws_url else {
            return Ok(());
        };

        if let Ok(win_info) = self
            .send_cdp_command(&ws_url, "Browser.getWindowForTarget", json!({}))
            .await
        {
            if let Some(window_id) = win_info.get("windowId").and_then(|v| v.as_u64()) {
                let bounds = if visible {
                    json!({
                        "windowState": "normal",
                        "left": 100,
                        "top": 80,
                        "width": 1280,
                        "height": 860
                    })
                } else {
                    // Move unobtrusively offscreen while keeping windowState "normal"
                    // so macOS/Windows renderers never throttle Gemini streaming mutations!
                    json!({
                        "windowState": "normal",
                        "left": -3200,
                        "top": 80
                    })
                };
                let _ = self
                    .send_cdp_command(
                        &ws_url,
                        "Browser.setWindowBounds",
                        json!({ "windowId": window_id, "bounds": bounds }),
                    )
                    .await;
            }
        }

        if visible {
            let _ = self
                .send_cdp_command(&ws_url, "Page.bringToFront", json!({}))
                .await;
        }
        Ok(())
    }

    pub fn download_dir(&self) -> PathBuf {
        self.profile_dir.join("geminicode-downloads")
    }

    pub async fn configure_downloads(&self) -> Result<()> {
        let dl_dir = self.download_dir();
        std::fs::create_dir_all(&dl_dir)?;
        if let Ok(ver) = self.fetch_browser_version().await {
            if let Some(browser_ws) = ver.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                let _ = self
                    .send_cdp_command(
                        browser_ws,
                        "Browser.setDownloadBehavior",
                        json!({
                            "behavior": "allow",
                            "downloadPath": dl_dir.display().to_string(),
                            "eventsEnabled": false
                        }),
                    )
                    .await;
            }
        }
        Ok(())
    }

    /// Opens an isolated background CDP tab to verify a running localhost web application,
    /// drives past start screens, reads Shadow-DOM error overlays (Next.js / Vite / Webpack),
    /// collects uncaught JS exceptions + console.error + HTTP 4xx/5xx failures, captures a PNG screenshot,
    /// and closes the temporary probe tab without disturbing the Gemini conversation tab.
    pub async fn probe_webapp_url(
        &self,
        url: &str,
        screenshot_out: Option<&Path>,
    ) -> Result<WebAppProbeReport> {
        use base64::Engine as _;

        self.ensure_launched(false).await?;
        let ver = self.fetch_browser_version().await?;
        let browser_ws = ver
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing browser webSocketDebuggerUrl"))?;

        let created = self
            .send_cdp_command(
                browser_ws,
                "Target.createTarget",
                json!({ "url": "about:blank", "background": true }),
            )
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Failed to create probe target"))?
            .to_string();

        let probe_res: Result<WebAppProbeReport> = async {
            let mut probe_ws: Option<String> = None;
            for _ in 0..16 {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if let Ok(targets) = self.list_targets().await {
                    if let Some(found) = targets.into_iter().find(|t| t.id == target_id) {
                        if let Some(ws) = found.ws_url {
                            probe_ws = Some(ws);
                            break;
                        }
                    }
                }
            }
            let ws_url = probe_ws.ok_or_else(|| anyhow!("Probe target missing WebSocket URL"))?;

            let (ws_stream, _) = connect_async(&ws_url).await?;
            let (mut write, mut read) = ws_stream.split();

            let mut console_errors: Vec<String> = Vec::new();
            let mut network_errors: Vec<String> = Vec::new();

            macro_rules! send_and_collect {
                ($method:expr, $params:expr) => {{
                    let id = self.cmd_id.fetch_add(1, Ordering::SeqCst);
                    let req = json!({ "id": id, "method": $method, "params": $params });
                    write.send(Message::Text(req.to_string())).await?;
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    let mut out_val = Value::Null;
                    while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, read.next()).await {
                        let msg = msg?;
                        if let Message::Text(txt) = msg {
                            let parsed: Value = serde_json::from_str(&txt)?;
                            if let Some(ev_method) = parsed.get("method").and_then(|v| v.as_str()) {
                                record_cdp_diagnostic_event(
                                    ev_method,
                                    parsed.get("params"),
                                    &mut console_errors,
                                    &mut network_errors,
                                );
                            }
                            if parsed.get("id").and_then(|v| v.as_u64()) == Some(id) {
                                out_val = parsed.get("result").cloned().unwrap_or(Value::Null);
                                break;
                            }
                        }
                    }
                    out_val
                }};
            }

            let _ = send_and_collect!("Page.enable", json!({}));
            let _ = send_and_collect!("Runtime.enable", json!({}));
            let _ = send_and_collect!("Log.enable", json!({}));
            let _ = send_and_collect!("Network.enable", json!({}));
            let _ = send_and_collect!(
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": false })
            );
            let _ = send_and_collect!("Page.navigate", json!({ "url": url }));

            // Drain runtime/network events for ~2.2s while fonts & client bundles hydrate
            let settle_until = tokio::time::Instant::now() + Duration::from_millis(2200);
            while tokio::time::Instant::now() < settle_until {
                match tokio::time::timeout(Duration::from_millis(120), read.next()).await {
                    Ok(Some(Ok(Message::Text(txt)))) => {
                        if let Ok(parsed) = serde_json::from_str::<Value>(&txt) {
                            if let Some(ev_method) = parsed.get("method").and_then(|v| v.as_str()) {
                                record_cdp_diagnostic_event(
                                    ev_method,
                                    parsed.get("params"),
                                    &mut console_errors,
                                    &mut network_errors,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Drive start screen gently (click center + Enter + Space, harmless on static/dashboard apps)
            let _ = send_and_collect!(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": 640, "y": 400, "button": "left", "clickCount": 1 })
            );
            let _ = send_and_collect!(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseReleased", "x": 640, "y": 400, "button": "left", "clickCount": 1 })
            );
            tokio::time::sleep(Duration::from_millis(450)).await;

            // Drain any post-interaction errors
            while let Ok(Some(Ok(Message::Text(txt)))) =
                tokio::time::timeout(Duration::from_millis(120), read.next()).await
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(&txt) {
                    if let Some(ev_method) = parsed.get("method").and_then(|v| v.as_str()) {
                        record_cdp_diagnostic_event(
                            ev_method,
                            parsed.get("params"),
                            &mut console_errors,
                            &mut network_errors,
                        );
                    }
                }
            }

            // Inspect DOM + Shadow-DOM framework error overlays (strictly stripping <style>/<script> so Next.js dev badge CSS is NEVER a false positive!)
            // Also detect uncompiled Tailwind CSS / blown-up unstyled icon SVGs.
            let inspect_js = r#"(() => {
                const title = document.title || "";
                const bodyText = document.body ? (document.body.innerText || "").trim() : "";
                const cleanText = (node) => {
                    if (!node) return "";
                    const clone = node.cloneNode(true);
                    clone.querySelectorAll?.('style, script, noscript, svg').forEach(n => n.remove());
                    return (clone.textContent || "").replace(/\s+/g, " ").trim();
                };
                const overlays = [];
                // Next.js <nextjs-portal>: ONLY inspect actual error dialogs, NEVER the always-mounted dev indicator stylesheet!
                for (const portal of document.querySelectorAll('nextjs-portal')) {
                    const root = portal.shadowRoot || portal;
                    const dialogs = root.querySelectorAll('[data-nextjs-dialog], [data-nextjs-dialog-body], [data-nextjs-error-overlay], [data-nextjs-container-errors]');
                    for (const d of dialogs) {
                        const t = cleanText(d);
                        if (t && t.length > 6) overlays.push(t);
                    }
                }
                // Vite & Webpack error overlays (only mounted on actual compile/runtime errors)
                for (const el of document.querySelectorAll('vite-error-overlay, #vite-error-overlay, #webpack-dev-server-client-overlay, .error-overlay')) {
                    const root = el.shadowRoot || el;
                    const t = cleanText(root);
                    if (t && t.length > 6) overlays.push(t);
                }

                // Visual CSS Health Check: catch uncompiled Tailwind CSS & giant blown-up icon SVGs!
                const cssIssues = [];
                let uncompiledTailwind = false;
                try {
                    for (const sheet of Array.from(document.styleSheets)) {
                        try {
                            for (const rule of Array.from(sheet.cssRules || [])) {
                                if ((rule.cssText || "").includes("@tailwind")) {
                                    uncompiledTailwind = true;
                                    break;
                                }
                            }
                        } catch (_) {}
                    }
                } catch (_) {}
                if (uncompiledTailwind) {
                    cssIssues.push("Uncompiled @tailwind directive found in loaded stylesheet (PostCSS/Tailwind pipeline not running).");
                }
                let giantIconCount = 0;
                for (const svg of document.querySelectorAll('svg')) {
                    const cls = typeof svg.className === 'string' ? svg.className : (svg.getAttribute('class') || '');
                    const hasSmallIconClass = /\b(w-[3-8]|h-[3-8]|size-[3-8])\b/.test(cls);
                    const r = svg.getBoundingClientRect();
                    if (hasSmallIconClass && (r.width > 96 || r.height > 96)) {
                        giantIconCount++;
                    }
                }
                if (giantIconCount > 0) {
                    cssIssues.push(`${giantIconCount} small-class icon <svg> elements rendered >96px wide — Tailwind utility classes are NOT compiling! Check postcss.config.mjs and tailwind.config.ts.`);
                }

                const visualNodes = document.querySelectorAll('canvas, svg, img, video, button, input, table, main, h1, h2, h3').length;
                const isBlank = bodyText.length === 0 && visualNodes === 0;
                return {
                    title,
                    text: bodyText.slice(0, 800),
                    overlay: overlays.join('\n').slice(0, 2400),
                    cssIssues: cssIssues.join('\n'),
                    isBlank
                };
            })()"#;

            let eval_val = send_and_collect!(
                "Runtime.evaluate",
                json!({ "expression": inspect_js, "returnByValue": true })
            );
            let dom_info = eval_val.pointer("/result/value").cloned().unwrap_or(Value::Null);

            let mut screenshot_saved = false;
            if let Some(out_path) = screenshot_out {
                let shot_val = send_and_collect!("Page.captureScreenshot", json!({ "format": "png" }));
                if let Some(b64) = shot_val.get("data").and_then(|v| v.as_str()) {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                        if let Some(parent) = out_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::write(out_path, bytes).is_ok() {
                            screenshot_saved = true;
                        }
                    }
                }
            }

            let overlay_errors = dom_info
                .get("overlay")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let css_issues = dom_info
                .get("cssIssues")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let is_blank = dom_info
                .get("isBlank")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let title = dom_info
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let visible_text_sample = dom_info
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Filter harmless favicon.ico 404s so they don't trigger unnecessary rebuilds
            network_errors.retain(|e| !e.contains("favicon.ico"));
            console_errors.retain(|e| !e.contains("favicon.ico"));

            let mut diag_parts = Vec::new();
            if !overlay_errors.is_empty() {
                diag_parts.push(format!("[FRAMEWORK OVERLAY ERROR]\n{}", overlay_errors));
            }
            if !css_issues.is_empty() {
                diag_parts.push(format!("[UNSTYLED / BROKEN CSS DETECTED]\n{}", css_issues));
            }
            if !console_errors.is_empty() {
                diag_parts.push(format!(
                    "[BROWSER CONSOLE / UNCAUGHT JS ERRORS]\n{}",
                    console_errors.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
                ));
            }
            if !network_errors.is_empty() {
                diag_parts.push(format!(
                    "[HTTP / ASSET ERRORS]\n{}",
                    network_errors.iter().take(8).cloned().collect::<Vec<_>>().join("\n")
                ));
            }
            if is_blank && diag_parts.is_empty() {
                diag_parts.push("[BLANK PAGE] Rendered DOM has zero text and zero interactive/visual elements.".to_string());
            }

            let combined = diag_parts.join("\n\n");
            let healthy = overlay_errors.is_empty()
                && css_issues.is_empty()
                && console_errors.is_empty()
                && !is_blank;

            Ok(WebAppProbeReport {
                url: url.to_string(),
                title,
                visible_text_sample,
                overlay_errors,
                console_errors,
                network_errors,
                is_blank,
                healthy,
                screenshot_saved,
                combined_diagnostics: combined,
            })
        }
        .await;

        let _ = self
            .send_cdp_command(
                browser_ws,
                "Target.closeTarget",
                json!({ "targetId": target_id }),
            )
            .await;

        probe_res
    }
}

fn record_cdp_diagnostic_event(
    method: &str,
    params: Option<&Value>,
    console_errors: &mut Vec<String>,
    network_errors: &mut Vec<String>,
) {
    let Some(p) = params else { return };
    match method {
        "Runtime.exceptionThrown" => {
            let text = p
                .pointer("/exceptionDetails/exception/description")
                .or_else(|| p.pointer("/exceptionDetails/text"))
                .and_then(|v| v.as_str())
                .unwrap_or("Uncaught JS exception");
            let url = p
                .pointer("/exceptionDetails/url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let line = p
                .pointer("/exceptionDetails/lineNumber")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let loc = if !url.is_empty() {
                format!(" ({url}:{line})")
            } else {
                String::new()
            };
            let entry = format!("Uncaught: {text}{loc}");
            if !console_errors.contains(&entry) {
                console_errors.push(entry);
            }
        }
        "Runtime.consoleAPICalled" => {
            let kind = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if kind == "error" {
                let msg = p
                    .get("args")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| {
                                x.get("value")
                                    .and_then(|v| v.as_str())
                                    .or_else(|| x.get("description").and_then(|v| v.as_str()))
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                if !msg.trim().is_empty() {
                    let entry = format!("console.error: {}", msg.trim());
                    if !console_errors.contains(&entry) {
                        console_errors.push(entry);
                    }
                }
            }
        }
        "Log.entryAdded" => {
            let level = p.pointer("/entry/level").and_then(|v| v.as_str()).unwrap_or("");
            if level == "error" {
                let txt = p.pointer("/entry/text").and_then(|v| v.as_str()).unwrap_or("");
                let u = p.pointer("/entry/url").and_then(|v| v.as_str()).unwrap_or("");
                if !txt.is_empty() {
                    let entry = if u.is_empty() {
                        txt.to_string()
                    } else {
                        format!("{txt} ({u})")
                    };
                    if !network_errors.contains(&entry) {
                        network_errors.push(entry);
                    }
                }
            }
        }
        "Network.responseReceived" => {
            let status = p
                .pointer("/response/status")
                .and_then(|v| v.as_u64())
                .unwrap_or(200);
            if status >= 400 {
                let u = p
                    .pointer("/response/url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let entry = format!("HTTP {status}: {u}");
                if !network_errors.contains(&entry) {
                    network_errors.push(entry);
                }
            }
        }
        _ => {}
    }
}
