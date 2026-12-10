//! In-window Dev Browser pane: a native child webview docked inside the GeminiCode window.
//!
//! The same pane serves two drivers:
//! - the user, through the toolbar in the UI (URL bar, back / forward / reload), and
//! - the agent, through the `browser_*` tools below, so it can open what it built, look at it,
//!   click through it, read console errors, and then fix the code.
//!
//! Scripts run through `DesktopCommand::DevPaneEval` and answer over wry IPC, reusing the
//! `embedded_ipc_Waiters` request map (request ids are UUIDs, so they never collide with the
//! Gemini pane's requests).

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::agent::tools::{resolve_sandboxed_path, ToolCall, ToolOutput};
use crate::state::{AppState, DesktopCommand};

/// Helper injected into every Dev Browser page.
pub const DEV_PANE_INIT_JS: &str = include_str!("devpane.js");

/// Page shown when the pane opens with nothing loaded yet.
/// Agent tabs: (urls, active index). The native view shows the active one.
static TABS: std::sync::Mutex<(Vec<String>, usize)> = std::sync::Mutex::new((Vec::new(), 0));

fn mime_for(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "txt" | "md" => "text/plain",
        "json" => "application/json",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

pub const DEV_PANE_BLANK_URL: &str = "about:blank";

const EVAL_TIMEOUT: Duration = Duration::from_secs(12);
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of a browser tool: the text for the model, plus an optional screenshot to attach.
pub struct BrowserToolResult {
    pub output: ToolOutput,
    pub screenshot: Option<PathBuf>,
}

fn desktop_tx(state: &AppState) -> Result<&tokio::sync::mpsc::UnboundedSender<DesktopCommand>> {
    state.desktop_tx.as_ref().ok_or_else(|| {
        anyhow!("The in-window browser needs the desktop app; it is not available in --headless-server mode.")
    })
}

/// Shows or hides the pane.
pub fn set_visible(state: &AppState, visible: bool) -> Result<()> {
    desktop_tx(state)?
        .send(DesktopCommand::DevPaneShow(visible))
        .map_err(|_| anyhow!("Desktop event loop closed"))
}

/// Turns user or agent input into a loadable URL.
/// - `localhost:3000`, `127.0.0.1:8080/x` → `http://…`
/// - `example.com` → `https://example.com`
/// - a path to a file inside the workspace (e.g. `index.html`, `dist/index.html`) → served by
///   GeminiCode's own HTTP server under `/preview/`, so relative assets resolve.
/// Gemini's copy output often turns addresses into markdown links (`[url](url)`) or wraps them in
/// `<...>` or backticks; reduce any of those to the bare address.
pub fn strip_link_markup(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('`').trim().to_string();
    if let Ok(re) = regex::Regex::new(r"^\[([^\]]*)\]\(([^)\s]+)\)$") {
        if let Some(c) = re.captures(&s) {
            s = c[2].to_string();
        }
    }
    s.trim_start_matches('<').trim_end_matches('>').trim().to_string()
}

pub fn normalize_url(state: &AppState, workspace: &Path, raw: &str) -> Result<String> {
    let cleaned = strip_link_markup(raw);
    let s = cleaned.as_str();
    if s.is_empty() {
        return Err(anyhow!("Empty URL"));
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("about:")
        || lower.starts_with("data:")
    {
        return Ok(s.to_string());
    }
    if lower.starts_with("file://") {
        let path = &s["file://".len()..];
        return preview_url_for_file(state, workspace, path);
    }
    if lower.starts_with("localhost")
        || lower.starts_with("127.0.0.1")
        || lower.starts_with("0.0.0.0")
        || lower.starts_with("[::1]")
    {
        return Ok(format!("http://{s}"));
    }
    if let Ok(candidate) = resolve_sandboxed_path(workspace, s) {
        if candidate.exists() {
            return preview_url_for_file(state, workspace, s);
        }
    }
    let file_like = [".html", ".htm", ".js", ".css", ".json", ".svg", ".png", ".md", ".txt"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    if file_like {
        return Err(anyhow!(
            "'{s}' is not a file in the workspace {}.",
            workspace.display()
        ));
    }
    if s.contains('.') && !s.contains(' ') && !s.starts_with('/') {
        return Ok(format!("https://{s}"));
    }
    Err(anyhow!(
        "'{s}' is neither a URL nor a file inside the workspace."
    ))
}

fn preview_url_for_file(state: &AppState, workspace: &Path, path: &str) -> Result<String> {
    let full = resolve_sandboxed_path(workspace, path)?;
    let full = if full.is_dir() { full.join("index.html") } else { full };
    if !full.is_file() {
        return Err(anyhow!("File not found in workspace: {}", full.display()));
    }
    let root = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let rel = full
        .strip_prefix(&root)
        .map_err(|_| anyhow!("File is outside the workspace"))?
        .to_string_lossy()
        .replace('\\', "/");
    let base = state
        .server_base_url
        .get()
        .ok_or_else(|| anyhow!("Local HTTP server is not ready yet"))?;
    let encoded: Vec<String> = rel.split('/').map(percent_encode_segment).collect();
    Ok(format!("{base}/preview/{}", encoded.join("/")))
}

fn percent_encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Loads a URL in the pane (showing it first) and waits for the document to finish loading.
pub async fn navigate(state: &Arc<AppState>, url: &str) -> Result<()> {
    let tx = desktop_tx(state)?;
    tx.send(DesktopCommand::DevPaneShow(true))
        .map_err(|_| anyhow!("Desktop event loop closed"))?;
    tx.send(DesktopCommand::DevPaneNavigate(url.to_string()))
        .map_err(|_| anyhow!("Desktop event loop closed"))?;
    // Give the old document time to start unloading so we do not read its readyState.
    tokio::time::sleep(Duration::from_millis(300)).await;
    wait_for_load(state).await
}

/// Polls `document.readyState` until `complete`, tolerating evals lost to navigation.
pub async fn wait_for_load(state: &Arc<AppState>) -> Result<()> {
    let deadline = tokio::time::Instant::now() + LOAD_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(v) = eval_with_timeout(state, "document.readyState", Duration::from_secs(3)).await {
            if v.as_str() == Some("complete") {
                // Let client-side frameworks hydrate and render.
                tokio::time::sleep(Duration::from_millis(400)).await;
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(anyhow!(
        "Page did not finish loading within {}s (it may still be usable; take a snapshot).",
        LOAD_TIMEOUT.as_secs()
    ))
}

/// Evaluates a JS expression (may be a Promise) in the pane, with the helper guaranteed present.
pub async fn eval(state: &Arc<AppState>, expr: &str) -> Result<Value> {
    eval_with_timeout(state, expr, EVAL_TIMEOUT).await
}

async fn eval_with_timeout(state: &Arc<AppState>, expr: &str, timeout: Duration) -> Result<Value> {
    let tx = desktop_tx(state)?;
    let req_id = Uuid::new_v4().to_string();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state
        .embedded_ipc_Waiters
        .write()
        .await
        .insert(req_id.clone(), reply_tx);

    let script = format!(
        "(async () => {{
            const __rid = {rid};
            try {{
                {init}
                const __v = await ({expr});
                window.ipc.postMessage(JSON.stringify({{ request_id: __rid, ok: true, value: __v === undefined ? null : __v }}));
            }} catch (err) {{
                window.ipc.postMessage(JSON.stringify({{ request_id: __rid, ok: false, error: (err && err.message) ? err.message : String(err) }}));
            }}
        }})();",
        rid = serde_json::to_string(&req_id)?,
        init = DEV_PANE_INIT_JS,
        expr = expr,
    );

    if tx.send(DesktopCommand::DevPaneEval { script }).is_err() {
        state.embedded_ipc_Waiters.write().await.remove(&req_id);
        return Err(anyhow!("Desktop event loop closed"));
    }

    let val = match tokio::time::timeout(timeout, reply_rx).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => return Err(anyhow!("Browser reply channel dropped")),
        Err(_) => {
            state.embedded_ipc_Waiters.write().await.remove(&req_id);
            return Err(anyhow!(
                "Timed out after {}s waiting for the page (it may be navigating or blocked by a dialog).",
                timeout.as_secs()
            ));
        }
    };
    if let Some(err) = val.get("__ipc_error").and_then(|v| v.as_str()) {
        return Err(anyhow!("{err}"));
    }
    Ok(val)
}

fn render_snapshot(snap: &Value) -> String {
    let s = |k: &str| snap.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let mut out = format!("URL: {}\nTitle: {}\n", s("url"), s("title"));
    if let Some(sc) = snap.get("scroll") {
        out.push_str(&format!(
            "Scroll: y={} of {} (viewport {})\n",
            sc.get("y").and_then(|v| v.as_i64()).unwrap_or(0),
            sc.get("height").and_then(|v| v.as_i64()).unwrap_or(0),
            sc.get("viewport").and_then(|v| v.as_i64()).unwrap_or(0),
        ));
    }
    out.push_str("\nInteractive elements (use ref with browser_click / browser_type):\n");
    let elements = snap.get("elements").and_then(|v| v.as_array());
    match elements {
        Some(list) if !list.is_empty() => {
            for e in list {
                if let Some(line) = e.as_str() {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        _ => out.push_str("(none visible)\n"),
    }
    out.push_str("\nVisible text:\n");
    let text = s("text");
    out.push_str(if text.is_empty() { "(page has no visible text)" } else { text });
    if snap.get("textTruncated").and_then(|v| v.as_bool()) == Some(true) {
        out.push_str("\n…(truncated; scroll with browser_scroll to read more)");
    }
    out
}

fn render_logs(logs: &Value, only_problems: bool) -> String {
    let Some(list) = logs.as_array() else {
        return String::new();
    };
    list.iter()
        .filter(|l| {
            !only_problems
                || matches!(
                    l.get("level").and_then(|v| v.as_str()),
                    Some("error") | Some("warn")
                )
        })
        .map(|l| {
            format!(
                "[{}] {}",
                l.get("level").and_then(|v| v.as_str()).unwrap_or("log"),
                l.get("text").and_then(|v| v.as_str()).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn snapshot_text(state: &Arc<AppState>) -> Result<String> {
    let snap = eval(state, "window.__gc.snapshot()").await?;
    Ok(render_snapshot(&snap))
}

/// Runs an action, then reports what it did, any new console errors, and a fresh snapshot.
async fn act_then_snapshot(state: &Arc<AppState>, action_js: &str) -> Result<String> {
    let before_seq = eval(state, "window.__gc.lastSeq()")
        .await
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let url_before = state.dev_pane_status().url;
    let msg = eval(state, action_js).await?;
    tokio::time::sleep(Duration::from_millis(450)).await;
    let _ = wait_for_load(state).await;

    let mut out = msg.as_str().unwrap_or("Done").to_string();
    let url_after = state.dev_pane_status().url;
    if url_after != url_before && !url_after.is_empty() {
        out.push_str(&format!("\nNavigated to {url_after}"));
    } else if let Ok(logs) = eval(state, &format!("window.__gc.logsSince({before_seq})")).await {
        // Logs only survive within one document; after a navigation they start fresh.
        let problems = render_logs(&logs, true);
        if !problems.is_empty() {
            out.push_str(&format!("\n\nNew console errors/warnings:\n{problems}"));
        }
    }
    out.push_str("\n\n");
    out.push_str(&snapshot_text(state).await?);
    Ok(out)
}

fn target_js(args: &Value) -> Result<String> {
    let mut t = serde_json::Map::new();
    for key in ["ref", "selector", "text"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                t.insert(key.to_string(), json!(v));
            }
        }
    }
    if t.is_empty() {
        return Err(anyhow!(
            "Pass a target: 'ref' (from browser_snapshot, e.g. \"e3\"), 'selector' (CSS) or 'text' (visible label)."
        ));
    }
    Ok(Value::Object(t).to_string())
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// Takes a PNG of the pane's current URL with the background Chrome engine.
/// The pane itself is a system webview without a capture API, so this loads the same URL in a
/// fresh headless tab: page state from clicks or typing in the pane is not reproduced.
async fn screenshot(state: &Arc<AppState>) -> Result<(String, PathBuf)> {
    let url = state.dev_pane_status().url;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(anyhow!("Nothing to capture: the browser is on '{url}'. Open a page first."));
    }
    let chrome = state.browser.active_chrome(state).await?;
    let dir = state.data_dir.join("attachments");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!("devbrowser_{}.png", Uuid::new_v4().simple()));
    let report = chrome.probe_webapp_url(&url, Some(&path)).await?;
    if !report.screenshot_saved {
        return Err(anyhow!("Chrome could not capture {url}"));
    }
    let mut text = format!(
        "Screenshot of {url} (1280x800, fresh load) is attached to this message; look at it.\n\
         Note: it is a fresh load of the URL, so state from clicks or typing in the pane is not in it."
    );
    if !report.combined_diagnostics.is_empty() {
        text.push_str(&format!("\n\nDiagnostics from that load:\n{}", report.combined_diagnostics));
    }
    Ok((text, path))
}

/// Executes one `browser_*` tool call against the in-window pane.
pub async fn execute_browser_tool(
    state: &Arc<AppState>,
    workspace: &Path,
    call: &ToolCall,
) -> BrowserToolResult {
    let mut shot: Option<PathBuf> = None;
    let res: Result<String> = async {
        let args = &call.args;
        // Every browser tool brings the pane into view so the user can watch the agent work.
        set_visible(state, true)?;
        match call.tool.as_str() {
            "browser_open" | "browser_navigate" => {
                let raw = str_arg(args, "url")
                    .or_else(|| str_arg(args, "path"))
                    .ok_or_else(|| anyhow!("Missing 'url' argument"))?;
                let url = normalize_url(state, workspace, raw)?;
                let load_note = match navigate(state, &url).await {
                    Ok(()) => String::new(),
                    Err(e) => format!("Warning: {e}\n"),
                };
                let snap = snapshot_text(state).await?;
                let logs = eval(state, "window.__gc.logsSince(0)").await.unwrap_or(Value::Null);
                let problems = render_logs(&logs, true);
                let mut out = format!("Opened {url}\n{load_note}\n{snap}");
                if !problems.is_empty() {
                    out.push_str(&format!("\n\nConsole errors/warnings:\n{problems}"));
                }
                Ok(out)
            }
            "browser_snapshot" => snapshot_text(state).await,
            "browser_click" => {
                let t = target_js(args)?;
                act_then_snapshot(state, &format!("window.__gc.click({t})")).await
            }
            "browser_type" => {
                let t = target_js(args)?;
                let text = str_arg(args, "text").ok_or_else(|| anyhow!("Missing 'text' argument"))?;
                let opts = json!({
                    "submit": args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false),
                    "clear": args.get("clear").and_then(|v| v.as_bool()).unwrap_or(true),
                });
                act_then_snapshot(
                    state,
                    &format!("window.__gc.type({t}, {}, {opts})", serde_json::to_string(text)?),
                )
                .await
            }
            "browser_press" => {
                let key = str_arg(args, "key").ok_or_else(|| anyhow!("Missing 'key' argument (e.g. \"Enter\", \"Escape\", \"ArrowDown\")"))?;
                act_then_snapshot(state, &format!("window.__gc.press({})", serde_json::to_string(key)?)).await
            }
            "browser_scroll" => {
                let opts = if let Ok(t) = target_js(args) {
                    format!("{{ target: {t} }}")
                } else {
                    let dy = args.get("dy").and_then(|v| v.as_f64());
                    match dy {
                        Some(d) => format!("{{ dy: {d} }}"),
                        None => "{}".to_string(),
                    }
                };
                act_then_snapshot(state, &format!("window.__gc.scroll({opts})")).await
            }
            "browser_back" => act_then_snapshot(state, "(history.back(), 'Went back')").await,
            "browser_forward" => act_then_snapshot(state, "(history.forward(), 'Went forward')").await,
            "browser_reload" => {
                desktop_tx(state)?
                    .send(DesktopCommand::DevPaneReload)
                    .map_err(|_| anyhow!("Desktop event loop closed"))?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = wait_for_load(state).await;
                Ok(format!("Reloaded.\n\n{}", snapshot_text(state).await?))
            }
            "browser_console" => {
                let logs = eval(state, "window.__gc.logsSince(0)").await?;
                let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(true);
                let text = render_logs(&logs, !all);
                Ok(if text.is_empty() {
                    "No console output since this page loaded.".to_string()
                } else {
                    text
                })
            }
            "browser_network" => {
                let filter = serde_json::to_string(&str_arg(args, "filter").unwrap_or_default())?;
                let v = eval(state, &format!("window.__gc.network ? window.__gc.network({filter}) : null")).await?;
                let Some(items) = v.as_array() else {
                    return Ok("Network log unavailable on this page; reload it with browser_reload".into());
                };
                if items.is_empty() {
                    return Ok("No matching requests since this page loaded".into());
                }
                let mut lines: Vec<String> = items
                    .iter()
                    .map(|e| {
                        let mut l = format!(
                            "{} {} {} {}ms {}",
                            e["status"].as_u64().map(|n| n.to_string()).unwrap_or_else(|| e["status"].as_str().unwrap_or("-").to_string()),
                            e["method"].as_str().unwrap_or("GET"),
                            e["kind"].as_str().unwrap_or(""),
                            e["ms"],
                            e["url"].as_str().unwrap_or("")
                        );
                        if let Some(err) = e["error"].as_str() {
                            l.push_str(&format!("  error: {err}"));
                        }
                        if let Some(b) = e["body"].as_str().filter(|b| !b.is_empty()) {
                            l.push_str(&format!("\n    body: {}", b.replace('\n', " ")));
                        }
                        l
                    })
                    .collect();
                let n = lines.len();
                if n > 150 {
                    lines.drain(..n - 150);
                }
                Ok(format!("{n} request(s), newest last:\n{}", lines.join("\n")))
            }
            "browser_upload" => {
                // puts workspace files into an <input type=file>, as if the user picked them
                let sel = serde_json::to_string(&str_arg(args, "selector").unwrap_or("input[type=file]"))?;
                let paths: Vec<String> = match args.get("paths").and_then(|v| v.as_array()) {
                    Some(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                    None => vec![str_arg(args, "path").ok_or_else(|| anyhow!("Missing 'path' or 'paths'"))?.to_string()],
                };
                let mut files = Vec::new();
                for p in &paths {
                    let full = crate::agent::tools::resolve_sandboxed_path(workspace, p)?;
                    let bytes = std::fs::read(&full).with_context(|| format!("cannot read {p}"))?;
                    if bytes.len() > 25 * 1024 * 1024 {
                        return Err(anyhow!("{p} is larger than 25 MB"));
                    }
                    use base64::Engine;
                    let name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
                    let mime = mime_for(&name);
                    files.push(json!({"name": name, "type": mime, "b64": base64::engine::general_purpose::STANDARD.encode(&bytes)}));
                }
                let files_js = serde_json::to_string(&files)?;
                act_then_snapshot(state, &format!(r#"(() => {{
  const input = document.querySelector({sel});
  if (!input) return 'No file input matches the selector';
  const dt = new DataTransfer();
  for (const f of {files_js}) {{
    const bin = atob(f.b64); const u8 = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
    dt.items.add(new File([u8], f.name, {{ type: f.type }}));
  }}
  input.files = dt.files;
  input.dispatchEvent(new Event('input', {{ bubbles: true }}));
  input.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return `Attached ${{dt.files.length}} file(s): ${{[...dt.files].map(f => f.name).join(', ')}}`;
}})()"#)).await
            }
            "browser_tabs" => {
                // Tabs share the one browser view: switching saves the current page and opens the other.
                let action = str_arg(args, "action").unwrap_or("list");
                let cur_url = state.dev_pane_status().url;
                let (list, goto) = {
                let mut tabs = TABS.lock().map_err(|_| anyhow!("tabs lock"))?;
                if tabs.0.is_empty() {
                    tabs.0.push(cur_url.clone());
                }
                let active = tabs.1.min(tabs.0.len() - 1);
                tabs.0[active] = cur_url.clone();
                let goto: Option<String> = match action {
                    "new" => {
                        let raw = str_arg(args, "url").unwrap_or("about:blank");
                        let url = if raw == "about:blank" { raw.to_string() } else { normalize_url(state, workspace, raw)? };
                        tabs.0.push(url.clone());
                        tabs.1 = tabs.0.len() - 1;
                        Some(url)
                    }
                    "switch" | "close" => {
                        let i = args.get("index").and_then(|v| v.as_u64()).ok_or_else(|| anyhow!("Missing 'index' (see browser_tabs list)"))? as usize;
                        if i >= tabs.0.len() {
                            return Err(anyhow!("No tab {i}; there are {}", tabs.0.len()));
                        }
                        if action == "switch" {
                            tabs.1 = i;
                            Some(tabs.0[i].clone())
                        } else {
                            tabs.0.remove(i);
                            if tabs.0.is_empty() {
                                tabs.0.push("about:blank".into());
                            }
                            let was_active = i == active;
                            if i < active || tabs.1 >= tabs.0.len() {
                                tabs.1 = tabs.1.saturating_sub(1);
                            }
                            was_active.then(|| tabs.0[tabs.1].clone())
                        }
                    }
                    "list" => None,
                    other => return Err(anyhow!("Unknown action '{other}': use list, new, switch or close")),
                };
                let list = tabs.0.iter().enumerate().map(|(i, u)| format!("{}{i}: {u}", if i == tabs.1 { "* " } else { "  " })).collect::<Vec<_>>().join("\n");
                (list, goto)
                };
                match goto {
                    Some(u) => {
                        let _ = navigate(state, &u).await;
                        Ok(format!("Tabs (* = active):\n{list}\n\n{}", snapshot_text(state).await?))
                    }
                    None => Ok(format!("Tabs (* = active):\n{list}")),
                }
            }
            "browser_extract" => {
                // what: text | html | links | images | tables | forms | meta ; optional selector
                let what = str_arg(args, "what").unwrap_or_else(|| "text".into());
                let sel = serde_json::to_string(&str_arg(args, "selector").unwrap_or_else(|| "body".into()))?;
                let what_js = serde_json::to_string(&what)?;
                let v = eval(state, &format!(r#"(() => {{
  const w = {what_js}; const roots = [...document.querySelectorAll({sel})];
  if (!roots.length) return 'No element matches the selector';
  const abs = (u) => {{ try {{ return new URL(u, location.href).href; }} catch (_) {{ return u; }} }};
  const all = (q) => roots.flatMap(r => [...r.querySelectorAll(q)]);
  if (w === 'html') return roots.map(r => r.outerHTML).join('\n').slice(0, 60000);
  if (w === 'links') return all('a[href]').map(a => `${{(a.innerText||a.title||'').trim().slice(0,80)}} -> ${{abs(a.getAttribute('href'))}}`).join('\n');
  if (w === 'images') return all('img').map(i => `${{i.alt||''}} -> ${{abs(i.currentSrc||i.src)}}`).join('\n');
  if (w === 'tables') return all('table').map(t => [...t.rows].map(r => [...r.cells].map(c => c.innerText.trim()).join(' | ')).join('\n')).join('\n\n');
  if (w === 'forms') return all('input,select,textarea').map(e => `${{e.tagName.toLowerCase()}} name=${{e.name||''}} type=${{e.type||''}} value=${{e.value||''}} label=${{(e.labels&&e.labels[0]?e.labels[0].innerText:e.placeholder||'').trim()}}`).join('\n');
  if (w === 'meta') return JSON.stringify({{title: document.title, url: location.href, description: document.querySelector('meta[name=description]')?.content, og: Object.fromEntries([...document.querySelectorAll('meta[property^="og:"]')].map(m => [m.getAttribute('property'), m.content]))}}, null, 2);
  return roots.map(r => r.innerText).join('\n').slice(0, 60000);
}})()"#)).await?;
                let mut s = v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
                if s.len() > 30000 { s.truncate(30000); s.push_str("\n…(truncated)"); }
                Ok(s)
            }
            "browser_remove" => {
                let sel = serde_json::to_string(&str_arg(args, "selector").ok_or_else(|| anyhow!("Missing 'selector'"))?)?;
                act_then_snapshot(state, &format!("(() => {{ const els = document.querySelectorAll({sel}); els.forEach(e => e.remove()); return `Removed ${{els.length}} element(s)`; }})()")).await
            }
            "browser_hover" => {
                let t = target_js(args)?;
                act_then_snapshot(state, &format!("(() => {{ const r = window.__gc.click; const el = (window.__gc.resolve ? window.__gc.resolve({t}) : null) || document.querySelector({t}.selector || 'body'); if (!el) return 'Not found'; for (const ev of ['pointerover','mouseover','pointerenter','mouseenter','pointermove','mousemove']) el.dispatchEvent(new MouseEvent(ev, {{bubbles: true}})); return 'Hovered'; }})()")).await
            }
            "browser_select" => {
                let sel = serde_json::to_string(&str_arg(args, "selector").ok_or_else(|| anyhow!("Missing 'selector'"))?)?;
                let val = serde_json::to_string(&str_arg(args, "value").unwrap_or_default())?;
                act_then_snapshot(state, &format!("(() => {{ const e = document.querySelector({sel}); if (!e) return 'Not found'; const o = [...(e.options||[])].find(o => o.value === {val} || o.text.trim() === {val}); e.value = o ? o.value : {val}; e.dispatchEvent(new Event('input', {{bubbles: true}})); e.dispatchEvent(new Event('change', {{bubbles: true}})); return 'Selected ' + e.value; }})()")).await
            }
            "browser_wait" => {
                let ms = args.get("ms").and_then(|v| v.as_u64()).unwrap_or(0).min(30_000);
                if let Some(text) = str_arg(args, "text") {
                    let t = serde_json::to_string(&text)?;
                    for _ in 0..30 {
                        if eval(state, &format!("document.body && document.body.innerText.includes({t})")).await?.as_bool() == Some(true) {
                            return snapshot_text(state).await;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    return Err(anyhow!("Text {text:?} did not appear within 15s"));
                }
                tokio::time::sleep(Duration::from_millis(ms.max(500))).await;
                snapshot_text(state).await
            }
            "browser_media" => {
                // action: play | pause | mute | unmute | seek (seconds) | speed (rate) | info | fullscreen
                let action = serde_json::to_string(&str_arg(args, "action").unwrap_or_else(|| "info".into()))?;
                let value = args.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let v = eval(state, &format!(r#"(async () => {{
  const m = [...document.querySelectorAll('video,audio')].sort((a,b) => (b.clientWidth*b.clientHeight)-(a.clientWidth*a.clientHeight))[0];
  if (!m) return 'No video or audio element on this page';
  const a = {action}, v = {value};
  if (a === 'play') {{ try {{ await m.play(); }} catch (e) {{ m.muted = true; await m.play(); }} }}
  else if (a === 'pause') m.pause();
  else if (a === 'mute') m.muted = true;
  else if (a === 'unmute') m.muted = false;
  else if (a === 'seek') m.currentTime = v;
  else if (a === 'speed') m.playbackRate = v || 1;
  else if (a === 'fullscreen') m.requestFullscreen && m.requestFullscreen();
  return `${{m.paused ? 'paused' : 'playing'}} at ${{m.currentTime.toFixed(1)}}s of ${{(m.duration||0).toFixed(1)}}s, muted=${{m.muted}}, speed=${{m.playbackRate}}, src=${{m.currentSrc}}`;
}})()"#)).await?;
                Ok(v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
            }
            "browser_copy" => {
                // copies the given text, or the text of a selector, or the page selection, to the Mac clipboard
                let text = match str_arg(args, "text") {
                    Some(t) => t.to_string(),
                    None => {
                        let sel = serde_json::to_string(&str_arg(args, "selector").unwrap_or_default())?;
                        let v = eval(state, &format!("(() => {{ const s = {sel}; if (s) {{ const e = document.querySelector(s); return e ? (e.value ?? e.innerText) : ''; }} return String(getSelection()); }})()")).await?;
                        v.as_str().unwrap_or("").to_string()
                    }
                };
                use std::io::Write;
                let mut c = if cfg!(windows) { std::process::Command::new("clip") } else { std::process::Command::new("pbcopy") }
                    .stdin(std::process::Stdio::piped())
                    .spawn()?;
                c.stdin.take().ok_or_else(|| anyhow!("pbcopy"))?.write_all(text.as_bytes())?;
                c.wait()?;
                Ok(format!("Copied {} characters to the clipboard", text.chars().count()))
            }
            "browser_paste" => {
                // pastes the Mac clipboard (or given text) into the focused field, or into `selector`
                let text = match str_arg(args, "text") {
                    Some(t) => t.to_string(),
                    None => {
                        let out = if cfg!(windows) {
                            std::process::Command::new("powershell").args(["-NoProfile", "-Command", "Get-Clipboard"]).output()?
                        } else {
                            std::process::Command::new("pbpaste").output()?
                        };
                        String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string()
                    }
                };
                let t = serde_json::to_string(&text)?;
                let sel = serde_json::to_string(&str_arg(args, "selector").unwrap_or_default())?;
                act_then_snapshot(state, &format!("(() => {{ const s = {sel}; const e = s ? document.querySelector(s) : document.activeElement; if (!e) return 'Nothing focused'; e.focus(); const dt = new DataTransfer(); dt.setData('text/plain', {t}); const ok = e.dispatchEvent(new ClipboardEvent('paste', {{clipboardData: dt, bubbles: true, cancelable: true}})); if (ok && !document.execCommand('insertText', false, {t})) {{ if ('value' in e) e.value += {t}; else e.textContent += {t}; e.dispatchEvent(new Event('input', {{bubbles: true}})); }} return 'Pasted'; }})()")).await
            }
            "browser_inject" => {
                // adds a <script> or <style> to the page (persists until reload)
                let code = str_arg(args, "code").or_else(|| str_arg(args, "js")).ok_or_else(|| anyhow!("Missing 'code'"))?;
                let kind = if str_arg(args, "type").as_deref() == Some("css") { "style" } else { "script" };
                let c = serde_json::to_string(&code)?;
                let v = eval(state, &format!("(() => {{ const el = document.createElement('{kind}'); el.textContent = {c}; (document.head || document.documentElement).appendChild(el); return 'Injected {kind}'; }})()")).await?;
                Ok(v.as_str().unwrap_or("Injected").to_string())
            }
            "browser_eval" => {
                let expr = str_arg(args, "expression")
                    .or_else(|| str_arg(args, "js"))
                    .ok_or_else(|| anyhow!("Missing 'expression' argument"))?;
                let v = eval(state, &format!("(async () => ({expr}))()")).await?;
                let mut s = if let Some(st) = v.as_str() {
                    st.to_string()
                } else {
                    serde_json::to_string_pretty(&v)?
                };
                if s.len() > 8000 {
                    s.truncate(8000);
                    s.push_str("\n…(truncated)");
                }
                Ok(s)
            }
            "browser_screenshot" => {
                let (text, path) = screenshot(state).await?;
                shot = Some(path);
                Ok(text)
            }
            "browser_close" => {
                set_visible(state, false)?;
                Ok("Browser pane hidden.".to_string())
            }
            other => Err(anyhow!("Unknown browser tool '{other}'")),
        }
    }
    .await;

    let output = match res {
        Ok(output) => ToolOutput {
            tool: call.tool.clone(),
            success: true,
            output,
            diff: None,
        },
        Err(e) => ToolOutput {
            tool: call.tool.clone(),
            success: false,
            output: format!("Error: {e}"),
            diff: None,
        },
    };
    BrowserToolResult { output, screenshot: shot }
}

/// Tool reference appended to the agent preamble.
pub const BROWSER_TOOLS_DOC: &str = r##"- In-app browser (a pane inside this app that I can see too). Use it for ANY website the user asks about (open sites, search, click, type, play videos, fill forms), and to check what you built, then fix what is wrong. When the user asks you to do something in a browser, do it here with these tools; never build an app or script for it:
  `browser_open` (`{"url": "http://localhost:3000"}` or a workspace file like `{"url": "index.html"}`) returns the page's text, interactive elements with refs like `[e3]`, and console errors
  `browser_snapshot`, `browser_click` (`{"ref": "e3"}` or `{"text": "Sign up"}` or `{"selector": "#submit"}`), `browser_type` (`{"ref": "e5", "text": "hello", "submit": true}`), `browser_press` (`{"key": "Enter"}`), `browser_scroll` (`{"dy": 800}`), `browser_back`, `browser_forward`, `browser_reload`
  `browser_tabs` (`{"action": "list|new|switch|close", "url": "...", "index": 1}`) keeps several pages open; `browser_network` (`{"filter": "api"}` or `{"filter": "4"}` for 4xx) lists fetch/XHR/resource requests with status, timing and error bodies; `browser_upload` (`{"selector": "input[type=file]", "path": "assets/logo.png"}`) attaches project files to a file input
  `browser_extract` (`{"what": "text|html|links|images|tables|forms|meta", "selector": "main"}`) pulls content out of the page; `browser_remove` (`{"selector": ".cookie-banner"}`) deletes elements; `browser_hover` (`{"ref": "e3"}`); `browser_select` (`{"selector": "select#country", "value": "France"}`); `browser_wait` (`{"text": "Welcome"}` or `{"ms": 2000}`)
  `browser_media` (`{"action": "play|pause|mute|unmute|seek|speed|fullscreen|info", "value": 30}`) controls the main video/audio; `browser_copy` (`{"text": "..."}` or `{"selector": "pre"}`) and `browser_paste` (`{"selector": "textarea"}`, pastes the clipboard) use the real Mac clipboard; `browser_inject` (`{"code": "...", "type": "js|css"}`) adds a script or stylesheet to the page
  The user's logins in this browser are saved between sessions; if a page needs a sign-in, ask the user to sign in in the pane, then continue.
  `browser_console` (all console output since load), `browser_eval` (`{"expression": "document.querySelectorAll('li').length"}`), `browser_screenshot` (attaches a PNG of the current URL so you can judge the visual design)
  After changing UI code, `browser_reload` or `browser_open` again and verify. Refs change after every snapshot or page load."##;

/// When a message talks about a browser or a website, remind the model (every time, also in
/// follow-ups that never resend the tool manual) that it has its own browser and how to drive it.
pub fn browser_reminder(prompt: &str) -> Option<String> {
    let tail: String = prompt.chars().rev().take(1500).collect::<String>().chars().rev().collect();
    let re = regex::Regex::new(
        r"(?i)\b(browser|website|web ?site|web ?page|webpage|site|url|link|tab|youtube|google|chrome|safari|navigate|browse|open [a-z0-9-]+\.[a-z]{2,}|[a-z0-9-]+\.(com|net|org|io|dev|app|ai|co)\b|https?://|localhost)",
    )
    .ok()?;
    if !re.is_match(&tail) {
        return None;
    }
    Some(format!(
        r#"(Reminder: you have your OWN built-in browser inside this app, which I can see. For anything on a website, drive it yourself with tool calls; do NOT write code, scripts, Playwright, Puppeteer or an app to do it, and do not tell me to do it.
Example, to search YouTube and play the first video:
<tool_call>
{{"tool": "browser_open", "args": {{"url": "https://www.youtube.com/results?search_query=beard+meets+food"}}}}
</tool_call>
then read the returned refs and `browser_click` the first video's ref, then `browser_snapshot` to confirm it plays.
Browser tools:
{BROWSER_TOOLS_DOC})"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_markdown_links() {
        assert_eq!(strip_link_markup("[https://www.youtube.com](https://www.youtube.com)"), "https://www.youtube.com");
        assert_eq!(strip_link_markup("<https://x.dev>"), "https://x.dev");
        assert_eq!(strip_link_markup("`localhost:3000`"), "localhost:3000");
    }

    #[test]
    fn browser_reminder_triggers() {
        assert!(browser_reminder("use your own built-in browser").is_some());
        assert!(browser_reminder("go to youtube and play a video").is_some());
        assert!(browser_reminder("check the website on localhost:3000").is_some());
        assert!(browser_reminder("rename the variable foo to bar").is_none());
    }

    #[test]
    fn test_target_js_and_render() {
        assert!(target_js(&json!({})).is_err());
        let t = target_js(&json!({ "ref": "e2" })).unwrap();
        assert_eq!(t, r#"{"ref":"e2"}"#);

        let snap = json!({
            "url": "http://localhost:3000/",
            "title": "App",
            "scroll": { "y": 0, "height": 2000, "viewport": 800 },
            "text": "Hello",
            "textTruncated": false,
            "elements": ["[e1] button \"Go\""]
        });
        let out = render_snapshot(&snap);
        assert!(out.contains("[e1] button \"Go\""));
        assert!(out.contains("URL: http://localhost:3000/"));

        let logs = json!([{ "level": "log", "text": "hi" }, { "level": "error", "text": "boom" }]);
        assert_eq!(render_logs(&logs, true), "[error] boom");
    }

    #[test]
    fn test_percent_encode() {
        assert_eq!(percent_encode_segment("my file.html"), "my%20file.html");
    }
}

/// Opens the running app and reads the page: returns the error text if the screen shows a failure
/// (5xx/4xx API errors, framework error overlays, blank page). Deterministic, no model involved.
pub async fn page_problems(state: &Arc<AppState>, url: &str) -> Option<String> {
    // Backends (API servers, databases) often come up seconds after the frontend dev server:
    // only report problems that are still there after several reloads.
    let mut last = None;
    for attempt in 0..5u64 {
        last = page_problems_once(state, url).await;
        if last.is_none() {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(2 + attempt * 2)).await;
    }
    last
}

async fn page_problems_once(state: &Arc<AppState>, url: &str) -> Option<String> {
    navigate(state, url).await.ok()?;
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let v = eval(
        state,
        r#"(() => {
  const t = (document.body ? document.body.innerText : '') || '';
  const overlay = document.querySelector('vite-error-overlay, nextjs-portal, #webpack-dev-server-client-overlay');
  const logs = (window.__gc && window.__gc.network) ? window.__gc.network('').filter(e => Number(e.status) >= 500 || e.status === 0 && e.error) : [];
  return JSON.stringify({ text: t.slice(0, 20000), overlay: !!overlay, failed: logs.map(e => `${e.status} ${e.method} ${e.url}`).slice(0, 10) });
})()"#,
    )
    .await
    .ok()?;
    let j: Value = serde_json::from_str(v.as_str()?).ok()?;
    let text = j["text"].as_str().unwrap_or("");
    let mut found: Vec<String> = Vec::new();
    if j["overlay"].as_bool() == Some(true) {
        found.push("A framework error overlay is covering the page".into());
    }
    if text.trim().len() < 20 {
        found.push("The page is blank (no visible text)".into());
    }
    let re = regex::Regex::new(r"(?i)(request failed[^\n]{0,60}|status (5\d\d|404)|internal server error|cannot (get|post) /[^\n]{0,60}|econnrefused[^\n]{0,60}|failed to fetch|unhandled runtime error|application error[^\n]{0,60}|something went wrong[^\n]{0,60})").ok()?;
    for m in re.find_iter(text).take(5) {
        found.push(format!("Page shows: \"{}\"", m.as_str().trim()));
    }
    for f in j["failed"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        found.push(format!("Request failed: {f}"));
    }
    found.dedup();
    (!found.is_empty()).then(|| found.join("\n"))
}
