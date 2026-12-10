use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use tokio::process::Command;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub tool: String,
    pub success: bool,
    pub output: String,
    pub diff: Option<String>,
}

/// Resolves a relative path safely inside the workspace root, blocking `..` escapes.
pub fn resolve_sandboxed_path(workspace: &Path, requested: &str) -> Result<PathBuf> {
    let canon_root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let req_path = Path::new(requested);

    let candidate = if req_path.is_absolute() {
        req_path.to_path_buf()
    } else {
        canon_root.join(req_path)
    };

    // Normalize lexical '..' components before checking prefix
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }

    if !normalized.starts_with(&canon_root) {
        return Err(anyhow!(
            "Path '{}' escapes workspace root '{}'",
            requested,
            canon_root.display()
        ));
    }

    Ok(normalized)
}

fn build_unified_preview_diff(path_label: &str, old_str: &str, new_str: &str) -> String {
    let mut out = format!("--- a/{path_label}\n+++ b/{path_label}\n@@ edit @@\n");
    for line in old_str.lines() {
        out.push_str(&format!("-{line}\n"));
    }
    for line in new_str.lines() {
        out.push_str(&format!("+{line}\n"));
    }
    out
}

pub async fn execute_tool(
    workspace: &Path,
    call: &ToolCall,
    allow_shell: bool,
) -> ToolOutput {
    let res: Result<(String, Option<String>)> = async {
        match call.tool.as_str() {
            "read_file" => {
                let path_str = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
                let target = resolve_sandboxed_path(workspace, path_str)?;
                let content = tokio::fs::read_to_string(&target)
                    .await
                    .with_context(|| format!("Failed to read {}", path_str))?;

                let start_line = call
                    .args
                    .get("start_line")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .max(1) as usize;
                let max_lines = call
                    .args
                    .get("max_lines")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(250) as usize;

                let numbered: Vec<String> = content
                    .lines()
                    .enumerate()
                    .skip(start_line - 1)
                    .take(max_lines)
                    .map(|(idx, line)| format!("{:>4} | {}", idx + 1, line))
                    .collect();

                Ok((numbered.join("\n"), None))
            }

            "write_file" => {
                let path_str = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
                let content = call
                    .args
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'content' argument"))?;

                let target = resolve_sandboxed_path(workspace, path_str)?;
                let previous = tokio::fs::read_to_string(&target).await.unwrap_or_default();
                if let Some(parent) = target.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(&target, content).await?;
                let diff = build_unified_preview_diff(path_str, &previous, content);
                Ok((
                    format!("Wrote {} bytes to {}", content.len(), path_str),
                    Some(diff),
                ))
            }

            "edit_file" | "search_replace" => {
                let path_str = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
                let old_text = call
                    .args
                    .get("old_text")
                    .or_else(|| call.args.get("search"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'old_text' / 'search' argument"))?;
                let new_text = call
                    .args
                    .get("new_text")
                    .or_else(|| call.args.get("replace"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'new_text' / 'replace' argument"))?;

                let target = resolve_sandboxed_path(workspace, path_str)?;
                let content = tokio::fs::read_to_string(&target)
                    .await
                    .with_context(|| format!("Failed to read {}", path_str))?;

                let pair = crate::agent::harvester::PatchPair {
                    find: old_text.to_string(),
                    replace: new_text.to_string(),
                };
                let (updated, _) = crate::agent::harvester::apply_patches_to_text(&content, &[pair])
                    .map_err(|_| {
                        anyhow!(
                            "'old_text' did not match uniquely in {}. Read the file first to verify exact lines.",
                            path_str
                        )
                    })?;

                tokio::fs::write(&target, &updated).await?;
                let diff = build_unified_preview_diff(path_str, old_text, new_text);
                Ok((format!("Applied surgical edit to {}", path_str), Some(diff)))
            }

            t if crate::agent::power_tools::is_power_tool(t) => {
                Ok((crate::agent::power_tools::execute(workspace, t, &call.args).await?, None))
            }
            "apply_patch" => {
                let patch = call
                    .args
                    .get("patch")
                    .or_else(|| call.args.get("input"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'patch' argument"))?;
                let out = crate::agent::cline_tools::apply_patch(workspace, patch, |w, p| resolve_sandboxed_path(w, p)).await?;
                Ok((out, None))
            }
            "skills" => {
                let name = call
                    .args
                    .get("skill")
                    .or_else(|| call.args.get("name"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'skill' argument"))?;
                Ok((crate::agent::cline_tools::load_skill(workspace, name)?, None))
            }
            "multi_edit" => {
                let path_str = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'path' argument"))?;
                let edits_arr = call
                    .args
                    .get("edits")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| anyhow!("Missing 'edits' array argument"))?;

                let target = resolve_sandboxed_path(workspace, path_str)?;
                let content = tokio::fs::read_to_string(&target)
                    .await
                    .with_context(|| format!("Failed to read {}", path_str))?;

                let mut patches = Vec::new();
                for item in edits_arr {
                    let old_t = item
                        .get("old_text")
                        .or_else(|| item.get("search"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow!("Each edit requires 'old_text'"))?;
                    let new_t = item
                        .get("new_text")
                        .or_else(|| item.get("replace"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow!("Each edit requires 'new_text'"))?;
                    patches.push(crate::agent::harvester::PatchPair {
                        find: old_t.to_string(),
                        replace: new_t.to_string(),
                    });
                }

                let (updated, count) =
                    crate::agent::harvester::apply_patches_to_text(&content, &patches)?;
                tokio::fs::write(&target, &updated).await?;
                let diff = build_unified_preview_diff(path_str, &content, &updated);
                Ok((
                    format!("Applied {count} edits atomically to {path_str}"),
                    Some(diff),
                ))
            }

            "glob_files" => {
                let query = call
                    .args
                    .get("pattern")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim_matches('*')
                    .to_lowercase();
                let root = resolve_sandboxed_path(workspace, ".")?;
                let mut matches = Vec::new();
                for entry in WalkDir::new(&root)
                    .max_depth(6)
                    .into_iter()
                    .filter_entry(|e| {
                        let n = e.file_name().to_string_lossy();
                        !matches!(n.as_ref(), ".git" | "target" | "node_modules" | "dist" | ".next" | ".venv")
                    })
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let rel = entry
                        .path()
                        .strip_prefix(&root)
                        .unwrap_or(entry.path())
                        .display()
                        .to_string()
                        .replace('\\', "/");
                    if query.is_empty() || rel.to_lowercase().contains(&query) {
                        matches.push(rel);
                        if matches.len() >= 250 {
                            break;
                        }
                    }
                }
                matches.sort();
                Ok((
                    if matches.is_empty() {
                        "No matching files.".into()
                    } else {
                        matches.join("\n")
                    },
                    None,
                ))
            }

            "list_dir" => {
                let rel = call
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or(".");
                let max_depth = call
                    .args
                    .get("max_depth")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3) as usize;
                let target = resolve_sandboxed_path(workspace, rel)?;
                let mut entries = Vec::new();

                for entry in WalkDir::new(&target)
                    .max_depth(max_depth)
                    .into_iter()
                    .filter_entry(|e| {
                        let name = e.file_name().to_string_lossy();
                        name != ".git" && name != "target" && name != "node_modules"
                    })
                    .flatten()
                {
                    if entry.path() == target {
                        continue;
                    }
                    let rel_disp = entry
                        .path()
                        .strip_prefix(&target)
                        .unwrap_or(entry.path())
                        .display()
                        .to_string();
                    let suffix = if entry.file_type().is_dir() { "/" } else { "" };
                    entries.push(format!("{}{}", rel_disp, suffix));
                    if entries.len() >= 300 {
                        break;
                    }
                }
                entries.sort();
                Ok((entries.join("\n"), None))
            }

            "grep_search" => {
                let pattern = call
                    .args
                    .get("pattern")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'pattern' argument"))?;
                let re = Regex::new(pattern)
                    .with_context(|| format!("Invalid regex '{}'", pattern))?;
                let root = resolve_sandboxed_path(workspace, ".")?;
                let mut hits = Vec::new();

                for entry in WalkDir::new(&root)
                    .max_depth(6)
                    .into_iter()
                    .filter_entry(|e| {
                        let n = e.file_name().to_string_lossy();
                        n != ".git" && n != "target" && n != "node_modules"
                    })
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    if let Ok(text) = std::fs::read_to_string(entry.path()) {
                        let rel = entry
                            .path()
                            .strip_prefix(&root)
                            .unwrap_or(entry.path())
                            .display()
                            .to_string();
                        for (idx, line) in text.lines().enumerate() {
                            if re.is_match(line) {
                                hits.push(format!("{}:{}: {}", rel, idx + 1, line.trim()));
                                if hits.len() >= 120 {
                                    break;
                                }
                            }
                        }
                    }
                    if hits.len() >= 120 {
                        break;
                    }
                }

                if hits.is_empty() {
                    Ok(("No matches found.".into(), None))
                } else {
                    Ok((hits.join("\n"), None))
                }
            }

            "run_command" => {
                if !allow_shell {
                    return Err(anyhow!(
                        "Shell command execution is currently disabled in UI safety toggle."
                    ));
                }
                let cmd_str = call
                    .args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'command' argument"))?;
                if let Some(why) = crate::agent::cline_tools::command_guard(cmd_str) {
                    return Err(anyhow!("Blocked: this command {why}. Use a safer command, or ask the user with ask_question."));
                }

                let timeout = call
                    .args
                    .get("timeout_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(120)
                    .clamp(5, 1800);
                let cwd = match call.args.get("cwd").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                    Some(sub) => resolve_sandboxed_path(workspace, sub)?,
                    None => workspace.to_path_buf(),
                };
                let mut res = crate::agent::runner::run_logged_command(
                    None,
                    None,
                    &cwd,
                    cmd_str,
                    timeout,
                )
                .await?;
                res.output = crate::agent::ops::scrub(&res.output, &crate::agent::ops::project_env(workspace));
                let mut combined = format!(
                    "Exit code: {}{}\n",
                    res.exit_code,
                    if res.timed_out { " (TIMED OUT)" } else { "" }
                );
                if !res.output.trim().is_empty() {
                    combined.push_str(&res.output);
                }
                Ok((combined, None))
            }

            "git_status" => {
                let res = crate::agent::runner::run_logged_command(
                    None,
                    None,
                    workspace,
                    "git status --short --branch",
                    20,
                )
                .await?;
                Ok((res.output, None))
            }

            "git_diff" => {
                let staged = call
                    .args
                    .get("staged")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let cmd = if staged { "git diff --staged" } else { "git diff" };
                let res =
                    crate::agent::runner::run_logged_command(None, None, workspace, cmd, 25).await?;
                Ok((
                    if res.output.trim().is_empty() {
                        "(no diff)".into()
                    } else {
                        res.output
                    },
                    None,
                ))
            }

            "git_commit" => {
                if !allow_shell {
                    return Err(anyhow!("Shell / Git write tools are disabled in UI toggle."));
                }
                let msg = call
                    .args
                    .get("message")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing 'message' argument"))?;
                let _ = crate::agent::runner::run_logged_command(
                    None,
                    None,
                    workspace,
                    "git add -A",
                    25,
                )
                .await?;
                let out = Command::new("git")
                    .args(["commit", "-m", msg])
                    .current_dir(workspace)
                    .env("PATH", crate::agent::runner::enriched_env_path())
                    .output()
                    .await?;
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout).trim(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                if !out.status.success() {
                    return Err(anyhow!("git commit failed: {}", text.trim()));
                }
                Ok((text.trim().to_string(), None))
            }

            "git_pull" => {
                if !allow_shell {
                    return Err(anyhow!("Shell / Git write tools are disabled in UI toggle."));
                }
                let res = crate::agent::runner::run_logged_command(
                    None,
                    None,
                    workspace,
                    "git pull --rebase",
                    60,
                )
                .await?;
                if !res.success {
                    return Err(anyhow!("git pull failed:\n{}", res.output));
                }
                Ok((res.output, None))
            }

            "git_push" => {
                if !allow_shell {
                    return Err(anyhow!("Shell / Git write tools are disabled in UI toggle."));
                }
                let res = crate::agent::runner::run_logged_command(
                    None,
                    None,
                    workspace,
                    "git push -u origin HEAD",
                    60,
                )
                .await?;
                if !res.success {
                    return Err(anyhow!("git push failed:\n{}", res.output));
                }
                Ok((res.output, None))
            }

            unknown => Err(anyhow!("Unknown tool '{}'", unknown)),
        }
    }
    .await;

    match res {
        Ok((output, diff)) => ToolOutput {
            tool: call.tool.clone(),
            success: true,
            output,
            diff,
        },
        Err(e) => ToolOutput {
            tool: call.tool.clone(),
            success: false,
            output: format!("Error: {}", e),
            diff: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_workspace_tools_and_sandbox() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Write file
        let write_call = ToolCall {
            tool: "write_file".into(),
            args: json!({
                "path": "src/hello.rs",
                "content": "fn main() {\n    println!(\"old\");\n}\n"
            }),
        };
        let out = execute_tool(root, &write_call, false).await;
        assert!(out.success);

        // Edit file
        let edit_call = ToolCall {
            tool: "edit_file".into(),
            args: json!({
                "path": "src/hello.rs",
                "old_text": "println!(\"old\");",
                "new_text": "println!(\"new\");"
            }),
        };
        let edit_out = execute_tool(root, &edit_call, false).await;
        assert!(edit_out.success);
        assert!(edit_out.diff.unwrap().contains("+println!(\"new\");"));

        // Grep search
        let grep_call = ToolCall {
            tool: "grep_search".into(),
            args: json!({ "pattern": "println" }),
        };
        let grep_out = execute_tool(root, &grep_call, false).await;
        assert!(grep_out.success);
        assert!(grep_out.output.contains("hello.rs:2:"));

        // Sandbox escape check
        let escape_call = ToolCall {
            tool: "read_file".into(),
            args: json!({ "path": "../../etc/passwd" }),
        };
        let esc_out = execute_tool(root, &escape_call, false).await;
        assert!(!esc_out.success);
        assert!(esc_out.output.contains("escapes workspace root"));
    }
}
