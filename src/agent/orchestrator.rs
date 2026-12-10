use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use uuid::Uuid;

use crate::agent::context::{
    build_compacted_ledger, build_repo_map, estimate_active_thread_tokens,
    AUTO_COMPACT_TOKEN_THRESHOLD,
};
use crate::agent::harvester::{
    clean_candidate_path, find_missing_relative_imports, harvest_all_from_markdown,
    harvest_recent_downloads, vet_file_content, HarvestedArtifact,
};
use crate::agent::parse_tool_calls;
use crate::agent::runner::verify_project_end_to_end;
use crate::agent::tools::execute_tool;
use crate::state::{AppState, AttachmentRef, ThinkingLevel, UiEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlueprintFileEntry {
    pub path: String,
    #[serde(default)]
    pub purpose: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectBlueprint {
    #[serde(default = "default_proj_name")]
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub stack: String,
    /// "new_project" | "update_existing" | "direct_answer"
    #[serde(default = "default_blueprint_mode")]
    pub mode: String,
    #[serde(default)]
    pub files: Vec<BlueprintFileEntry>,
}

fn default_proj_name() -> String {
    "App".to_string()
}

fn default_blueprint_mode() -> String {
    "new_project".to_string()
}

pub fn slugify_project_name(raw: &str) -> String {
    let s: String = raw
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|seg| !seg.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join("-");
    if s.is_empty() {
        "geminicode-app".to_string()
    } else {
        s.chars().take(42).collect()
    }
}

fn sanitize_blueprint(mut bp: ProjectBlueprint) -> ProjectBlueprint {
    bp.files.retain(|f| clean_candidate_path(&f.path).is_some());
    for f in &mut bp.files {
        if let Some(clean) = clean_candidate_path(&f.path) {
            f.path = clean;
        }
    }
    if bp.slug.trim().is_empty() {
        bp.slug = slugify_project_name(&bp.name);
    } else {
        bp.slug = slugify_project_name(&bp.slug);
    }
    bp
}

/// Extracts a `ProjectBlueprint` from `<project_blueprint>`, a ```json fenced block, or raw JSON object.
pub fn parse_project_blueprint(markdown: &str) -> Option<ProjectBlueprint> {
    let xml_re = Regex::new(
        r"(?s)<project_blueprint>\s*(?:```(?:json)?\s*)?(\{.*?\})(?:\s*```)?\s*</project_blueprint>",
    )
    .expect("valid blueprint regex");
    if let Some(cap) = xml_re.captures(markdown) {
        if let Ok(bp) = serde_json::from_str::<ProjectBlueprint>(cap[1].trim()) {
            return Some(sanitize_blueprint(bp));
        }
    }

    let fence_re = Regex::new(r"(?s)```(?:json)?\s*(\{[\s\S]*?\})\s*```").unwrap();
    for cap in fence_re.captures_iter(markdown) {
        let candidate = cap[1].trim();
        if candidate.contains("\"files\"") {
            if let Ok(bp) = serde_json::from_str::<ProjectBlueprint>(candidate) {
                return Some(sanitize_blueprint(bp));
            }
        }
    }

    // Fallback: locate outer `{ ... "files" ... }` JSON object in plain text
    if markdown.contains("\"files\"") {
        if let (Some(start), Some(end)) = (markdown.find('{'), markdown.rfind('}')) {
            if end > start {
                if let Ok(bp) = serde_json::from_str::<ProjectBlueprint>(&markdown[start..=end]) {
                    return Some(sanitize_blueprint(bp));
                }
            }
        }
    }

    None
}

fn is_geminicode_self_workspace(dir: &Path) -> bool {
    let cargo_toml = dir.join("Cargo.toml");
    if let Ok(txt) = std::fs::read_to_string(cargo_toml) {
        txt.contains("name = \"geminicode\"")
    } else {
        false
    }
}

fn prompt_mentions_self_repo(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    lower.contains("geminicode")
        || lower.contains("src/server.rs")
        || lower.contains("src/browser/")
        || lower.contains("this repo")
        || lower.contains("current repo")
}

/// Checks if the current chat session needs automatic context compaction, and if so,
/// builds a lossless ledger and resets `gemini_url` so the next prompt starts a crisp Gemini thread
/// while keeping the SAME `chat_id` (zero chat spam!).
pub async fn maybe_compact_chat_context(
    state: &Arc<AppState>,
    chat_id: &str,
    workspace: &Path,
    force: bool,
) -> Result<Option<String>> {
    let Some(chat) = state.db.get_chat(chat_id)? else {
        return Ok(None);
    };
    let uncompacted = state
        .db
        .list_messages_after_rowid(chat_id, chat.compacted_up_to_rowid)?;
    let est_tokens = estimate_active_thread_tokens(&chat, &uncompacted);

    if !force && est_tokens < AUTO_COMPACT_TOKEN_THRESHOLD {
        return Ok(None);
    }
    if uncompacted.len() < 2 && !force {
        return Ok(None);
    }

    let all_msgs = state.db.list_messages(chat_id)?;
    let ledger = build_compacted_ledger(&chat, &all_msgs, workspace);
    let after_tokens = (ledger.len() + 3) / 4;
    state.db.save_chat_compaction(chat_id, &ledger)?;

    let preview: String = ledger.lines().take(6).collect::<Vec<_>>().join(" · ");
    state.emit(UiEvent::ContextCompacted {
        chat_id: chat_id.to_string(),
        before_tokens: est_tokens,
        after_tokens,
        summary_preview: preview,
    });

    Ok(Some(ledger))
}

fn build_architect_prompt(
    user_prompt: &str,
    workspace: &Path,
    is_fresh_app_workspace: bool,
    compacted_handoff: Option<&str>,
    registry: &str,
) -> String {
    let repo_map = if is_fresh_app_workspace {
        "(empty new project directory)".to_string()
    } else {
        build_repo_map(workspace, 3600)
    };
    let handoff_block = compacted_handoff
        .map(|h| format!("Project context so far:\n{h}\n\n"))
        .unwrap_or_default();

    format!(
        r#"{handoff}Let's design and build the following software step by step:

{user_prompt}

{quality}

Current project files in `{ws}`:
{repo_map}

{rules}
{registry}
First, reply with ONLY a JSON architecture plan inside a ```json code block (do not write the implementation files yet — I will ask you for each file one by one next):
```json
{{
  "name": "Project Name",
  "slug": "project-slug",
  "stack": "html-css-js | vite-react-ts | nextjs | rust | python-fastapi | node",
  "mode": "new_project",
  "files": [
    {{"path": "relative/path.ext", "purpose": "Clear responsibility and key exports/elements"}}
  ]
}}
```
Notes:
- Order `files` in dependency order (manifests/configs first, then styles/modules/components, then main entrypoints).
- Use the latest major of every tool (see the hard rules above). Tailwind CSS is v4: include `postcss.config.mjs` with `@tailwindcss/postcss` and `@import "tailwindcss";` in the global CSS; never a `tailwind.config` file or `@tailwind` directives.
- Next.js: if code imports `@/...`, `tsconfig.json` MUST define `"paths": {{"@/*": ["./src/*"]}}` (or `./*` without `src/`) and be in `files`. Never render `Date.now()`, `new Date()`, `Math.random()` or `window` values during server render (hydration mismatch): compute them in `useEffect`.
- Never hide or remove the framework's dev overlay / `nextjs-portal` to silence errors; fix the actual error.
- For a dependency upgrade request, list only the files that must change (usually the manifest plus any code needing migration).
- If the workspace ALREADY has project files above and the user asks to fix/improve/update it, set `"mode": "update_existing"` and update the existing files in-place — do NOT invent duplicate parallel component names.
- If this is a pure question needing zero file changes, set `"mode": "direct_answer"` and `"files": []`, then answer directly."#,
        handoff = handoff_block,
        quality = crate::agent::power_tools::QUALITY_BAR,
        ws = workspace.display(),
        repo_map = repo_map,
        user_prompt = user_prompt,
        rules = crate::agent::versions::LATEST_VERSIONS_RULE,
        registry = registry,
    )
}

async fn harvest_turn_artifacts(
    state: &Arc<AppState>,
    chat_id: &str,
    workspace: &Path,
    markdown: &str,
    expected_path: Option<&str>,
    turn_started: SystemTime,
    allow_shell: bool,
) -> Vec<HarvestedArtifact> {
    let mut collected = harvest_all_from_markdown(workspace, markdown, expected_path);

    // Also check if Chrome downloaded any .zip / .md / code files during this turn
    if let Ok(chrome) = state.browser.active_chrome(state).await {
        let dl_arts = harvest_recent_downloads(workspace, &chrome.download_dir(), turn_started);
        for a in dl_arts {
            if !collected.iter().any(|x| x.path == a.path) {
                collected.push(a);
            }
        }
    }

    // Also execute any explicit `<tool_call>` blocks Gemini emitted
    let tool_calls = parse_tool_calls(markdown);
    for (idx, call) in tool_calls.into_iter().enumerate() {
        if state.is_stopped() {
            break;
        }
        let preview = serde_json::to_string(&call.args).unwrap_or_default();
        state.emit(UiEvent::ToolExecutionStart {
            chat_id: chat_id.to_string(),
            step: idx + 1,
            tool_name: call.tool.clone(),
            args_preview: preview,
        });
        let out = execute_tool(workspace, &call, allow_shell).await;
        let meta_json = json!({
            "tool": out.tool,
            "success": out.success,
            "diff": out.diff,
            "step": idx + 1
        })
        .to_string();
        let _ = state
            .db
            .add_message(chat_id, "tool", &out.output, None, Some(&meta_json));
        state.emit(UiEvent::ToolExecutionResult {
            chat_id: chat_id.to_string(),
            step: idx + 1,
            tool_name: out.tool.clone(),
            success: out.success,
            output: out.output.clone(),
            diff: out.diff.clone(),
        });
        if (call.tool == "write_file" || call.tool == "edit_file" || call.tool == "search_replace")
            && out.success
        {
            if let Some(p) = call.args.get("path").and_then(|v| v.as_str()) {
                if let Some(clean) = clean_candidate_path(p) {
                    let sz = std::fs::metadata(workspace.join(&clean))
                        .map(|m| m.len() as usize)
                        .unwrap_or(0);
                    collected.push(HarvestedArtifact {
                        path: clean,
                        bytes: sz,
                        source_kind: "tool_call".into(),
                        diff: out.diff,
                    });
                }
            }
        }
    }

    for art in &collected {
        state.emit(UiEvent::ArtifactHarvested {
            chat_id: chat_id.to_string(),
            path: art.path.clone(),
            bytes: art.bytes,
            source_kind: art.source_kind.clone(),
            diff: art.diff.clone(),
        });
    }

    collected
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerIntent {
    Stop,
    Start,
    Restart,
}

/// Detects short "stop / start / restart the dev server" requests, which must be handled directly
/// instead of being turned into a build (a past build "stopped" the server by restarting it).
pub fn detect_server_intent(prompt: &str) -> Option<ServerIntent> {
    let l = prompt.trim().to_lowercase();
    if l.split_whitespace().count() > 14 {
        return None;
    }
    let target = Regex::new(r"\b(dev ?server|server|localhost|preview|the app|site|website|npm run dev|next dev|vite)\b").ok()?;
    if !target.is_match(&l) {
        return None;
    }
    let has = |pat: &str| Regex::new(pat).map(|r| r.is_match(&l)).unwrap_or(false);
    if has(r"\b(restart|reboot|relaunch|reload the server)\b") {
        Some(ServerIntent::Restart)
    } else if has(r"\b(stop|kill|shut ?down|shut it|terminate|close|end|turn off)\b") {
        Some(ServerIntent::Stop)
    } else if has(r"\b(start|run|launch|boot|serve|spin up|turn on)\b") && !has(r"\b(build|create|make|add|fix)\b") {
        Some(ServerIntent::Start)
    } else {
        None
    }
}

/// "fix it", "still broken", "it crashes" → re-run build + repair on the existing project instead of
/// re-planning it (a past "fix it" re-architected and rewrote a 1,000-line engine for a 1-line config bug).
pub fn is_fix_request(prompt: &str) -> bool {
    let l = prompt.trim().to_lowercase();
    let words = l.split_whitespace().count();
    if words == 0 || words > 16 {
        return false;
    }
    let has = |pat: &str| Regex::new(pat).map(|r| r.is_match(&l)).unwrap_or(false);
    let fixy = has(r"\b(fix|repair|debug|broken|crash(es|ing)?|errors?|bugs?|failing|fails|not working|doesn'?t work|does not work|won'?t (run|build|start|load)|blank|white screen|make it work|get it (to )?work(ing)?)\b");
    // "make it work" is a fix; "make a dashboard" is new work.
    let new_work = has(r"\b(add|create|change|redesign|implement|new|feature|update|upgrade|rename|remove|replace|make (a|an|me|the|new|some)\b|build (a|an|me|the|new))\b");
    let direct = has(r"\b(fix (it|this|that|everything|the (build|errors?|app|project|bugs?))|make it work|get it (to )?work(ing)?|(error|broken|crash|not working|doesn'?t work|blank|bug))");
    fixy && !new_work && (words <= 6 || direct)
}

/// Classifies whether a user message is a conversational question / status check directed at the Main Agent
/// (e.g., "how is progress", "what's done?", "explain X") vs a build/code-modification directive.
pub fn is_user_question_or_status(prompt: &str) -> bool {
    let lower = prompt.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    let build_verbs = [
        "build ", "create ", "make ", "generate ", "write ", "implement ", "add ", "fix ",
        "update ", "change ", "refactor ", "edit ", "delete ", "remove ", "install ", "deploy ",
        "convert ", "migrate ", "design ", "scaffold ", "setup ", "set up ",
    ];
    if build_verbs.iter().any(|v| lower.contains(v)) {
        return false;
    }
    let question_signals = [
        "how is progress", "how's progress", "status", "progress", "what's done", "whats done",
        "how much", "what did you", "what have you", "which files", "explain", "why did",
        "why is", "summarize", "tell me", "can you see", "are you", "did you",
    ];
    lower.ends_with('?')
        || question_signals.iter().any(|q| lower.contains(q))
        || lower.split_whitespace().count() <= 4
}

fn is_transient_gemini_error(markdown: &str) -> bool {
    let lower = markdown.trim().to_lowercase();
    lower.len() < 260
        && (lower.contains("having a hard time fulfilling your request")
            || lower.contains("encountered an error doing what you asked")
            || lower.contains("seem to be encountering an error")
            || lower.contains("something went wrong"))
}

fn is_boilerplate_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with(".json")
        || lower.ends_with(".css")
        || lower.ends_with(".scss")
        || lower.ends_with(".html")
        || lower.ends_with(".md")
        || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".env")
        || lower.ends_with(".gitignore")
}

/// Returns `(active_model_id, thinking_label)`.
/// - When `auto_escalate_model` is OFF (default): respects the user's exact selected model & thinking level!
/// - When `auto_escalate_model` is ON: routes simple/boilerplate steps to fast `4-hydrogen` (Low) and
///   complex architecture / repair steps to the highest unlocked model (High).
async fn resolve_step_model(state: &Arc<AppState>, needs_smart_model: bool) -> (String, String) {
    let auto_esc = state.config.read().await.auto_escalate_model;
    if auto_esc {
        if needs_smart_model {
            if let Some(best) = state.choose_highest_available_model().await {
                let mut cfg = state.config.write().await;
                cfg.active_model_id = best.id.clone();
                cfg.thinking_level = ThinkingLevel::High;
                return (best.id, "High".to_string());
            }
        } else {
            // Fast model for simple/boilerplate files
            let has_hydrogen = state
                .models
                .read()
                .await
                .iter()
                .any(|m| m.id == "4-hydrogen" && matches!(m.availability, crate::state::ModelAvailability::Available));
            if has_hydrogen {
                let mut cfg = state.config.write().await;
                cfg.active_model_id = "4-hydrogen".to_string();
                cfg.thinking_level = ThinkingLevel::Low;
                return ("4-hydrogen".to_string(), "Low".to_string());
            }
        }
    }
    let cfg = state.config.read().await;
    (cfg.active_model_id.clone(), cfg.thinking_level.label().to_string())
}

/// Saves and shows a plain assistant reply written by the app itself (no Gemini call).
fn post_app_reply(state: &Arc<AppState>, chat_id: &str, text: &str, model: &str, method: &str) -> Result<()> {
    let saved = state.db.add_message_full(chat_id, "assistant", text, Some(model), None, None, None)?;
    state.emit(UiEvent::AssistantMessageComplete {
        chat_id: chat_id.to_string(),
        message_id: Uuid::new_v4().to_string(),
        db_message_id: saved.id,
        content: text.to_string(),
        thinking_text: None,
        model_used: model.to_string(),
        thinking_used: ThinkingLevel::Low,
        elapsed_ms: 0,
        method: Some(method.to_string()),
    });
    Ok(())
}

/// `name -> version spec` for every dependency in package.json (empty if none).
fn manifest_versions(workspace: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(raw) = std::fs::read_to_string(workspace.join("package.json")) else { return out };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return out };
    for section in ["dependencies", "devDependencies"] {
        if let Some(obj) = v.get(section).and_then(|d| d.as_object()) {
            for (k, spec) in obj {
                if let Some(s) = spec.as_str() {
                    out.insert(k.clone(), s.to_string());
                }
            }
        }
    }
    out
}

/// Human-readable list of dependency changes between two manifest snapshots.
fn describe_dependency_changes(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    let clean = |s: &str| s.trim_start_matches(['^', '~', '=']).to_string();
    let mut lines = Vec::new();
    for (name, new) in after {
        match before.get(name) {
            Some(old) if clean(old) != clean(new) => {
                lines.push(format!("`{name}` {} → **{}**", clean(old), clean(new)))
            }
            None if !before.is_empty() => lines.push(format!("added `{name}` {}", clean(new))),
            _ => {}
        }
    }
    for name in before.keys() {
        if !after.contains_key(name) {
            lines.push(format!("removed `{name}`"));
        }
    }
    lines
}

/// Removes the JSON plan block from an architect reply, leaving any prose Gemini wrote around it.
fn strip_plan_json(markdown: &str) -> String {
    let re = Regex::new(r"(?s)```(?:json)?\s*\{.*?\}\s*```").expect("valid regex");
    let without = re.replace_all(markdown, "").trim().to_string();
    if without.starts_with('{') && without.ends_with('}') {
        String::new()
    } else {
        without
    }
}

async fn handle_server_intent(
    state: &Arc<AppState>,
    chat_id: &str,
    project_dir: &Path,
    intent: ServerIntent,
) -> Result<()> {
    let mut text = String::new();
    if matches!(intent, ServerIntent::Stop | ServerIntent::Restart) {
        let stopped = crate::agent::procs::stop_workspace_servers(state, project_dir).await;
        if intent == ServerIntent::Stop {
            text = if stopped.is_empty() {
                "No dev server was running for this project, so there was nothing to stop.".to_string()
            } else {
                format!("Stopped the dev server: {}. The port is free again.", stopped.join(", "))
            };
        }
    }
    if matches!(intent, ServerIntent::Start | ServerIntent::Restart) {
        let plan = crate::agent::runner::detect_workspace_plan(project_dir);
        match plan.serve_cmd_template {
            None => {
                text = "I couldn't find a dev server command for this project (no `dev`/`start` script or server entry point).".into();
            }
            Some(tpl) => {
                match crate::agent::runner::start_project_server(state, Some(chat_id), project_dir, &tpl, plan.default_port).await {
                    Ok(info) => {
                        let verb = if intent == ServerIntent::Restart { "Restarted" } else { "Started" };
                        text = format!("{verb} the dev server. It's running at [{u}]({u}).", u = info.url);
                    }
                    Err(e) => text = format!("The dev server didn't start:\n\n```\n{e:#}\n```"),
                }
            }
        }
    }
    post_app_reply(state, chat_id, &text, "app", "direct_reply")?;
    let servers = state.list_running_servers().await;
    crate::eventlog::record("server_intent", json!({ "chat_id": chat_id, "intent": format!("{intent:?}"), "reply": text, "running": servers.len() }));
    Ok(())
}

/// Runs the full Dual-Agent Hyper-Build Pipeline in a single persistent Gemini chat!
pub async fn run_hyper_build_turn(
    state: Arc<AppState>,
    chat_id: String,
    user_prompt: String,
    attachments: Vec<AttachmentRef>,
) -> Result<()> {
    state.clear_stop();

    let mut chat = state
        .db
        .get_chat(&chat_id)?
        .ok_or_else(|| anyhow::anyhow!("Chat session '{}' not found", chat_id))?;

    if state.config.read().await.active_account_id != chat.account_id {
        let _ = state.switch_account(&chat.account_id).await;
    }

    // 1. Respect user's selected model by default; only auto-escalate if Smart Route is explicitly enabled!
    let prompt_is_complex = user_prompt.len() > 140
        || user_prompt.to_lowercase().contains("fullstack")
        || user_prompt.to_lowercase().contains("database")
        || user_prompt.to_lowercase().contains("auth")
        || user_prompt.to_lowercase().contains("architecture");
    let (mut active_model, mut active_thinking_lbl) =
        resolve_step_model(&state, prompt_is_complex).await;
    let promoted_model = active_model.clone();

    let existing_msgs = state.db.list_messages(&chat_id)?;
    let is_first_user_turn = existing_msgs.iter().all(|m| m.role != "user");

    let attachments_json = if attachments.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&attachments)?)
    };
    let attachment_paths: Vec<String> = attachments
        .iter()
        .map(|a| a.path.clone())
        .filter(|p| Path::new(p).exists())
        .collect();

    state.db.add_message_full(
        &chat_id,
        "user",
        &user_prompt,
        None,
        None,
        attachments_json.as_deref(),
        None,
    )?;

    if is_first_user_turn {
        let short_title: String = user_prompt.chars().take(48).collect();
        let _ = state.db.update_chat_meta(&chat_id, Some(&short_title), None);
        state.emit(UiEvent::ChatsChanged);
    }

    // Determine initial workspace (check if user is still sitting on GeminiCode's own source dir)
    let cfg_snap = state.config.read().await.clone();
    let mut project_dir = PathBuf::from(&chat.workspace_dir);
    if !project_dir.exists() {
        project_dir = cfg_snap.workspace_dir.clone();
    }
    let might_need_dedicated_folder =
        is_geminicode_self_workspace(&project_dir) && !prompt_mentions_self_repo(&user_prompt);

    // Check if context compaction is needed before starting this build turn
    let compacted_opt =
        maybe_compact_chat_context(&state, &chat_id, &project_dir, false).await?;
    if compacted_opt.is_some() {
        chat = state
            .db
            .get_chat(&chat_id)?
            .ok_or_else(|| anyhow::anyhow!("Chat missing after compaction"))?;
    }
    let mut current_gemini_url = chat.gemini_url.clone();
    let handoff_seed = if current_gemini_url.is_none() {
        chat.compacted_summary.as_deref()
    } else {
        None
    };

    if let Some(intent) = detect_server_intent(&user_prompt) {
        return handle_server_intent(&state, &chat_id, &project_dir, intent).await;
    }
    let deps_before = manifest_versions(&project_dir);

    if is_fix_request(&user_prompt) && !build_repo_map(&project_dir, 500).starts_with('(') {
        let (model, _) = resolve_step_model(&state, true).await;
        return verify_repair_and_report(VerifyJob {
            state: state.clone(),
            chat_id: chat_id.clone(),
            project_dir: project_dir.clone(),
            written_files: Vec::new(),
            planned_files: Vec::new(),
            blueprint: None,
            deps_before,
            current_gemini_url,
            promoted_model: model,
            auto_approve: cfg_snap.auto_approve_commands,
            user_prompt: user_prompt.clone(),
        })
        .await;
    }

    // Direct Main-Agent Reply path: when the user asks a conversational question / status check
    // (e.g., "how is progress", "which files are done?"), answer directly to the user in the main chat view!
    if is_user_question_or_status(&user_prompt) {
        let live_map = build_repo_map(&project_dir, 3000);
        let direct_prompt = format!(
            "Current files saved in `{}`:\n{}\n\nThe user asks you directly:\n{}\n\nAnswer clearly and concisely directly to the user (do not emit JSON blueprints).",
            project_dir.display(),
            live_map,
            user_prompt
        );
        let sid = Uuid::new_v4().to_string();
        let res = state
            .browser
            .send_prompt_with_auto_heal(
                &state,
                &chat_id,
                &sid,
                current_gemini_url.as_deref(),
                &direct_prompt,
                &attachment_paths,
                "direct_reply",
            )
            .await?;

        if let Some(ref u) = res.gemini_url {
            if u.contains("gemini.google.com/") && u.contains("/app") {
                let _ = state.db.update_chat_meta(&chat_id, None, Some(u));
            }
        }
        let saved = state.db.add_message_full(
            &chat_id,
            "assistant",
            &res.markdown,
            Some(&res.model_used),
            None,
            None,
            res.thinking_text.as_deref(),
        )?;
        state.emit(UiEvent::AssistantMessageComplete {
            chat_id: chat_id.clone(),
            message_id: sid,
            db_message_id: saved.id,
            content: res.markdown,
            thinking_text: res.thinking_text,
            model_used: res.model_used,
            thinking_used: res.thinking_used,
            elapsed_ms: res.elapsed_ms,
            method: Some("direct_reply".into()),
        });
        return Ok(());
    }

    state.emit(UiEvent::BuildPhase {
        chat_id: chat_id.clone(),
        phase: "architect".into(),
        title: "Architecting Blueprint".into(),
        detail: format!("Planning architecture on {active_model} ({active_thinking_lbl} Thinking)..."),
        progress_pct: 8,
        model_used: format!("{active_model} · {active_thinking_lbl}"),
        workspace_dir: project_dir.display().to_string(),
        files_done: 0,
        files_total: 0,
    });

    // 2. Send Architect Blueprint Turn
    let registry = crate::agent::versions::registry_snapshot(&user_prompt, &project_dir).await;
    let memory_and_rules = crate::agent::ops::context_block(&state, &project_dir);
    let arch_prompt = build_architect_prompt(
        &format!("{memory_and_rules}{user_prompt}"),
        &project_dir,
        might_need_dedicated_folder,
        handoff_seed,
        &registry,
    );
    let arch_started = SystemTime::now();
    let arch_stream_id = Uuid::new_v4().to_string();

    let arch_res = state
        .browser
        .send_prompt_with_auto_heal(
            &state,
            &chat_id,
            &arch_stream_id,
            current_gemini_url.as_deref(),
            &arch_prompt,
            &attachment_paths,
            "hyper_architect",
        )
        .await?;

    if let Some(ref u) = arch_res.gemini_url {
        if u.contains("gemini.google.com/") && u.contains("/app") {
            current_gemini_url = Some(u.clone());
            let _ = state.db.update_chat_meta(&chat_id, None, Some(u));
        }
    }

    let saved_arch = state.db.add_message_full(
        &chat_id,
        "assistant",
        &arch_res.markdown,
        Some(&arch_res.model_used),
        None,
        None,
        arch_res.thinking_text.as_deref(),
    )?;

    state.emit(UiEvent::AssistantMessageComplete {
        chat_id: chat_id.clone(),
        message_id: arch_stream_id,
        db_message_id: saved_arch.id,
        content: arch_res.markdown.clone(),
        thinking_text: arch_res.thinking_text.clone(),
        model_used: arch_res.model_used.clone(),
        thinking_used: arch_res.thinking_used.clone(),
        elapsed_ms: arch_res.elapsed_ms,
        method: Some("hyper_architect".into()),
    });

    let blueprint = parse_project_blueprint(&arch_res.markdown);

    // If Architect determined this is a pure direct Q&A answer with zero files, finish right away!
    if let Some(ref bp) = blueprint {
        if bp.mode == "direct_answer" && bp.files.is_empty() {
            state.emit(UiEvent::BuildPhase {
                chat_id: chat_id.clone(),
                phase: "complete".into(),
                title: "Answered".into(),
                detail: "Direct response complete (no files required).".into(),
                progress_pct: 100,
                model_used: arch_res.model_used,
                workspace_dir: project_dir.display().to_string(),
                files_done: 0,
                files_total: 0,
            });
            return Ok(());
        }
    }

    // Create / bind dedicated project folder if building a brand-new project while sitting on GeminiCode's own repo!
    if might_need_dedicated_folder {
        let is_new = blueprint
            .as_ref()
            .map(|b| b.mode == "new_project" || !b.files.is_empty())
            .unwrap_or(true);
        if is_new {
            let slug = blueprint
                .as_ref()
                .map(|b| b.slug.clone())
                .unwrap_or_else(|| slugify_project_name(&user_prompt));
            let proj_name = blueprint
                .as_ref()
                .map(|b| b.name.clone())
                .unwrap_or_else(|| slug.clone());
            let dedicated = cfg_snap.projects_root_dir.join(&slug);
            std::fs::create_dir_all(&dedicated)?;
            project_dir = dedicated;

            let dir_str = project_dir.display().to_string();
            state.config.write().await.workspace_dir = project_dir.clone();
            let _ = state.db.update_chat_workspace(&chat_id, &dir_str);
            let _ = state.db.update_chat_meta(&chat_id, Some(&proj_name), None);
            let _ = state.db.upsert_project(
                &proj_name,
                &slug,
                &dir_str,
                Some(&chat_id),
                blueprint.as_ref().map(|b| b.stack.as_str()),
                None,
            );
        }
    } else {
        let folder_name = project_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project");
        let _ = state.db.upsert_project(
            folder_name,
            &slugify_project_name(folder_name),
            &project_dir.display().to_string(),
            Some(&chat_id),
            blueprint.as_ref().map(|b| b.stack.as_str()),
            None,
        );
    }

    // Harvest any files Gemini already wrote in Turn 1!
    let mut written_files: Vec<String> = Vec::new();
    let initial_harvested = harvest_turn_artifacts(
        &state,
        &chat_id,
        &project_dir,
        &arch_res.markdown,
        None,
        arch_started,
        cfg_snap.auto_approve_commands,
    )
    .await;
    for art in initial_harvested {
        let full = project_dir.join(&art.path);
        let ok = std::fs::read_to_string(&full)
            .ok()
            .and_then(|body| vet_file_content(&art.path, &body))
            .is_none();
        if ok && !written_files.contains(&art.path) {
            written_files.push(art.path);
        }
    }

    // 3. Sequential File-by-File Synthesis Loop ("One after one after one")
    let planned_files: Vec<BlueprintFileEntry> = blueprint
        .as_ref()
        .map(|b| b.files.clone())
        .unwrap_or_default();

    // A plan with no files and nothing harvested means there is nothing to build: answer instead of
    // re-running the verifier (which used to restart the dev server for "stop the server").
    if blueprint.is_some() && planned_files.is_empty() && written_files.is_empty() {
        let prose = strip_plan_json(&arch_res.markdown);
        let reply = if prose.is_empty() {
            "Nothing in the project needed to change for that request.".to_string()
        } else {
            prose
        };
        post_app_reply(&state, &chat_id, &reply, &arch_res.model_used, "direct_reply")?;
        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: "complete".into(),
            title: "Answered".into(),
            detail: "No file changes were needed.".into(),
            progress_pct: 100,
            model_used: arch_res.model_used.clone(),
            workspace_dir: project_dir.display().to_string(),
            files_done: 0,
            files_total: 0,
        });
        return Ok(());
    }
    let total_planned = planned_files.len().max(written_files.len());

    // Foundation first (in plan order), then route files, which the parallel wave writes all at once.
    // Apps with routes split by page; single-page apps (Vite, CRA) split by component instead.
    let has_routes = planned_files.iter().filter(|f| is_parallel_leaf(&f.path)).count() >= 4;
    let is_leaf = |p: &str| if has_routes { is_parallel_leaf(p) } else { is_component_leaf(p) };
    let leaf_count = planned_files.iter().filter(|f| is_leaf(&f.path) && !written_files.contains(&f.path)).count();
    let planned_files: Vec<BlueprintFileEntry> = if leaf_count >= 4 {
        let (leaves, base): (Vec<_>, Vec<_>) = planned_files.into_iter().partition(|f| is_leaf(&f.path));
        base.into_iter().chain(leaves).collect()
    } else {
        planned_files
    };
    let mut parallel_wave_ran = leaf_count < 4;

    for (idx, item) in planned_files.iter().enumerate() {
        if state.is_stopped() {
            return Err(anyhow::anyhow!("Build cancelled by user"));
        }
        if !parallel_wave_ran && is_leaf(&item.path) {
            parallel_wave_ran = true;
            let leaves: Vec<(usize, BlueprintFileEntry)> = planned_files
                .iter()
                .enumerate()
                .filter(|(_, f)| is_leaf(&f.path) && !written_files.contains(&f.path))
                .map(|(i, f)| (i + 1, f.clone()))
                .collect();
            let foundation: Vec<String> = planned_files
                .iter()
                .filter(|f| !is_leaf(&f.path) && written_files.contains(&f.path))
                .map(|f| f.path.clone())
                .collect();
            let all_paths: Vec<String> = planned_files.iter().map(|f| f.path.clone()).collect();
            let wave_written = run_parallel_wave(
                &state,
                &chat_id,
                &project_dir,
                leaves,
                &foundation,
                &all_paths,
                &arch_res.markdown,
                &user_prompt,
                cfg_snap.auto_approve_commands,
                written_files.len(),
                total_planned,
            )
            .await;
            for p in wave_written {
                if !written_files.contains(&p) {
                    written_files.push(p);
                }
            }
            if state.is_stopped() {
                return Err(anyhow::anyhow!("Build cancelled by user"));
            }
        }
        if written_files.contains(&item.path) {
            continue;
        }

        let (step_model, step_think) =
            resolve_step_model(&state, !is_boilerplate_file(&item.path)).await;
        active_model = step_model;
        active_thinking_lbl = step_think;

        let pct = 15 + (((idx + 1) * 55) / total_planned.max(1)) as u8;
        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: "synthesizing".into(),
            title: format!("Synthesizing File {}/{}", idx + 1, total_planned),
            detail: format!("{} — {}", item.path, item.purpose),
            progress_pct: pct.min(72),
            model_used: format!("{active_model} · {active_thinking_lbl}"),
            workspace_dir: project_dir.display().to_string(),
            files_done: written_files.len(),
            files_total: total_planned,
        });

        // Auto-compact if thread grew very large mid-build
        if let Some(ledger) =
            maybe_compact_chat_context(&state, &chat_id, &project_dir, false).await?
        {
            current_gemini_url = None;
            tracing::info!("Auto-compacted mid-build ({} bytes ledger)", ledger.len());
        }

        let mut file_attempts = 0usize;
        let mut last_reject_note = String::new();

        while file_attempts < 4 && !state.is_stopped() {
            file_attempts += 1;
            let live_map = build_repo_map(&project_dir, 3400);
            let retry_prefix = if last_reject_note.is_empty() {
                String::new()
            } else {
                format!(
                    "IMPORTANT FIX: Your previous output for `{}` was rejected because: {}. Output the COMPLETE un-abbreviated file now.\n\n",
                    item.path, last_reject_note
                )
            };

            let lower_path = item.path.to_lowercase();
            let is_manifest = ["package.json", "cargo.toml", "pyproject.toml", "requirements.txt", "go.mod", "gemfile", "composer.json", "dockerfile", "bun.lock"]
                .iter()
                .any(|m| lower_path.ends_with(m));
            let version_note = if is_manifest {
                format!("{}\n{}\n", crate::agent::versions::LATEST_VERSIONS_RULE, registry)
            } else {
                "Use the latest API of every library (newest major version), never deprecated patterns.\n".to_string()
            };
            let file_prompt = format!(
                r#"{retry_prefix}Now write the complete, production-ready code for file {cur} of {tot}: `{path}`
Purpose: {purpose}
{version_note}
Files already saved in the project folder:
{live_map}

Put the entire contents of `{path}` inside ONE single fenced code block (` ``` `) with `### {path}` right above it. Do not omit any lines, do not leave placeholders or `// ... rest of code` comments, and ensure all imports, DOM IDs, and function names match the files listed above."#,
                retry_prefix = retry_prefix,
                cur = idx + 1,
                tot = total_planned,
                path = item.path,
                purpose = item.purpose,
                live_map = live_map,
                version_note = version_note,
            );

            let turn_started = SystemTime::now();
            // Prefix with `subagent_` so UI routes live streaming telemetry to the Mission Control card
            // instead of flooding the user-facing chat thread with raw multi-thousand-line code dumps.
            let stream_id = format!("subagent_{}", Uuid::new_v4());
            // One failed request (interrupted reply, network blip) must not kill a 60-file build:
            // retry the file, and only give up if the user pressed Stop.
            let res = match state
                .browser
                .send_prompt_with_auto_heal(
                    &state,
                    &chat_id,
                    &stream_id,
                    current_gemini_url.as_deref(),
                    &file_prompt,
                    &[],
                    "hyper_file",
                )
                .await
            {
                Ok(r) => r,
                Err(e) if !state.is_stopped() && file_attempts < 4 => {
                    crate::eventlog::record("file_retry", json!({ "chat_id": chat_id, "path": item.path, "attempt": file_attempts, "error": format!("{e:#}") }));
                    last_reject_note = format!("the previous request failed ({e}); write the file again from scratch");
                    tokio::time::sleep(std::time::Duration::from_secs(3 * file_attempts as u64)).await;
                    continue;
                }
                Err(e) => return Err(e),
            };

            if let Some(ref u) = res.gemini_url {
                if u.contains("gemini.google.com/") && u.contains("/app") {
                    current_gemini_url = Some(u.clone());
                    let _ = state.db.update_chat_meta(&chat_id, None, Some(u));
                }
            }

            if is_transient_gemini_error(&res.markdown) {
                last_reject_note = "Gemini returned a transient error; retrying cleanly".into();
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                continue;
            }

            let harvested = harvest_turn_artifacts(
                &state,
                &chat_id,
                &project_dir,
                &res.markdown,
                Some(&item.path),
                turn_started,
                cfg_snap.auto_approve_commands,
            )
            .await;

            let target_file = project_dir.join(&item.path);
            if target_file.is_file() {
                let content = std::fs::read_to_string(&target_file).unwrap_or_default();
                if let Some(reason) = vet_file_content(&item.path, &content) {
                    last_reject_note = reason;
                    continue;
                }
                let lines_count = content.lines().count();
                let summary_text = format!(
                    "Saved `{}` ({} lines, {} bytes) via {} in {:.1}s",
                    item.path,
                    lines_count,
                    content.len(),
                    res.model_used,
                    res.elapsed_ms as f64 / 1000.0
                );
                let diff_preview = harvested
                    .iter()
                    .find(|h| h.path == item.path)
                    .and_then(|h| h.diff.clone());
                let meta_json = json!({
                    "tool": format!("subagent: {}", item.path),
                    "success": true,
                    "diff": diff_preview,
                    "step": idx + 1
                })
                .to_string();
                let _ = state.db.add_message(
                    &chat_id,
                    "tool",
                    &summary_text,
                    Some(&res.model_used),
                    Some(&meta_json),
                );
                state.emit(UiEvent::ToolExecutionResult {
                    chat_id: chat_id.clone(),
                    step: idx + 1,
                    tool_name: format!("subagent: {}", item.path),
                    success: true,
                    output: summary_text,
                    diff: diff_preview,
                });
                for h in harvested {
                    if !written_files.contains(&h.path) {
                        written_files.push(h.path);
                    }
                }
                if !written_files.contains(&item.path) {
                    written_files.push(item.path.clone());
                }
                break;
            } else {
                last_reject_note = "no code block or <file> tag was found in your response".into();
            }
        }
    }

    // 4. Cross-File Missing-Import Audit (catches any imported module forgotten by the blueprint!)
    let missing_imports = find_missing_relative_imports(&project_dir);
    for missing_path in missing_imports.into_iter().take(5) {
        if state.is_stopped() {
            break;
        }
        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: "auditing".into(),
            title: "Resolving Missing Import".into(),
            detail: format!("Synthesizing referenced module `{missing_path}`..."),
            progress_pct: 76,
            model_used: promoted_model.clone(),
            workspace_dir: project_dir.display().to_string(),
            files_done: written_files.len(),
            files_total: written_files.len() + 1,
        });

        let live_map = build_repo_map(&project_dir, 3200);
        let audit_prompt = format!(
            r#"One of the project files imports `{missing_path}`, which hasn't been written yet.
Files currently in the project:
{live_map}

Please write the complete implementation of `{missing_path}` inside a single fenced code block with `### {missing_path}` right above it."#
        );
        let t_start = SystemTime::now();
        let sid = Uuid::new_v4().to_string();
        if let Ok(res) = state
            .browser
            .send_prompt_with_auto_heal(
                &state,
                &chat_id,
                &sid,
                current_gemini_url.as_deref(),
                &audit_prompt,
                &[],
                "hyper_audit",
            )
            .await
        {
            let _ = sid;
            let audit_note = format!("Wrote missing module `{missing_path}` via {} in {:.1}s", res.model_used, res.elapsed_ms as f64 / 1000.0);
            let audit_meta = json!({ "tool": format!("subagent: {missing_path}"), "success": true }).to_string();
            let _ = state.db.add_message(&chat_id, "tool", &audit_note, Some(&res.model_used), Some(&audit_meta));
            state.emit(UiEvent::ToolExecutionResult {
                chat_id: chat_id.clone(),
                step: 0,
                tool_name: format!("subagent: {missing_path}"),
                success: true,
                output: audit_note,
                diff: None,
            });
            let arts = harvest_turn_artifacts(
                &state,
                &chat_id,
                &project_dir,
                &res.markdown,
                Some(&missing_path),
                t_start,
                cfg_snap.auto_approve_commands,
            )
            .await;
            for a in arts {
                if !written_files.contains(&a.path) {
                    written_files.push(a.path);
                }
            }
        }
    }

    // If zero files exist in project_dir (e.g. conversational turn), skip build runner
    if written_files.is_empty() && build_repo_map(&project_dir, 500).starts_with('(') {
        return Ok(());
    }

    verify_repair_and_report(VerifyJob {
        state: state.clone(),
        chat_id: chat_id.clone(),
        project_dir: project_dir.clone(),
        written_files,
        planned_files,
        blueprint,
        deps_before,
        current_gemini_url,
        promoted_model,
        auto_approve: cfg_snap.auto_approve_commands,
        user_prompt: user_prompt.clone(),
    })
    .await
}


/// Hard ceiling so a hopeless build can't burn the Gemini quota forever; the user can say "fix it" to continue.
const MAX_FIX_ROUNDS: usize = 25;
/// Full tool-using debugging passes per build, after one-shot fixes stop converging.
const MAX_AGENT_REPAIRS: usize = 4;

/// Rough size of a failure: failing tests if the runner reports them, else error lines.
/// Failing-test count when a test runner reported one. Build errors are not comparable across
/// rounds (fixing one package reveals the next package's errors), so they return None.
pub fn error_count(diag: &str) -> Option<usize> {
    regex::Regex::new(r"Tests?\s+(\d+)\s+failed").ok()?.captures(diag)?[1].parse().ok()
}
/// Screenshot-driven fix rounds per turn (visual judgement is fuzzier than compiler errors).
const MAX_VISUAL_ROUNDS: usize = 3;

/// The lines of a build/runtime log that actually describe the failure, most useful first.
/// (A Vite deprecation *warning* used to be shown instead of the real `TypeError` below it.)
pub fn key_error_lines(diag: &str, max: usize) -> String {
    let strong = Regex::new(r"(?i)(\berror\b|error\[|TS\d{4}|✗|failed|cannot find|not found|is not a function|undefined is not|unexpected token|panicked|exception|traceback|ERR!|ERESOLVE|module not found|does not exist|has no exported|uncaught|VISUAL)").expect("valid regex");
    let noise = Regex::new(r"(?i)^\s*(at |warning|\(!\)|set `|npm warn|\s*$)").expect("valid regex");
    let mut picked: Vec<&str> = diag
        .lines()
        .filter(|l| strong.is_match(l) && !noise.is_match(l))
        .take(max)
        .collect();
    if picked.is_empty() {
        picked = diag.lines().filter(|l| !l.trim().is_empty()).take(max).collect();
    }
    picked.join("\n")
}

/// A stable fingerprint of a failure, used to notice "same error again".
fn error_signature(diag: &str) -> String {
    let digits = Regex::new(r"\d+").expect("valid regex");
    let key = key_error_lines(diag, 3);
    digits.replace_all(&key, "#").chars().take(300).collect()
}

/// `name version` of every direct dependency as actually installed in node_modules.
fn installed_versions(workspace: &Path) -> String {
    manifest_versions(workspace)
        .keys()
        .filter_map(|name| {
            let pj = workspace.join("node_modules").join(name).join("package.json");
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(pj).ok()?).ok()?;
            Some(format!("{name} {}", v.get("version")?.as_str()?))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Everything the verify → repair → report stage needs from a build turn.
struct VerifyJob {
    state: Arc<AppState>,
    chat_id: String,
    project_dir: PathBuf,
    written_files: Vec<String>,
    planned_files: Vec<BlueprintFileEntry>,
    blueprint: Option<ProjectBlueprint>,
    deps_before: std::collections::BTreeMap<String, String>,
    current_gemini_url: Option<String>,
    promoted_model: String,
    auto_approve: bool,
    user_prompt: String,
}

/// Builds, runs and probes the project, then keeps repairing until it works (or the user stops it),
/// and finally writes the plain-language summary.
async fn verify_repair_and_report(job: VerifyJob) -> Result<()> {
    let VerifyJob {
        state,
        chat_id,
        project_dir,
        mut written_files,
        planned_files,
        blueprint,
        deps_before,
        mut current_gemini_url,
        promoted_model,
        auto_approve,
        user_prompt,
    } = job;
    // 4b. Latest-version enforcement: whatever versions the model wrote, move npm deps to the newest release.
    let manifest_touched = written_files.iter().any(|f| f == "package.json" || f.ends_with("/package.json"));
    if manifest_touched {
        let bumped = crate::agent::versions::pin_package_json_to_latest(&project_dir).await;
        if !bumped.is_empty() {
            let note = format!(
                "Moved {} package(s) to their latest release: {}",
                bumped.len(),
                bumped.iter().map(|(n, o, v)| format!("{n} {o} → {v}")).collect::<Vec<_>>().join(", ")
            );
            let meta = json!({ "tool": "latest_versions", "success": true }).to_string();
            let _ = state.db.add_message(&chat_id, "tool", &note, None, Some(&meta));
            state.emit(UiEvent::ToolExecutionResult {
                chat_id: chat_id.clone(),
                step: 0,
                tool_name: "latest_versions".into(),
                success: true,
                output: note,
                diff: None,
            });
        }
    }

    // 5. Kernel / Compiler / DevServer / Headless Browser Verification + Self-Healing Loop (up to 3 repair rounds)
    let mut final_outcome = None;
    let mut repaired_files: Vec<String> = Vec::new();
    let mut fix_rounds = 0usize;
    let mut visual_rounds = 0usize;
    let mut best_errors = usize::MAX;
    let mut best_checkpoint: Option<String> = None;
    let mut agent_repairs = 0usize;
    let mut last_signature = String::new();
    let mut repeats = 0usize;
    let mut round = 0usize;
    loop {
        if state.is_stopped() {
            break;
        }
        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: "verifying".into(),
            title: if round == 0 { "Building & running it".into() } else { format!("Re-checking after fix #{round}") },
            detail: format!("Installing, compiling, launching and probing `{}`...", project_dir.display()),
            progress_pct: (82 + round.min(14)) as u8,
            model_used: promoted_model.clone(),
            workspace_dir: project_dir.display().to_string(),
            files_done: written_files.len(),
            files_total: written_files.len(),
        });

        let mut outcome = verify_project_end_to_end(&state, &chat_id, &project_dir).await?;
        let mut visual_shot: Option<PathBuf> = None;

        // Look at the result: web screenshot from the probe, or launch + capture a desktop GUI app.
        // Always (no round limit): a page that shows an API error or crash overlay is not passing,
        // whatever a screenshot judge says.
        if outcome.passed && !state.is_stopped() {
            if let Some(url) = outcome.preview_url.clone() {
                if let Some(problems) = crate::browser::devpane::page_problems(&state, &url).await {
                    outcome.passed = false;
                    outcome.summary = "It runs, but the page shows errors".into();
                    outcome.diagnostics = format!(
                        "[LIVE PAGE CHECK at {url}]\n{problems}\n\nIf the page talks to an API/backend, make sure it actually starts with the dev command and its routes answer (check its terminal output with server_logs / run_command), and that the frontend proxy points at the right port."
                    );
                }
            }
        }
        if outcome.passed && visual_rounds < MAX_VISUAL_ROUNDS && !state.is_stopped() {
            let desktop_cmd = crate::agent::visual::desktop_launch_command(&project_dir);
            let mut shot = outcome
                .preview_image_url
                .as_deref()
                .and_then(|u| crate::agent::visual::screenshot_path_from_url(&state, u));
            let mut what = "web app (headless browser screenshot)";
            if shot.is_none() {
                if let Some(cmd) = desktop_cmd {
                    state.emit(UiEvent::BuildPhase {
                        chat_id: chat_id.clone(),
                        phase: "verifying".into(),
                        title: "Launching the app to look at it".into(),
                        detail: format!("`{cmd}` → screenshot"),
                        progress_pct: 95,
                        model_used: promoted_model.clone(),
                        workspace_dir: project_dir.display().to_string(),
                        files_done: written_files.len(),
                        files_total: written_files.len(),
                    });
                    if let Some((p, log)) = crate::agent::visual::capture_desktop_app(&state, &project_dir, &cmd).await {
                        if p.as_os_str().is_empty() {
                            outcome.passed = false;
                            outcome.summary = "The app crashed on launch".into();
                            outcome.diagnostics = format!("[DESKTOP APP LAUNCH: `{cmd}`]\n{log}");
                        } else {
                            shot = Some(p);
                            what = "desktop app (screen capture while it runs)";
                        }
                    }
                }
            }
            if let (true, Some(p)) = (outcome.passed, shot) {
                state.emit(UiEvent::BuildPhase {
                    chat_id: chat_id.clone(),
                    phase: "verifying".into(),
                    title: "Looking at the result".into(),
                    detail: "Comparing a screenshot of the running app with your request...".into(),
                    progress_pct: 96,
                    model_used: promoted_model.clone(),
                    workspace_dir: project_dir.display().to_string(),
                    files_done: written_files.len(),
                    files_total: written_files.len(),
                });
                if let Some(problems) = crate::agent::visual::judge_screenshot(
                    &state, &chat_id, current_gemini_url.as_deref(), &user_prompt, &p, what,
                ).await {
                    if !problems.is_empty() {
                        visual_rounds += 1;
                        outcome.passed = false;
                        outcome.summary = "It runs, but the screenshot shows problems".into();
                        outcome.diagnostics = format!(
                            "[VISUAL CHECK — screenshot of the running app is attached]\n{}",
                            problems.iter().map(|x| format!("- {x}")).collect::<Vec<_>>().join("\n")
                        );
                        visual_shot = Some(p);
                    }
                }
            }
        }

        let meta_json = json!({
            "tool": "kernel_runtime_verifier",
            "success": outcome.passed,
            "preview_url": outcome.preview_url
        })
        .to_string();
        let tool_summary = if outcome.passed {
            format!("✓ {}", outcome.summary)
        } else {
            format!("✗ {}\n\n{}", outcome.summary, outcome.diagnostics)
        };
        let _ = state.db.add_message(&chat_id, "tool", &tool_summary, None, Some(&meta_json));
        state.emit(UiEvent::ToolExecutionResult {
            chat_id: chat_id.clone(),
            step: round + 1,
            tool_name: "kernel_runtime_verifier".into(),
            success: outcome.passed,
            output: tool_summary,
            diff: None,
        });

        if outcome.passed || round >= MAX_FIX_ROUNDS {
            final_outcome = Some(outcome);
            break;
        }

        // Compile/type errors: check the whole project, then fix every broken file in parallel
        // (shared files first). Only problems this can't reach go to the single-thread repair below.
        if visual_shot.is_none() {
            let sweep = crate::agent::repair::parallel_repair_sweep(
                &state,
                &chat_id,
                &project_dir,
                &outcome.diagnostics,
                &installed_versions(&project_dir),
            )
            .await;
            if state.is_stopped() {
                break;
            }
            if !sweep.fixed_files.is_empty() {
                let note = format!(
                    "Parallel repair: {} → {} errors after {} wave(s); fixed {} file(s): {}",
                    sweep.errors_before,
                    sweep.errors_after,
                    sweep.waves,
                    sweep.fixed_files.len(),
                    sweep.fixed_files.iter().take(12).map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
                );
                let meta = json!({ "tool": "parallel_repair", "success": sweep.errors_after == 0 }).to_string();
                let _ = state.db.add_message(&chat_id, "tool", &note, None, Some(&meta));
                state.emit(UiEvent::ToolExecutionResult {
                    chat_id: chat_id.clone(),
                    step: round + 1,
                    tool_name: "parallel_repair".into(),
                    success: sweep.errors_after == 0,
                    output: note,
                    diff: None,
                });
                for f in sweep.fixed_files {
                    if !repaired_files.contains(&f) {
                        repaired_files.push(f);
                    }
                }
                fix_rounds += 1;
                round += 1;
                if sweep.errors_after == 0 || sweep.errors_after < sweep.errors_before {
                    continue;
                }
            }
        }

        // Same error again? Then the last fix didn't work: demand a different approach.
        let signature = error_signature(&outcome.diagnostics);
        if signature == last_signature {
            repeats += 1;
        } else {
            repeats = 0;
            last_signature = signature;
        }
        let strategy = if repeats >= 1 {
            format!(
                "\nIMPORTANT: this same error has now appeared {} times in a row, so the previous fix did NOT work. Do not repeat it. Re-read the exact error text, consider that the installed version's API differs from what you remember, and take a DIFFERENT approach (rewrite the offending code/config another way, or drop the option that triggers it).\n",
                repeats + 1
            )
        } else {
            String::new()
        };

        // Keep the best state seen so far; undo a repair round that made things worse.
        let errs_now = error_count(&outcome.diagnostics).unwrap_or(usize::MAX);
        if errs_now == usize::MAX {
            // a build/runtime failure: nothing comparable to roll back against
        } else if errs_now < best_errors {
            best_errors = errs_now;
            let pd = project_dir.clone();
            best_checkpoint = tokio::task::spawn_blocking(move || crate::agent::checkpoints::create(&pd, "Best state so far")).await.ok().and_then(|r| r.ok());
        } else if errs_now > best_errors.saturating_add(2) {
            if let Some(cp) = best_checkpoint.clone() {
                let pd = project_dir.clone();
                let _ = tokio::task::spawn_blocking(move || crate::agent::checkpoints::restore(&pd, &cp)).await;
                let note = format!("Fix #{round_n} made things worse ({errs_now} problems vs {best_errors}); rolled back to the best state.", round_n = round);
                let _ = state.db.add_message(&chat_id, "tool", &note, None, Some(&json!({"tool": "rollback", "success": true}).to_string()));
                state.emit(UiEvent::ToolExecutionResult { chat_id: chat_id.clone(), step: round + 1, tool_name: "rollback".into(), success: true, output: note, diff: None });
                round += 1;
                fix_rounds += 1;
                continue;
            }
        }

        // One-shot whole-file fixes stopped converging: hand the problem to a real agent with tools
        // (read, exact edits, run the failing command again) — the way a senior engineer debugs.
        if (repeats >= 1 || round >= 2) && agent_repairs < MAX_AGENT_REPAIRS && !state.is_stopped() {
            agent_repairs += 1;
            state.emit(UiEvent::BuildPhase {
                chat_id: chat_id.clone(),
                phase: "repairing".into(),
                title: format!("Debugging with tools (pass {agent_repairs})"),
                detail: outcome.summary.clone(),
                progress_pct: 92,
                model_used: promoted_model.clone(),
                workspace_dir: project_dir.display().to_string(),
                files_done: written_files.len(),
                files_total: written_files.len(),
            });
            let diag: String = outcome.diagnostics.chars().take(12000).collect();
            let agent_prompt = format!(
                "{preamble}The project in `{ws}` fails its check: {summary}\n\nOutput:\n```\n{diag}\n```\n\nDebug this like a senior engineer, using your tools:\n1. Read the failing tests and the code they exercise (read_file, grep_search) before changing anything.\n2. Make small exact edits (edit_file / apply_patch). Never rewrite whole files to fix one error, never change import paths to absolute /node_modules paths, never delete features or tests to make errors go away. Tests are the specification.\n3. After each fix, re-run the failing command with run_command and read the new output.\n4. Repeat until the command passes, then run the full check once more and call attempt_completion with what you verified.",
                preamble = crate::agent::build_agent_preamble(&state, &project_dir),
                ws = project_dir.display(),
                summary = outcome.summary,
            );
            let sid = format!("subagent_{}", Uuid::new_v4());
            match state.browser.send_prompt_with_auto_heal(&state, &chat_id, &sid, current_gemini_url.as_deref(), &agent_prompt, &[], "send").await {
                Ok(first) => {
                    if let Some(ref u) = first.gemini_url {
                        if u.contains("gemini.google.com/") && u.contains("/app") {
                            current_gemini_url = Some(u.clone());
                        }
                    }
                    if let Err(e) = crate::agent::persist_and_continue_react(state.clone(), &chat_id, sid, first, current_gemini_url.clone()).await {
                        if state.is_stopped() {
                            return Err(e);
                        }
                        tracing::warn!("agent repair pass ended with error: {e:#}");
                    }
                }
                Err(e) if state.is_stopped() => return Err(e),
                Err(e) => tracing::warn!("agent repair could not start: {e:#}"),
            }
            round += 1;
            fix_rounds += 1;
            continue;
        }

        let (rep_model, rep_think) = resolve_step_model(&state, true).await;
        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: "repairing".into(),
            title: format!("Fixing problem #{}", round + 1),
            detail: outcome.summary.clone(),
            progress_pct: 88,
            model_used: format!("{rep_model} · {rep_think}"),
            workspace_dir: project_dir.display().to_string(),
            files_done: written_files.len(),
            files_total: written_files.len(),
        });

        let live_map = build_repo_map(&project_dir, 3000);
        let excerpt_block = outcome
            .offending_file_excerpt
            .as_deref()
            .map(|e| format!("\n{e}\n"))
            .unwrap_or_default();
        let installed = installed_versions(&project_dir);
        let installed_block = if installed.is_empty() {
            String::new()
        } else {
            format!("\nInstalled versions right now (write code for THESE versions' current APIs): {installed}\n")
        };
        let key_lines = key_error_lines(&outcome.diagnostics, 30);
        let full_diag: String = outcome.diagnostics.chars().take(9000).collect();

        let repair_prompt = format!(
            r#"I ran the project locally in `{ws}` (check #{r}) and it is not working yet.

Most relevant error lines:
{key_lines}

Full output:
{full_diag}
{excerpt}{installed_block}{strategy}
Files currently in the project:
{live_map}

Fix the ROOT CAUSE (never hide, suppress or remove error overlays/portals/console output to make the error disappear) and provide the complete updated file(s). Keep every dependency on its latest version. Tests are the specification: never rename, remove or change the signature of a function, export or route that a test file uses; fix the implementation so the tests pass (change a test only if it contradicts the user's request). Place `### relative/path.ext` right above each fenced code block so I can save and re-test immediately."#,
            r = round + 1,
            ws = project_dir.display(),
            excerpt = excerpt_block,
        );

        let t_start = SystemTime::now();
        let sid = format!("subagent_{}", Uuid::new_v4());
        let attach: Vec<String> = visual_shot.iter().map(|p| p.display().to_string()).collect();
        let fix_res = state
            .browser
            .send_prompt_with_auto_heal(
                &state,
                &chat_id,
                &sid,
                current_gemini_url.as_deref(),
                &repair_prompt,
                &attach,
                "hyper_repair",
            )
            .await;
        let fix_res = match fix_res {
            Ok(r) => r,
            Err(e) if !state.is_stopped() => {
                crate::eventlog::record("repair_retry", json!({ "chat_id": chat_id, "round": round + 1, "error": format!("{e:#}") }));
                tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                round += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Some(ref u) = fix_res.gemini_url {
            if u.contains("gemini.google.com/") && u.contains("/app") {
                current_gemini_url = Some(u.clone());
                let _ = state.db.update_chat_meta(&chat_id, None, Some(u));
            }
        }

        let fixed_arts = harvest_turn_artifacts(
            &state,
            &chat_id,
            &project_dir,
            &fix_res.markdown,
            None,
            t_start,
            auto_approve,
        )
        .await;
        let fixed_names: Vec<String> = fixed_arts.iter().map(|a| a.path.clone()).collect();
        let repair_note = if fixed_names.is_empty() {
            format!("Fix #{} changed no files", round + 1)
        } else {
            format!(
                "Fix #{}: patched {} via {} in {:.1}s",
                round + 1,
                fixed_names.join(", "),
                fix_res.model_used,
                fix_res.elapsed_ms as f64 / 1000.0
            )
        };
        let meta_json = json!({
            "tool": format!("repair #{}", round + 1),
            "success": !fixed_names.is_empty(),
            "step": round + 1
        })
        .to_string();
        let _ = state.db.add_message(&chat_id, "tool", &repair_note, Some(&fix_res.model_used), Some(&meta_json));
        state.emit(UiEvent::ToolExecutionResult {
            chat_id: chat_id.clone(),
            step: round + 1,
            tool_name: format!("repair #{}", round + 1),
            success: !fixed_names.is_empty(),
            output: repair_note,
            diff: None,
        });
        // A changed package.json may have brought old versions back: re-pin to latest.
        if fixed_names.iter().any(|f| f.ends_with("package.json")) {
            let _ = crate::agent::versions::pin_package_json_to_latest(&project_dir).await;
        }
        for a in fixed_arts {
            if !repaired_files.contains(&a.path) {
                repaired_files.push(a.path.clone());
            }
            if !written_files.contains(&a.path) {
                written_files.push(a.path);
            }
        }
        fix_rounds += 1;
        round += 1;
    }

    // 6. Emit Final Completion Card with Localhost URL & Workspace Summary
    if let Some(outcome) = final_outcome {
        let status_badge = if outcome.passed { "Done" } else { "Needs attention" };
        let is_new_project = blueprint.as_ref().map(|b| b.mode == "new_project").unwrap_or(false);
        let mut msg = String::new();

        // Headline: what happened, in one sentence.
        let project_name = blueprint.as_ref().map(|b| b.name.clone()).unwrap_or_default();
        if is_new_project {
            msg.push_str(&format!(
                "**Built {}.**",
                if project_name.is_empty() { "your project".to_string() } else { project_name.clone() }
            ));
        } else {
            msg.push_str("**Done.**");
        }
        match (&outcome.preview_url, outcome.passed) {
            (Some(u), true) => msg.push_str(&format!(" It builds cleanly and is running at [{u}]({u}).")),
            (None, true) => msg.push_str(" It builds and runs cleanly."),
            (_, false) => {}
        }

        // Dependency versions that changed (the thing users most often ask about).
        let dep_changes = describe_dependency_changes(&deps_before, &manifest_versions(&project_dir));
        if !dep_changes.is_empty() && !is_new_project {
            msg.push_str("\n\n**Versions changed**\n");
            for l in dep_changes.iter().take(20) {
                msg.push_str(&format!("- {l}\n"));
            }
        }

        // What changed, using the plan's own description of each file. Small edits are listed in full;
        // big builds get a short count so the reply stays readable.
        let purposes: std::collections::HashMap<String, String> = planned_files
            .iter()
            .map(|f| (f.path.clone(), f.purpose.clone()))
            .collect();
        if !is_new_project && written_files.len() <= 6 {
            let mut lines = Vec::new();
            for f in &written_files {
                if f == "package.json" && !dep_changes.is_empty() {
                    continue;
                }
                match purposes.get(f) {
                    Some(p) if !p.trim().is_empty() => lines.push(format!("- `{f}`: {}", p.trim().trim_end_matches('.'))),
                    _ => lines.push(format!("- `{f}`")),
                }
            }
            if !lines.is_empty() {
                msg.push_str("\n\n**What changed**\n");
                msg.push_str(&lines.join("\n"));
            }
        } else if !written_files.is_empty() {
            msg.push_str(&format!("\n\n{} files written in `{}`.", written_files.len(), project_dir.display()));
        }
        if !repaired_files.is_empty() {
            msg.push_str(&format!(
                "\n\nI hit build errors along the way and fixed them in {}.",
                repaired_files.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
            ));
        }
        if !outcome.passed {
            let first_lines = key_error_lines(&outcome.diagnostics, 8);
            msg.push_str(&format!(
                "\n\n**Still broken:** {}\n```\n{}\n```\nI made {fix_rounds} fix attempts before stopping. Say \"fix it\" to continue, or open **Logs** for the full output.",
                outcome.summary, first_lines
            ));
            if let Some(u) = &outcome.preview_url {
                msg.push_str(&format!(" The app is still running at [{u}]({u})."));
            }
        }
        let wrap_up = msg;

        let saved_done = state.db.add_message_full(
            &chat_id,
            "assistant",
            &wrap_up,
            Some(&promoted_model),
            None,
            None,
            None,
        )?;
        state.emit(UiEvent::AssistantMessageComplete {
            chat_id: chat_id.clone(),
            message_id: Uuid::new_v4().to_string(),
            db_message_id: saved_done.id,
            content: wrap_up,
            thinking_text: None,
            model_used: promoted_model.clone(),
            thinking_used: ThinkingLevel::High,
            elapsed_ms: 0,
            method: Some("hyper_summary".into()),
        });

        state.emit(UiEvent::BuildPhase {
            chat_id: chat_id.clone(),
            phase: if outcome.passed { "complete".into() } else { "warning".into() },
            title: status_badge.into(),
            detail: outcome
                .preview_url
                .unwrap_or_else(|| outcome.summary.clone()),
            progress_pct: 100,
            model_used: promoted_model,
            workspace_dir: project_dir.display().to_string(),
            files_done: written_files.len(),
            files_total: written_files.len(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_requests_casual() {
        assert!(is_fix_request("You gotta fix this shit bro. You gotta make it work."));
        assert!(is_fix_request("make it work"));
        assert!(!is_fix_request("make a pricing page and fix the navbar"));
    }

    #[test]
    fn fix_requests_skip_replanning() {
        assert!(is_fix_request("fix it"));
        assert!(is_fix_request("it's still broken, the page is blank"));
        assert!(is_fix_request("fix the build errors"));
        assert!(!is_fix_request("add a dark mode toggle"));
        assert!(!is_fix_request("Please update Next.js to the latest version."));
    }

    #[test]
    fn key_error_lines_skip_warnings() {
        let diag = "(!) Your Vite config uses features that are unsupported\nwarning: something\nerror during build:\n  TypeError: manualChunks is not a function\n      at name (file.mjs:1:1)";
        let k = key_error_lines(diag, 5);
        assert!(k.contains("manualChunks is not a function"));
        assert!(!k.contains("Vite config uses"));
    }

    #[test]
    fn server_intents_are_recognised() {
        assert_eq!(detect_server_intent("Good. Now stop the development server."), Some(ServerIntent::Stop));
        assert_eq!(detect_server_intent("stop dev server"), Some(ServerIntent::Stop));
        assert_eq!(detect_server_intent("kill the server on localhost"), Some(ServerIntent::Stop));
        assert_eq!(detect_server_intent("restart the dev server"), Some(ServerIntent::Restart));
        assert_eq!(detect_server_intent("start the server"), Some(ServerIntent::Start));
        assert_eq!(detect_server_intent("Please update Next.js to the latest version."), None);
        assert_eq!(detect_server_intent("build a next js landing page with a server status section"), None);
    }

    #[test]
    fn dependency_changes_are_described() {
        let mut before = std::collections::BTreeMap::new();
        before.insert("next".to_string(), "15.1.0".to_string());
        before.insert("react".to_string(), "^19.0.0".to_string());
        let mut after = before.clone();
        after.insert("next".to_string(), "^16.5.1".to_string());
        let lines = describe_dependency_changes(&before, &after);
        assert_eq!(lines, vec!["`next` 15.1.0 → **16.5.1**".to_string()]);
    }

    #[test]
    fn plan_json_is_stripped_from_prose() {
        let md = "Sure.\n```json\n{\"files\": []}\n```\nNothing to change.";
        assert_eq!(strip_plan_json(md), "Sure.\n\nNothing to change.");
        assert_eq!(strip_plan_json("```json\n{\"files\": []}\n```"), "");
    }

    #[test]
    fn test_parse_blueprint_and_slug() {
        let md = r#"
Sure! Let's plan the architecture first:

<project_blueprint>
```json
{
  "name": "Pulse Kanban Studio",
  "slug": "pulse-kanban",
  "stack": "vite-react-ts",
  "mode": "new_project",
  "files": [
    {"path": "./package.json", "purpose": "Manifest"},
    {"path": "src/App.tsx", "purpose": "Main board"}
  ]
}
```
</project_blueprint>
"#;
        let bp = parse_project_blueprint(md).unwrap();
        assert_eq!(bp.slug, "pulse-kanban");
        assert_eq!(bp.files.len(), 2);
        assert_eq!(bp.files[0].path, "package.json");
        assert_eq!(bp.files[1].path, "src/App.tsx");
    }
}

// ---------------------------------------------------------------------------------------------
// Parallel build wave: once the shared foundation (types, data, lib, layout, ui) is written in the
// main thread, route-level files (pages) are independent of each other and are written by several
// Gemini workers at once, each in its own background tab (spread across the signed-in accounts).
// ---------------------------------------------------------------------------------------------

/// Files that only consume the foundation and are never imported by siblings: safe to write in parallel.
pub fn is_parallel_leaf(path: &str) -> bool {
    let p = path.replace('\\', "/").to_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    let route_file = ["page.tsx", "page.jsx", "page.ts", "page.js", "page.mdx", "loading.tsx", "error.tsx", "not-found.tsx", "+page.svelte"]
        .contains(&file);
    let in_app = p.starts_with("app/") || p.starts_with("src/app/") || p.contains("/routes/") || p.starts_with("src/routes/");
    let in_pages = (p.starts_with("pages/") || p.starts_with("src/pages/") || p.contains("/screens/") || p.contains("/views/"))
        && !file.starts_with('_')
        && !p.contains("/api/");
    (route_file && in_app) || in_pages
}

/// A self-contained UI component (not a shared primitive, barrel or entry file).
pub fn is_component_leaf(path: &str) -> bool {
    let p = path.replace('\\', "/").to_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    let ui_ext = [".tsx", ".jsx", ".vue", ".svelte"].iter().any(|e| file.ends_with(e));
    let in_components = p.contains("components/") || p.contains("/features/") || p.contains("/widgets/");
    let shared = p.contains("components/ui/") || p.contains("/primitives/") || file.starts_with("index.");
    ui_ext && in_components && !shared
}

/// How many workers to run: ~3 files each, at most 4 tabs per signed-in account, at most 10 overall.
pub fn parallel_worker_count(leaves: usize, accounts: usize) -> usize {
    if leaves < 4 || accounts == 0 {
        return 0;
    }
    leaves.div_ceil(3).min(accounts * 4).min(10).max(2)
}

fn foundation_context(project_dir: &Path, paths: &[String]) -> String {
    let mut out = String::new();
    for p in paths {
        if out.len() > 80_000 {
            out.push_str("\n(more shared files exist; see the file list)\n");
            break;
        }
        let Ok(body) = std::fs::read_to_string(project_dir.join(p)) else { continue };
        let lower = p.to_lowercase();
        let cap = if lower.contains("data") || lower.contains("seed") || lower.contains("mock") { 2500 } else { 6000 };
        let clipped: String = body.chars().take(cap).collect();
        let more = if body.chars().count() > cap { "\n// … (rest of file omitted; exports above are the API)" } else { "" };
        out.push_str(&format!("\n### {p}\n```\n{clipped}{more}\n```\n"));
    }
    out
}

struct WaveShared {
    state: Arc<AppState>,
    chat_id: String,
    project_dir: PathBuf,
    queue: tokio::sync::Mutex<std::collections::VecDeque<(usize, BlueprintFileEntry)>>,
    done: tokio::sync::Mutex<Vec<String>>,
    intro: String,
    allow_shell: bool,
    workers: usize,
    total: usize,
    base_done: usize,
}

async fn wave_worker(shared: Arc<WaveShared>, worker_no: usize) -> (Option<String>, bool, usize) {
    let st = &shared.state;
    let mut thread: Option<String> = None;
    let mut clean = true;
    let mut written = 0usize;
    loop {
        if st.is_stopped() {
            break;
        }
        let Some((step, item)) = shared.queue.lock().await.pop_front() else { break };
        let mut attempts = 0usize;
        let mut note = String::new();
        let mut ok = false;
        while attempts < 3 && !st.is_stopped() {
            attempts += 1;
            let ask = format!(
                "{retry}Write `{path}` — {purpose}\nPut the ENTIRE file in ONE fenced code block with `### {path}` right above it. No placeholders, no `// ...` gaps; import only from files that exist in the list.",
                retry = if note.is_empty() { String::new() } else { format!("IMPORTANT FIX: your previous output for `{}` was rejected because: {note}. Output the complete file now.\n\n", item.path) },
                path = item.path,
                purpose = item.purpose,
            );
            let prompt = if thread.is_none() { format!("{}\n\n{ask}", shared.intro) } else { ask };
            let started = SystemTime::now();
            let sid = format!("subagent_{}", Uuid::new_v4());
            let res = match st
                .browser
                .send_prompt_with_auto_heal(st, &shared.chat_id, &sid, thread.as_deref(), &prompt, &[], "hyper_worker")
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    crate::eventlog::record("worker_error", json!({ "chat_id": shared.chat_id, "worker": worker_no, "path": item.path, "error": format!("{e:#}") }));
                    if thread.is_none() && written == 0 {
                        // This worker can't reach Gemini (signed out, tab trouble): give the file back and retire.
                        shared.queue.lock().await.push_back((step, item));
                        return (None, false, 0);
                    }
                    note = format!("the request failed ({e})");
                    tokio::time::sleep(std::time::Duration::from_secs(3 * attempts as u64)).await;
                    continue;
                }
            };
            if let Some(u) = res.gemini_url.as_ref().filter(|u| u.contains("/app/")) {
                thread = Some(u.clone());
            }
            if is_transient_gemini_error(&res.markdown) {
                note = "Gemini returned a transient error".into();
                continue;
            }
            let harvested = harvest_turn_artifacts(st, &shared.chat_id, &shared.project_dir, &res.markdown, Some(&item.path), started, shared.allow_shell).await;
            let target = shared.project_dir.join(&item.path);
            let Ok(content) = std::fs::read_to_string(&target) else {
                note = "no code block was found in your response".into();
                continue;
            };
            if let Some(reason) = vet_file_content(&item.path, &content) {
                note = reason;
                continue;
            }
            let summary = format!(
                "Saved `{}` ({} lines) via worker {} in {:.1}s",
                item.path,
                content.lines().count(),
                worker_no + 1,
                res.elapsed_ms as f64 / 1000.0
            );
            let diff = harvested.iter().find(|h| h.path == item.path).and_then(|h| h.diff.clone());
            let meta = json!({ "tool": format!("subagent: {}", item.path), "success": true, "diff": diff, "step": step }).to_string();
            let _ = st.db.add_message(&shared.chat_id, "tool", &summary, Some(&res.model_used), Some(&meta));
            st.emit(UiEvent::ToolExecutionResult {
                chat_id: shared.chat_id.clone(),
                step,
                tool_name: format!("subagent: {}", item.path),
                success: true,
                output: summary,
                diff,
            });
            let n = {
                let mut d = shared.done.lock().await;
                for h in harvested {
                    if !d.contains(&h.path) {
                        d.push(h.path);
                    }
                }
                if !d.contains(&item.path) {
                    d.push(item.path.clone());
                }
                d.len()
            };
            let finished = shared.base_done + n;
            st.emit(UiEvent::BuildPhase {
                chat_id: shared.chat_id.clone(),
                phase: "synthesizing".into(),
                title: format!("Parallel build · {} workers", shared.workers),
                detail: format!("{finished}/{} files · just finished {}", shared.total, item.path),
                progress_pct: (15 + (finished * 57) / shared.total.max(1)).min(72) as u8,
                model_used: res.model_used.clone(),
                workspace_dir: shared.project_dir.display().to_string(),
                files_done: finished,
                files_total: shared.total,
            });
            written += 1;
            ok = true;
            break;
        }
        if !ok {
            clean = false;
            crate::eventlog::record("worker_file_failed", json!({ "chat_id": shared.chat_id, "worker": worker_no, "path": item.path, "reason": note }));
        }
    }
    (thread, clean, written)
}

/// Runs the parallel wave and returns every path it wrote. Files it could not write are simply not in
/// the list: the caller's sequential loop picks them up afterwards.
#[allow(clippy::too_many_arguments)]
async fn run_parallel_wave(
    state: &Arc<AppState>,
    chat_id: &str,
    project_dir: &Path,
    leaves: Vec<(usize, BlueprintFileEntry)>,
    foundation_paths: &[String],
    all_paths: &[String],
    plan_text: &str,
    user_prompt: &str,
    allow_shell: bool,
    base_done: usize,
    total: usize,
) -> Vec<String> {
    if state.config.read().await.engine != crate::state::BrowserEngineKind::TrustedChrome {
        return Vec::new();
    }
    let main_account = state.effective_account_id().await;
    let mut accounts = state.db.list_accounts().unwrap_or_default();
    accounts.sort_by_key(|a| a.id != main_account);
    let workers = parallel_worker_count(leaves.len(), accounts.len());
    if workers == 0 {
        return Vec::new();
    }
    let plan: String = plan_text.chars().take(14_000).collect();
    let request: String = user_prompt.chars().take(6_000).collect();
    let intro = format!(
        r#"You are one of {workers} engineers writing the same project in parallel. The others write other files at the same time; you write ONLY the files I ask you for, one per message, complete and production-ready.

The user's request:
{request}

The architecture plan:
{plan}

Every file in the project (exact paths; import only from these):
{files}

Shared files that are ALREADY WRITTEN. Import from them exactly as they export; never redefine or duplicate them:
{foundation}

Use the latest API of every library (newest major versions), never deprecated patterns. Match the design system, naming and data shapes of the shared files exactly so every page fits together."#,
        files = all_paths.join("\n"),
        foundation = foundation_context(project_dir, foundation_paths),
    );
    let shared = Arc::new(WaveShared {
        state: state.clone(),
        chat_id: chat_id.to_string(),
        project_dir: project_dir.to_path_buf(),
        queue: tokio::sync::Mutex::new(leaves.into_iter().collect()),
        done: tokio::sync::Mutex::new(Vec::new()),
        intro,
        allow_shell,
        workers,
        total,
        base_done,
    });
    state.emit(UiEvent::BuildPhase {
        chat_id: chat_id.to_string(),
        phase: "synthesizing".into(),
        title: format!("Parallel build · {workers} workers"),
        detail: format!("Foundation done; {workers} Gemini workers are writing the pages at the same time"),
        progress_pct: (15 + (base_done * 57) / total.max(1)).min(72) as u8,
        model_used: String::new(),
        workspace_dir: project_dir.display().to_string(),
        files_done: base_done,
        files_total: total,
    });
    crate::eventlog::record("parallel_wave_start", json!({ "chat_id": chat_id, "workers": workers, "accounts": accounts.len() }));

    let mut handles = Vec::new();
    for w in 0..workers {
        let acct = accounts[w % accounts.len()].clone();
        let shared = shared.clone();
        handles.push(tokio::spawn(crate::state::PINNED_ACCOUNT.scope(acct.id.clone(), async move {
            let st = shared.state.clone();
            // Stagger tab launches so Gemini doesn't see a burst.
            tokio::time::sleep(std::time::Duration::from_millis(700 * w as u64)).await;
            let chrome = st.browser.chrome_for_account(&acct).await;
            let tab = match chrome.open_worker_tab().await {
                Ok(t) => t,
                Err(e) => {
                    crate::eventlog::record("worker_error", json!({ "worker": w, "account": acct.id, "error": format!("open tab: {e:#}") }));
                    return;
                }
            };
            let (thread, clean, written) = crate::state::WORKER_TAB.scope(tab.clone(), wave_worker(shared.clone(), w)).await;
            // Keep the user's Gemini history tidy: delete the worker's chat when everything it wrote passed.
            // Chats of workers that hit a failure are kept so the problem can be inspected.
            if thread.is_some() && clean && written > 0 {
                crate::state::WORKER_TAB
                    .scope(tab.clone(), async { st.browser.delete_current_gemini_conversation(&st).await })
                    .await;
            } else if let Some(t) = thread {
                crate::eventlog::record("worker_chat_kept", json!({ "worker": w, "thread": t, "clean": clean }));
            }
            chrome.close_worker_tab(&tab).await;
        })));
    }
    for h in handles {
        let _ = h.await;
    }
    let done = shared.done.lock().await.clone();
    crate::eventlog::record("parallel_wave_end", json!({ "chat_id": chat_id, "written": done.len() }));
    done
}

#[cfg(test)]
mod parallel_tests {
    use super::*;

    #[test]
    fn leaves_are_route_files() {
        assert!(is_parallel_leaf("src/app/fleet/vehicles/page.tsx"));
        assert!(is_parallel_leaf("app/(dashboard)/analytics/page.tsx"));
        assert!(is_parallel_leaf("src/pages/Settings.tsx"));
        assert!(!is_parallel_leaf("src/app/layout.tsx"));
        assert!(is_component_leaf("src/components/LivestreamPlanner.tsx"));
        assert!(!is_component_leaf("src/components/ui/button.tsx"));
        assert!(!is_component_leaf("src/App.tsx"));
        assert!(!is_parallel_leaf("src/components/ui/Button.tsx"));
        assert!(!is_parallel_leaf("src/pages/_app.tsx"));
        assert!(!is_parallel_leaf("src/pages/api/users.ts"));
    }

    #[test]
    fn worker_count_scales() {
        assert_eq!(parallel_worker_count(3, 2), 0);
        assert_eq!(parallel_worker_count(50, 2), 8);
        assert_eq!(parallel_worker_count(50, 5), 10);
        assert_eq!(parallel_worker_count(7, 1), 3);
    }
}
