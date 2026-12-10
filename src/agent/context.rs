use regex::Regex;
use std::path::Path;
use walkdir::WalkDir;

use crate::db::{ChatMessage, ChatSession};

/// Soft token ceiling for a single Gemini web thread before automatic compaction triggers
/// so browser DOM rendering and model attention stay razor-sharp across 30+ file builds.
pub const AUTO_COMPACT_TOKEN_THRESHOLD: usize = 28_000;

pub fn estimate_tokens_str(s: &str) -> usize {
    // ~4 chars per token heuristic
    (s.len() + 3) / 4
}

pub fn estimate_active_thread_tokens(chat: &ChatSession, uncompacted_msgs: &[ChatMessage]) -> usize {
    let summary_tokens = chat
        .compacted_summary
        .as_deref()
        .map(estimate_tokens_str)
        .unwrap_or(0);
    let msg_tokens: usize = uncompacted_msgs
        .iter()
        .map(|m| estimate_tokens_str(&m.content) + 12)
        .sum();
    summary_tokens + msg_tokens
}

/// Extracts key public symbols/exports from a source file so Gemini sees exact cross-file interfaces
/// without pasting entire files into every prompt.
pub fn extract_file_signatures(rel_path: &str, content: &str, max_sigs: usize) -> Vec<String> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let pattern = match ext.as_str() {
        "rs" => Some(r"^\s*pub\s+(?:async\s+)?(?:fn|struct|enum|trait|type|mod|const)\s+[A-Za-z0-9_]+[^\n{;]*"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" => Some(
            r"^\s*export\s+(?:default\s+)?(?:async\s+)?(?:function|class|interface|type|const|enum)\s+[A-Za-z0-9_$]+[^\n{;=]*",
        ),
        "py" => Some(r"^\s*(?:async\s+def|def|class)\s+[A-Za-z0-9_]+[^\n:]*"),
        "go" => Some(r"^\s*(?:func|type)\s+(?:\([^)]+\)\s*)?[A-Z][A-Za-z0-9_]*[^\n{]*"),
        _ => None,
    };

    let Some(pat) = pattern else {
        return Vec::new();
    };
    let Ok(re) = Regex::new(pat) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for line in content.lines() {
        if let Some(m) = re.find(line) {
            let sig = m.as_str().trim().trim_end_matches('{').trim();
            if !sig.is_empty() {
                let clipped: String = sig.chars().take(96).collect();
                out.push(clipped);
                if out.len() >= max_sigs {
                    break;
                }
            }
        }
    }
    out
}

/// Builds a compact, symbol-aware Repo Map of `workspace` bounded to `max_chars`.
pub fn build_repo_map(workspace: &Path, max_chars: usize) -> String {
    if !workspace.exists() {
        return "(workspace folder does not exist yet — will be created)".to_string();
    }

    let mut files: Vec<(String, usize, Vec<String>)> = Vec::new();
    for entry in WalkDir::new(workspace)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                ".git"
                    | "node_modules"
                    | "target"
                    | "dist"
                    | "build"
                    | ".next"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".ui-scout"
                    | ".DS_Store"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(workspace)
            .unwrap_or(entry.path())
            .display()
            .to_string()
            .replace('\\', "/");
        if rel.starts_with('.') && rel != ".env.example" {
            continue;
        }
        let (lines_count, sigs) = match std::fs::read_to_string(entry.path()) {
            Ok(txt) => {
                let lc = txt.lines().count();
                let s = extract_file_signatures(&rel, &txt, 6);
                (lc, s)
            }
            Err(_) => {
                let sz = entry.metadata().map(|m| m.len() as usize).unwrap_or(0);
                (sz, Vec::new())
            }
        };
        files.push((rel, lines_count, sigs));
        if files.len() >= 120 {
            break;
        }
    }

    if files.is_empty() {
        return "(empty project folder)".to_string();
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    for (rel, lc, sigs) in &files {
        let mut entry_str = format!("- `{rel}` ({lc} lines)");
        if !sigs.is_empty() {
            entry_str.push_str(": ");
            entry_str.push_str(&sigs.join(" | "));
        }
        entry_str.push('\n');
        if out.len() + entry_str.len() > max_chars {
            out.push_str(&format!("... (+{} more files)\n", files.len()));
            break;
        }
        out.push_str(&entry_str);
    }
    out
}

/// Builds a high-density, epistemic-stance-preserving Compaction Ledger (inspired by Hermes Agent & OpenCode).
/// Preserves exact user goals, live on-disk file interfaces, verified build/test outcomes, and unverified hypotheses.
pub fn build_compacted_ledger(
    chat: &ChatSession,
    all_messages: &[ChatMessage],
    workspace: &Path,
) -> String {
    let user_requests: Vec<String> = all_messages
        .iter()
        .filter(|m| m.role == "user")
        .map(|m| {
            let clean: String = m.content.chars().take(600).collect();
            format!("- {}", clean.replace('\n', " "))
        })
        .collect();

    let kept_requests = if user_requests.len() <= 6 {
        user_requests.join("\n")
    } else {
        let mut head = user_requests[..2].to_vec();
        head.push(format!("  ... ({} intermediate turns compacted) ...", user_requests.len() - 5));
        head.extend_from_slice(&user_requests[user_requests.len() - 3..]);
        head.join("\n")
    };

    let recent_tools: Vec<String> = all_messages
        .iter()
        .rev()
        .filter(|m| m.role == "tool")
        .take(5)
        .map(|m| {
            let first_line = m.content.lines().next().unwrap_or("").trim();
            format!("- {}", first_line.chars().take(160).collect::<String>())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    // Extract any explicit uncertainty / hypothesis lines from the last assistant message
    let mut hypotheses = Vec::new();
    if let Some(last_asst) = all_messages.iter().rev().find(|m| m.role == "assistant") {
        for line in last_asst.content.lines() {
            let lower = line.to_lowercase();
            if lower.contains("todo")
                || lower.contains("suspect")
                || lower.contains("might be")
                || lower.contains("unverified")
                || lower.contains("next step")
            {
                let trimmed = line.trim();
                if !trimmed.is_empty() && trimmed.len() < 180 {
                    hypotheses.push(format!("- UNVERIFIED: {trimmed}"));
                    if hypotheses.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }
    if hypotheses.is_empty() {
        hypotheses.push("- None.".to_string());
    }

    let repo_map = build_repo_map(workspace, 4200);

    format!(
        r#"# Project Context Summary — {title}
Workspace Path: `{ws}`

## 1. User Goals & Prompt Timeline
{requests}

## 2. Live Workspace File & Interface Ledger (Ground Truth on Disk)
{repo_map}
## 3. Recent Tool & Build Telemetry
{tools}

## 4. Unverified / Working Hypotheses
{hypotheses}
"#,
        title = chat.title,
        ws = workspace.display(),
        requests = if kept_requests.is_empty() {
            "- (none yet)".into()
        } else {
            kept_requests
        },
        repo_map = repo_map,
        tools = if recent_tools.is_empty() {
            "- (no tool runs yet)".into()
        } else {
            recent_tools.join("\n")
        },
        hypotheses = hypotheses.join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_repo_map_and_signature_extraction() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Engine {\n    pub port: u16,\n}\npub async fn start_engine() -> bool { true }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/ui.tsx"),
            "export interface BoardProps { title: string }\nexport default function Board() { return null; }\n",
        )
        .unwrap();

        let map = build_repo_map(dir.path(), 2000);
        assert!(map.contains("`src/lib.rs`"));
        assert!(map.contains("pub struct Engine"));
        assert!(map.contains("pub async fn start_engine()"));
        assert!(map.contains("export default function Board()"));
    }
}
