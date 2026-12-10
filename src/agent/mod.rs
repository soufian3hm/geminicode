pub mod checkpoints;
pub mod cline_tools;
pub mod power_tools;
pub mod context;
pub mod harvester;
pub mod orchestrator;
pub mod ops;
pub mod procs;
pub mod repair;
pub mod versions;
pub mod visual;
pub mod runner;
pub mod tools;

use anyhow::Result;
use regex::Regex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use uuid::Uuid;

use crate::agent::context::build_repo_map;
use crate::agent::harvester::{harvest_all_from_markdown, harvest_recent_downloads};
use crate::agent::orchestrator::{maybe_compact_chat_context, run_hyper_build_turn};
use crate::agent::tools::{execute_tool, ToolCall};
use crate::browser::{GeminiBrowserController, GeminiTurnResponse};
use crate::db::ChatMessage;
use crate::state::{AppState, AttachmentRef, UiEvent};

/// System preamble injected on the first turn of an OpenCode-style Coding Agent chat session.
pub fn build_agent_preamble(state: &AppState, workspace: &Path) -> String {
    let repo_map = build_repo_map(workspace, 2400);
    let context = crate::agent::ops::context_block(state, workspace);
    format!(
        r#"{context}I am working in my local project directory `{workspace}`.
Current files in this workspace:
{repo_map}

If you need to inspect files, search code, edit files, run git, or run build/test commands in my workspace, include one or more `<tool_call>` JSON blocks in your reply and I will paste the output right back:

<tool_call>
{{"tool": "read_file", "args": {{"path": "src/main.rs", "start_line": 1, "max_lines": 250}}}}
</tool_call>

Supported local tools:
- `list_dir` (`{{"path": ".", "max_depth": 3}}`), `glob_files` (`{{"pattern": ".rs"}}`), `read_file` (`{{"path": "...", "start_line": 1, "max_lines": 250}}`), `grep_search` (`{{"pattern": "..."}}`)
- `write_file` (`{{"path": "...", "content": "..."}}`), `edit_file` (`{{"path": "...", "old_text": "...", "new_text": "..."}}`), `multi_edit` (`{{"path": "...", "edits": [{{"old_text": "...", "new_text": "..."}}]}}`)
- `run_command` (`{{"command": "cargo test"}}`, blocks until exit, 120s limit), `git_status`, `git_diff`, `git_commit` (`{{"message": "..."}}`), `git_pull`, `git_push`
{process_tools}
{ops_tools}
{cline_tools}
{power_tools}
{browser_tools}
{skills}
{memory}

{latest_rules}
When you finish, tell me in plain words what you changed (and exact versions, if any changed). Don't paste whole files back to me.

My request:
"#,
        workspace = workspace.display(),
        repo_map = repo_map,
        browser_tools = crate::browser::devpane::BROWSER_TOOLS_DOC,
        cline_tools = crate::agent::cline_tools::CLINE_TOOLS_DOC,
        power_tools = crate::agent::power_tools::POWER_TOOLS_DOC,
        skills = crate::agent::cline_tools::skills_block(workspace),
        memory = crate::agent::power_tools::memory_block(workspace),
        process_tools = crate::agent::procs::PROCESS_TOOLS_DOC,
        ops_tools = crate::agent::ops::OPS_TOOLS_DOC,
        context = context,
        latest_rules = crate::agent::versions::LATEST_VERSIONS_RULE
    )
}

/// Extracts `<tool_call>{...}</tool_call>` blocks even if Gemini wrapped them in Markdown code fences.
pub fn parse_tool_calls(markdown: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let re = Regex::new(r"(?s)<tool_call>\s*(\{.*?\})\s*</tool_call>").expect("valid regex");

    for cap in re.captures_iter(markdown) {
        if let Some(json_match) = cap.get(1) {
            let raw_json = json_match.as_str().trim();
            if let Ok(parsed) = serde_json::from_str::<ToolCall>(raw_json) {
                calls.push(parsed);
            } else if let Ok(parsed) = serde_json::from_str::<ToolCall>(&escape_stray_quotes(raw_json)) {
                calls.push(parsed);
            } else {
                // Never drop a call silently: the model must learn its edit did not happen.
                let err = serde_json::from_str::<serde_json::Value>(raw_json).err().map(|e| e.to_string()).unwrap_or_default();
                let tool = Regex::new(r#""tool"\s*:\s*"([\w-]+)""#).ok()
                    .and_then(|r| r.captures(raw_json).map(|c| c[1].to_string()))
                    .unwrap_or_else(|| "unknown".into());
                calls.push(ToolCall {
                    tool: "__invalid_tool_call".into(),
                    args: serde_json::json!({ "tool": tool, "error": err }),
                });
            }
        }
    }
    calls
}

/// Gemini often writes code with raw `"` inside JSON strings. A quote inside a string that is not
/// followed by `,` `:` `}` `]` (after spaces) cannot be the closing quote, so escape it.
pub fn escape_stray_quotes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    let mut in_str = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str && c == '\\' {
            out.push(c);
            if let Some(n) = chars.get(i + 1) {
                out.push(*n);
            }
            i += 2;
            continue;
        }
        if c == '"' {
            if !in_str {
                in_str = true;
            } else {
                let next = chars[i + 1..].iter().find(|x| !x.is_whitespace());
                if matches!(next, None | Some(',') | Some(':') | Some('}') | Some(']')) {
                    in_str = false;
                } else {
                    out.push('\\');
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod parse_tests {
    #[test]
    fn repairs_unescaped_quotes_and_reports_broken_calls() {
        let md = "<tool_call>\n{\"tool\": \"edit_file\", \"args\": {\"path\": \"a.ts\", \"new_text\": \"typeof e === \"object\" && x\"}}\n</tool_call>";
        let c = super::parse_tool_calls(md);
        assert_eq!(c[0].tool, "edit_file");
        assert_eq!(c[0].args["new_text"], "typeof e === \"object\" && x");
        let bad = super::parse_tool_calls("<tool_call>{\"tool\": \"write_file\", \"args\": {oops}}</tool_call>");
        assert_eq!(bad[0].tool, "__invalid_tool_call");
        assert_eq!(bad[0].args["tool"], "write_file");
    }
}

fn extract_attachment_paths(attachments_json: Option<&str>) -> Vec<String> {
    let Some(raw) = attachments_json else {
        return Vec::new();
    };
    let Ok(list) = serde_json::from_str::<Vec<AttachmentRef>>(raw) else {
        return Vec::new();
    };
    list.into_iter()
        .map(|a| a.path)
        .filter(|p| Path::new(p).exists())
        .collect()
}

/// Builds a compact context replay prompt for Clean-Branch fallback (when reverting before an attachment
/// or retrying across a different Gmail account).
fn build_clean_branch_prompt(
    state: &AppState,
    prior_messages: &[ChatMessage],
    target_user_prompt: &str,
    agent_mode: bool,
    workspace: &Path,
    modifier: Option<&str>,
) -> String {
    let mut out = String::new();
    if agent_mode {
        out.push_str(&build_agent_preamble(state, workspace));
    }
    if !prior_messages.is_empty() {
        out.push_str("[CONVERSATION CONTEXT SO FAR]\n");
        for m in prior_messages {
            if m.role == "user" || m.role == "assistant" {
                let role_lbl = if m.role == "user" { "User" } else { "Assistant" };
                let snippet: String = m.content.chars().take(1800).collect();
                out.push_str(&format!("{role_lbl}:\n{snippet}\n\n"));
            }
        }
        out.push_str("[LATEST USER REQUEST]\n");
    }
    out.push_str(target_user_prompt);
    match modifier {
        Some("shorter") => out.push_str("\n\n(Please keep this response concise and shorter.)"),
        Some("longer") => out.push_str("\n\n(Please provide a more detailed, thorough response.)"),
        _ => {}
    }
    out
}

/// Persists a completed Gemini turn response and runs any subsequent OpenCode ReAct tool steps.
pub(crate) async fn persist_and_continue_react(
    state: Arc<AppState>,
    chat_id: &str,
    first_stream_id: String,
    first_res: GeminiTurnResponse,
    mut current_gemini_url: Option<String>,
) -> Result<()> {
    let cfg = state.config.read().await.clone();
    let max_steps = if cfg.agent_mode {
        cfg.max_agent_steps.max(1)
    } else {
        1
    };

    let mut turn_res = first_res;
    let mut stream_msg_id = first_stream_id;

    // Every agent turn starts from a checkpoint, so it can be undone with checkpoint_restore.
    {
        let ws = cfg.workspace_dir.clone();
        let label = format!("Before agent turn in chat {}", chat_id.chars().take(8).collect::<String>());
        match tokio::task::spawn_blocking(move || crate::agent::checkpoints::create(&ws, &label)).await {
            Ok(Ok(id)) => tracing::info!("checkpoint {id}"),
            Ok(Err(e)) => tracing::warn!("checkpoint skipped: {e}"),
            Err(_) => {}
        }
    }
    let mut changed_files = false;
    let mut verified = false;
    let mut verify_nagged = false;
    let mut last_step_failed = false;
    let mut give_up_nudges = 0u32;
    let mut gemini_error_retries = 0u32;
    let mut last_sent_prompt = String::from("Continue with the task using your tools.");
    let mut loop_guard_step = 0u32;
    let mut fail_counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for step in 1..=max_steps {
        if let Some(ref url) = turn_res.gemini_url {
            if url.contains("gemini.google.com/") && url.contains("/app") {
                current_gemini_url = Some(url.clone());
                let _ = state.db.update_chat_meta(chat_id, None, Some(url));
            }
        }

        let saved_msg = state.db.add_message_full(
            chat_id,
            "assistant",
            &turn_res.markdown,
            Some(&turn_res.model_used),
            None,
            None,
            turn_res.thinking_text.as_deref(),
        )?;

        state.emit(UiEvent::AssistantMessageComplete {
            chat_id: chat_id.to_string(),
            message_id: stream_msg_id,
            db_message_id: saved_msg.id,
            content: turn_res.markdown.clone(),
            thinking_text: turn_res.thinking_text.clone(),
            model_used: turn_res.model_used.clone(),
            thinking_used: turn_res.thinking_used.clone(),
            elapsed_ms: turn_res.elapsed_ms,
            method: Some(turn_res.method.clone()),
        });

        // Universal Artifact Harvester: even outside Hyper-Build mode, capture any explicit `<file path="...">`,
        // Cline `<write_to_file>`, or Base64 ZIP blocks emitted by Gemini!
        if cfg.agent_mode {
            let ws_dir = state
                .db
                .get_chat(chat_id)
                .ok()
                .flatten()
                .map(|c| PathBuf::from(c.workspace_dir))
                .filter(|p| p.exists())
                .unwrap_or_else(|| cfg.workspace_dir.clone());
            let arts = harvest_all_from_markdown(&ws_dir, &turn_res.markdown, None);
            for art in arts {
                state.emit(UiEvent::ArtifactHarvested {
                    chat_id: chat_id.to_string(),
                    path: art.path,
                    bytes: art.bytes,
                    source_kind: art.source_kind,
                    diff: art.diff,
                });
            }
            if let Ok(chrome) = state.browser.active_chrome(&state).await {
                let recent_cutoff = SystemTime::now()
                    .checked_sub(std::time::Duration::from_secs(90))
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                for art in harvest_recent_downloads(&ws_dir, &chrome.download_dir(), recent_cutoff) {
                    state.emit(UiEvent::ArtifactHarvested {
                        chat_id: chat_id.to_string(),
                        path: art.path,
                        bytes: art.bytes,
                        source_kind: art.source_kind,
                        diff: art.diff,
                    });
                }
            }
        }

        if !cfg.agent_mode || step == max_steps || state.is_stopped() {
            break;
        }

        let tool_calls = parse_tool_calls(&turn_res.markdown);
        loop_guard_step += 1;
        if tool_calls.is_empty() {
            // Gemini sometimes answers a tool error with "I hit an error, want me to try something else?"
            // instead of fixing it. Push back (twice at most) rather than ending the task there.
            // Gemini's own transient failure ("I encountered an error doing what you asked…"):
            // resend the same prompt instead of treating it as the answer.
            if is_gemini_service_error(&turn_res.markdown) && gemini_error_retries < 3 && !state.is_stopped() {
                gemini_error_retries += 1;
                tracing::warn!("Gemini returned a service error; retry {gemini_error_retries}");
                tokio::time::sleep(std::time::Duration::from_secs(2 * gemini_error_retries as u64)).await;
                stream_msg_id = Uuid::new_v4().to_string();
                turn_res = state
                    .browser
                    .send_prompt_with_auto_heal(&state, chat_id, &stream_msg_id, current_gemini_url.as_deref(), &last_sent_prompt, &[], "send")
                    .await?;
                continue;
            }
            if last_step_failed && give_up_nudges < 2 && !state.is_stopped() && step < max_steps {
                give_up_nudges += 1;
                last_step_failed = false;
                stream_msg_id = Uuid::new_v4().to_string();
                turn_res = state
                    .browser
                    .send_prompt_with_auto_heal(
                        &state,
                        chat_id,
                        &stream_msg_id,
                        current_gemini_url.as_deref(),
                        "Don't stop here. The tool error above says exactly what to change: fix the call and continue with the remaining steps, using tool calls. Only stop to ask me if you are truly blocked by something only I can decide.",
                        &[],
                        "send",
                    )
                    .await?;
                continue;
            }
            break;
        }
        last_step_failed = false;
        gemini_error_retries = 0; // a real reply: the next failure gets fresh retries
        // ask_question / attempt_completion end the turn and hand the message to the user.
        // Finishing after editing files without any build, test, run or browser check is refused once.
        let wants_finish = tool_calls.iter().any(|c| c.tool == "attempt_completion");
        let gate = wants_finish && changed_files && !verified && !verify_nagged;
        if gate {
            verify_nagged = true;
        }
        if let Some(msg) = tool_calls
            .iter()
            .filter(|_| !gate)
            .find_map(|c| crate::agent::cline_tools::loop_end_message(&c.tool, &c.args))
        {
            if !msg.is_empty() {
                state.db.add_message(chat_id, "assistant", &msg, None, None)?;
                state.emit(UiEvent::ChatReloaded { chat_id: chat_id.to_string() });
            }
            break;
        }

        let mut results_payload = String::new();
        let mut next_attachments: Vec<String> = Vec::new();
        for call in tool_calls {
            if state.is_stopped() {
                break;
            }

            let preview = serde_json::to_string(&call.args).unwrap_or_default();
            state.emit(UiEvent::ToolExecutionStart {
                chat_id: chat_id.to_string(),
                step,
                tool_name: call.tool.clone(),
                args_preview: preview.clone(),
            });

            let output = if call.tool.starts_with("browser_") {
                let res = crate::browser::devpane::execute_browser_tool(
                    &state,
                    &cfg.workspace_dir,
                    &call,
                )
                .await;
                if let Some(shot) = res.screenshot {
                    next_attachments.push(shot.display().to_string());
                }
                res.output
            } else if crate::agent::ops::is_ops_tool(&call.tool) {
                crate::agent::ops::execute_ops_tool(&state, &cfg.workspace_dir, &call, cfg.auto_approve_commands).await
            } else if crate::agent::procs::is_process_tool(&call.tool) {
                crate::agent::procs::execute_process_tool(
                    &state,
                    chat_id,
                    &cfg.workspace_dir,
                    &call,
                    cfg.auto_approve_commands,
                )
                .await
            } else {
                execute_tool(&cfg.workspace_dir, &call, cfg.auto_approve_commands).await
            };

            // Loop detection: the same call failing again means the approach is wrong.
            let mut output = output;
            if output.success {
                match output.tool.as_str() {
                    "write_file" | "edit_file" | "search_replace" | "multi_edit" | "apply_patch" | "checkpoint_restore" => {
                        changed_files = true;
                        verified = false;
                    }
                    t if t == "run_command" || t == "server_start" || t.starts_with("browser_") => verified = true,
                    _ => {}
                }
            }
            if !output.success {
                let sig = format!("{}:{}", call.tool, call.args);
                let n = fail_counts.entry(sig).or_insert(0);
                *n += 1;
                if *n >= 2 {
                    output.output.push_str(&format!(
                        "\n\n[LOOP WARNING] This exact call has now failed {n} times. Do not repeat it. Re-read the relevant files, research the error with web_search, or take a different approach."
                    ));
                }
            }
            let _ = loop_guard_step;
            let meta_json = json!({
                "tool": output.tool,
                "success": output.success,
                "diff": output.diff,
                "step": step
            })
            .to_string();

            state.db.add_message(
                chat_id,
                "tool",
                &output.output,
                None,
                Some(&meta_json),
            )?;

            state.emit(UiEvent::ToolExecutionResult {
                chat_id: chat_id.to_string(),
                step,
                tool_name: output.tool.clone(),
                success: output.success,
                output: output.output.clone(),
                diff: output.diff.clone(),
            });

            // a command that ran but exited non-zero is a failure the agent still has to fix
            let nonzero_exit = output.tool == "run_command"
                && output.output.trim_start().strip_prefix("Exit code: ").map_or(false, |r| !r.starts_with('0'));
            if !output.success || nonzero_exit {
                last_step_failed = true;
            }
            results_payload.push_str(&format!(
                "<tool_result tool=\"{}\" success=\"{}\">\n{}\n</tool_result>\n\n",
                output.tool, output.success, output.output
            ));
        }

        if state.is_stopped() {
            break;
        }

        let next_prompt = format!(
            "Local workspace tool execution results (step {step}/{max_steps}):\n\n{results_payload}\nContinue solving the task. If a tool failed, read its error, correct the call and keep going; do not stop to ask unless you are truly blocked. When everything is done and verified, call attempt_completion."
        );
        last_sent_prompt = next_prompt.clone();
        stream_msg_id = Uuid::new_v4().to_string();
        turn_res = state
            .browser
            .send_prompt_with_auto_heal(
                &state,
                chat_id,
                &stream_msg_id,
                current_gemini_url.as_deref(),
                &next_prompt,
                &next_attachments,
                "send",
            )
            .await?;
    }

    Ok(())
}

/// Runs a complete user turn:
/// - Hyper-Build Mode (`hyper_build_mode && agent_mode`): Dual-Agent Architect + Sequential File Foreman + Kernel/Browser Verifier
/// - Standard Agent Mode (`agent_mode`): OpenCode ReAct Tool + Universal Harvester Loop
/// - Direct Chat Mode (`!agent_mode`): Fast 1-shot Gemini Chat
pub async fn run_chat_turn(
    state: Arc<AppState>,
    chat_id: String,
    user_prompt: String,
    attachments: Vec<AttachmentRef>,
) -> Result<()> {
    let (agent_mode, hyper) = {
        let cfg = state.config.read().await;
        (cfg.agent_mode, cfg.hyper_build_mode)
    };
    crate::eventlog::record(
        "turn_start",
        json!({
            "chat_id": chat_id,
            "prompt": user_prompt,
            "attachments": attachments.iter().map(|a| a.path.clone()).collect::<Vec<_>>(),
            "agent_mode": agent_mode,
            "hyper_build": hyper,
        }),
    );
    let started = std::time::Instant::now();
    let cid = chat_id.clone();
    // Bind this turn to its chat's account for its whole life.
    let pinned = match state.db.get_chat(&chat_id) {
        Ok(Some(c)) => c.account_id,
        _ => state.config.read().await.active_account_id.clone(),
    };
    let res = crate::state::PINNED_ACCOUNT
        .scope(pinned, run_chat_turn_inner(state, chat_id, user_prompt, attachments))
        .await;
    crate::eventlog::record(
        "turn_end",
        json!({
            "chat_id": cid,
            "ok": res.is_ok(),
            "error": res.as_ref().err().map(|e| format!("{e:#}")),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }),
    );
    res
}

async fn run_chat_turn_inner(
    state: Arc<AppState>,
    chat_id: String,
    user_prompt: String,
    attachments: Vec<AttachmentRef>,
) -> Result<()> {
    {
        let cfg = state.config.read().await;
        // Operations (deploy, push, SSH, SQL, migrations...) need tools, so they run in the agent loop
        // even when Build mode is on; Build mode only plans and writes files.
        if cfg.agent_mode && cfg.hyper_build_mode && !crate::agent::ops::is_ops_request(&user_prompt) {
            drop(cfg);
            return run_hyper_build_turn(state, chat_id, user_prompt, attachments).await;
        }
    }
    let ops_from_build_mode = {
        let cfg = state.config.read().await;
        cfg.agent_mode && cfg.hyper_build_mode
    };

    state.clear_stop();

    let mut chat = state
        .db
        .get_chat(&chat_id)?
        .ok_or_else(|| anyhow::anyhow!("Chat session '{}' not found", chat_id))?;

    if state.config.read().await.active_account_id != chat.account_id {
        let _ = state.switch_account(&chat.account_id).await;
    }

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

    let cfg = state.config.read().await.clone();
    let ws_dir = PathBuf::from(&chat.workspace_dir);
    let active_ws = if ws_dir.exists() {
        ws_dir
    } else {
        cfg.workspace_dir.clone()
    };

    // Auto-compact if thread exceeded token ceiling
    if maybe_compact_chat_context(&state, &chat_id, &active_ws, false)
        .await?
        .is_some()
    {
        if let Some(refreshed) = state.db.get_chat(&chat_id)? {
            chat = refreshed;
        }
    }

    let current_gemini_url = chat.gemini_url.clone();
    let outgoing_prompt = if current_gemini_url.is_none() {
        if let Some(ref summary) = chat.compacted_summary {
            format!(
                "{summary}\n\n{}\n{user_prompt}",
                if cfg.agent_mode {
                    build_agent_preamble(&state, &active_ws)
                } else {
                    String::new()
                }
            )
        } else if cfg.agent_mode {
            format!("{}{user_prompt}", build_agent_preamble(&state, &active_ws))
        } else {
            user_prompt
        }
    } else if ops_from_build_mode {
        // This thread was driven by Build mode and has never seen the tool manual.
        format!("{}{user_prompt}", build_agent_preamble(&state, &active_ws))
    } else {
        user_prompt
    };
    let outgoing_prompt = format!("{outgoing_prompt}\n\n{}", crate::agent::power_tools::QUALITY_BAR);
    let outgoing_prompt = match crate::browser::devpane::browser_reminder(&outgoing_prompt) {
        Some(note) => format!("{outgoing_prompt}\n\n{note}"),
        None => outgoing_prompt,
    };

    let stream_msg_id = Uuid::new_v4().to_string();
    let first_res = state
        .browser
        .send_prompt_with_auto_heal(
            &state,
            &chat_id,
            &stream_msg_id,
            current_gemini_url.as_deref(),
            &outgoing_prompt,
            &attachment_paths,
            "send",
        )
        .await?;

    persist_and_continue_react(state, &chat_id, stream_msg_id, first_res, current_gemini_url).await
}

/// 3-Tier Bulletproof Retry Engine:
/// - Tier 1: Native Gemini `Redo -> Try again / Longer / Shorter` on the latest response.
/// - Tier 2: Native Gemini in-place `Edit -> Update` on any turn (when no later turn has attachments).
/// - Tier 3: Clean-Branch Replay into a fresh Gemini thread (handles attachment revert blocks & cross-account retry!).
pub async fn retry_message_turn(
    state: Arc<AppState>,
    chat_id: String,
    target_message_id: String,
    mode: String,
    target_account_id: Option<String>,
    force_branch: bool,
) -> Result<()> {
    state.clear_stop();

    let chat = state
        .db
        .get_chat(&chat_id)?
        .ok_or_else(|| anyhow::anyhow!("Chat session '{}' not found", chat_id))?;

    let all_msgs = state.db.list_messages(&chat_id)?;
    let target_pos = all_msgs
        .iter()
        .position(|m| m.id == target_message_id)
        .ok_or_else(|| anyhow::anyhow!("Message '{}' not found in chat", target_message_id))?;

    // Resolve the owning user message for this retry (works whether user clicked Retry on an assistant or user message)
    let user_pos = if all_msgs[target_pos].role == "user" {
        target_pos
    } else {
        all_msgs[..target_pos]
            .iter()
            .rposition(|m| m.role == "user")
            .ok_or_else(|| anyhow::anyhow!("No preceding user prompt found for retry"))?
    };

    let user_msg = all_msgs[user_pos].clone();
    let user_indices: Vec<usize> = all_msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "user")
        .map(|(i, _)| i)
        .collect();
    let turn_index = user_indices
        .iter()
        .position(|&idx| idx == user_pos)
        .unwrap_or(0);
    let is_last_user_turn = turn_index + 1 == user_indices.len();

    // Check if any user message strictly AFTER user_pos had attachments
    let later_has_attachments = all_msgs[user_pos + 1..]
        .iter()
        .any(|m| m.role == "user" && m.attachments_json.as_deref().map(|s| s.len() > 2).unwrap_or(false));

    let cross_account = target_account_id
        .as_deref()
        .map(|id| id != chat.account_id)
        .unwrap_or(false);

    if let Some(ref acct_id) = target_account_id {
        if state.config.read().await.active_account_id != *acct_id {
            let _ = state.switch_account(acct_id).await;
        }
    } else if state.config.read().await.active_account_id != chat.account_id {
        let _ = state.switch_account(&chat.account_id).await;
    }

    // Truncate everything AFTER the target user prompt in SQLite & refresh UI immediately
    state.db.delete_messages_after_id(&chat_id, &user_msg.id)?;
    state.emit(UiEvent::ChatReloaded {
        chat_id: chat_id.clone(),
    });

    let stream_msg_id = Uuid::new_v4().to_string();
    let cfg = state.config.read().await.clone();

    // Tier 1: Native Gemini Redo on latest turn (same account, not forced branch)
    if !cross_account && !force_branch && is_last_user_turn && chat.gemini_url.is_some() {
        match state
            .browser
            .try_native_redo(
                &state,
                &chat_id,
                &stream_msg_id,
                chat.gemini_url.as_deref(),
                &mode,
            )
            .await
        {
            Ok(res) => {
                state.emit(UiEvent::TurnNotice {
                    chat_id: chat_id.clone(),
                    kind: "info".into(),
                    message: format!("Retried inside Gemini ({})", mode.replace('_', " ")),
                });
                return persist_and_continue_react(
                    state,
                    &chat_id,
                    stream_msg_id,
                    res,
                    chat.gemini_url,
                )
                .await;
            }
            Err(e) => {
                tracing::info!("Native Redo fell back: {}", e);
            }
        }
    }

    // Tier 2: Native Gemini in-place Edit & Revert (when same account and no later attachments)
    if !cross_account
        && !force_branch
        && !later_has_attachments
        && chat.gemini_url.is_some()
        && mode == "try_again"
    {
        let prompt_for_gemini = if cfg.agent_mode && turn_index == 0 {
            format!("{}{}", build_agent_preamble(&state, &cfg.workspace_dir), user_msg.content)
        } else {
            user_msg.content.clone()
        };
        match state
            .browser
            .try_edit_turn_in_place(
                &state,
                &chat_id,
                &stream_msg_id,
                chat.gemini_url.as_deref(),
                turn_index,
                &prompt_for_gemini,
            )
            .await
        {
            Ok(res) => {
                state.emit(UiEvent::TurnNotice {
                    chat_id: chat_id.clone(),
                    kind: "info".into(),
                    message: "Reverted and regenerated in-place inside Gemini".into(),
                });
                return persist_and_continue_react(
                    state,
                    &chat_id,
                    stream_msg_id,
                    res,
                    chat.gemini_url,
                )
                .await;
            }
            Err(e) => {
                tracing::info!("In-place Edit fell back to Clean-Branch: {}", e);
            }
        }
    }

    // Tier 3: Clean-Branch Replay (100% immune to attachment revert blocks & supports cross-account retry!)
    let active_acct = state.active_account().await?;
    let home_url = GeminiBrowserController::gemini_home_url_for(&active_acct, &cfg.engine);
    state.browser.navigate_to(&state, &home_url).await?;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let branch_reason = if cross_account {
        let acct_name = active_acct.email.as_deref().unwrap_or(&active_acct.label);
        let _ = state.db.update_chat_account_and_url(
            &chat_id,
            Some(&active_acct.id),
            Some(None),
        );
        format!("Switched to {acct_name} and retried in a fresh Gemini thread")
    } else if later_has_attachments {
        let _ = state
            .db
            .update_chat_account_and_url(&chat_id, None, Some(None));
        "Branched clean Gemini thread (attachment-safe revert)".to_string()
    } else {
        let _ = state
            .db
            .update_chat_account_and_url(&chat_id, None, Some(None));
        "Branched clean Gemini thread for fresh retry".to_string()
    };

    state.emit(UiEvent::TurnNotice {
        chat_id: chat_id.clone(),
        kind: "branch".into(),
        message: branch_reason,
    });

    let prior = &all_msgs[..user_pos];
    let modifier = if mode == "try_again" {
        None
    } else {
        Some(mode.as_str())
    };
    let branch_prompt = build_clean_branch_prompt(
        &state,
        prior,
        &user_msg.content,
        cfg.agent_mode,
        &cfg.workspace_dir,
        modifier,
    );
    let attach_paths = extract_attachment_paths(user_msg.attachments_json.as_deref());

    let res = state
        .browser
        .send_prompt_with_auto_heal(
            &state,
            &chat_id,
            &stream_msg_id,
            None,
            &branch_prompt,
            &attach_paths,
            "clean_branch",
        )
        .await?;

    persist_and_continue_react(state, &chat_id, stream_msg_id, res, None).await
}

/// Edits an existing user message and reverts/regenerates from that point (Tier 2 In-Place -> Tier 3 Clean-Branch).
pub async fn edit_and_resend_turn(
    state: Arc<AppState>,
    chat_id: String,
    user_message_id: String,
    new_prompt: String,
) -> Result<()> {
    let trimmed = new_prompt.trim().to_string();
    if trimmed.is_empty() {
        anyhow::bail!("Edited prompt cannot be empty");
    }
    state.db.update_message_content(&user_message_id, &trimmed)?;
    retry_message_turn(
        state,
        chat_id,
        user_message_id,
        "try_again".to_string(),
        None,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_tool_calls_raw_and_fenced() {
        let reply = r#"
Let me inspect the Cargo.toml and src directory first.

```xml
<tool_call>
{"tool": "read_file", "args": {"path": "Cargo.toml"}}
</tool_call>
```

And also list files:
<tool_call>
{"tool": "list_dir", "args": {"path": "src"}}
</tool_call>
"#;
        let calls = parse_tool_calls(reply);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tool, "read_file");
        assert_eq!(calls[0].args["path"], "Cargo.toml");
        assert_eq!(calls[1].tool, "list_dir");
    }
}

/// Gemini's generic failure replies, which are not real answers.
pub fn is_gemini_service_error(reply: &str) -> bool {
    let t = reply.trim().to_lowercase();
    t.len() < 220
        && ["i encountered an error doing what you asked", "something went wrong", "i'm having a hard time fulfilling your request", "an internal error has occurred", "i seem to be encountering an error"]
            .iter()
            .any(|p| t.contains(p))
}

#[cfg(test)]
mod service_error_tests {
    #[test]
    fn detects_gemini_errors() {
        assert!(super::is_gemini_service_error("I encountered an error doing what you asked. Could you try again?"));
        assert!(!super::is_gemini_service_error("Done: the build passes."));
    }
}
