//! "Did it actually work?" — looks at the running result, not just exit codes.
//!
//! Web apps: the verifier already saves a headless-Chrome screenshot of the live page.
//! Desktop GUI apps (Electron, Tauri/egui/iced/bevy/winit/slint, SwiftUI/AppKit, pygame/tkinter/Qt):
//! the app is launched in the background, the screen is captured with macOS `screencapture`, then
//! the app is closed. The screenshot plus the user's original request go to Gemini, which answers
//! whether the result matches; its problems become repair input.

use crate::state::AppState;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

/// Maps the verifier's `/api/attachments/<name>?t=...` preview URL back to the PNG on disk.
pub fn screenshot_path_from_url(state: &AppState, url: &str) -> Option<PathBuf> {
    let name = url.strip_prefix("/api/attachments/")?.split('?').next()?;
    if name.contains('/') || name.contains("..") {
        return None;
    }
    let p = state.data_dir.join("attachments").join(name);
    p.is_file().then_some(p)
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn any_source_contains(workspace: &Path, exts: &[&str], needles: &[&str]) -> Option<PathBuf> {
    for entry in walkdir::WalkDir::new(workspace)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(n.as_ref(), "node_modules" | "target" | ".git" | "dist" | "build" | ".venv" | "venv")
        })
        .flatten()
    {
        let p = entry.path();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if entry.file_type().is_file() && exts.contains(&ext) {
            let body = read(p);
            if needles.iter().any(|n| body.contains(n)) {
                return Some(p.to_path_buf());
            }
        }
    }
    None
}

/// The command that launches this project as a desktop GUI app, if it is one.
pub fn desktop_launch_command(workspace: &Path) -> Option<String> {
    let pkg = read(&workspace.join("package.json"));
    if pkg.contains("\"electron\"") {
        return Some("npx --yes electron .".into());
    }
    let cargo = read(&workspace.join("Cargo.toml"));
    if ["tauri", "eframe", "egui", "iced", "bevy", "winit", "slint", "macroquad", "gpui", "druid"]
        .iter()
        .any(|c| Regex::new(&format!(r"(?m)^\s*{c}\s*=")).map(|r| r.is_match(&cargo)).unwrap_or(false))
    {
        return Some("cargo run".into());
    }
    if workspace.join("src-tauri/Cargo.toml").is_file() {
        return Some("cargo run --manifest-path src-tauri/Cargo.toml".into());
    }
    if workspace.join("Package.swift").is_file()
        && any_source_contains(workspace, &["swift"], &["import SwiftUI", "import AppKit"]).is_some()
    {
        return Some("swift run".into());
    }
    if let Some(entry) = any_source_contains(
        workspace,
        &["py"],
        &["import pygame", "import tkinter", "from tkinter", "PyQt", "PySide", "import arcade", "import pyglet"],
    ) {
        let rel = entry.strip_prefix(workspace).ok()?.display().to_string();
        let main = ["main.py", "app.py", "game.py"].iter().find(|m| workspace.join(m).is_file()).map(|m| m.to_string());
        return Some(format!("python3 {}", main.unwrap_or(rel)));
    }
    None
}

/// Launches a desktop app, waits for its window, captures the screen, then closes the app.
/// Returns the screenshot path and the app's early output.
pub async fn capture_desktop_app(state: &Arc<AppState>, workspace: &Path, cmd: &str) -> Option<(PathBuf, String)> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let shot = state
        .data_dir
        .join("attachments")
        .join(format!("desktop_{}.png", uuid::Uuid::new_v4().simple()));
    let _ = std::fs::create_dir_all(shot.parent()?);

    let (sh, flag) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    let mut command = Command::new(sh);
    command
        .args([flag, cmd])
        .current_dir(workspace)
        .env("PATH", crate::agent::runner::enriched_env_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().ok()?;
    let pid = child.id();

    // Compiling (cargo/swift) can take a while before the window shows: wait up to 3 min for it,
    // bailing out early if the process dies.
    let mut waited = Duration::ZERO;
    let settle = if cmd.starts_with("cargo") || cmd.starts_with("swift") { Duration::from_secs(180) } else { Duration::from_secs(10) };
    let mut exited = None;
    while waited < settle {
        if let Ok(Some(status)) = child.try_wait() {
            exited = Some(status);
            break;
        }
        // Once the build is done the binary is running: give its window a few seconds.
        if waited >= Duration::from_secs(8) && cmd.starts_with("cargo") && !cargo_still_compiling(pid) {
            tokio::time::sleep(Duration::from_secs(4)).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        waited += Duration::from_millis(500);
    }

    let mut log = String::new();
    if exited.is_none() {
        let _ = Command::new("screencapture").args(["-x", "-o"]).arg(&shot).status().await;
    }
    if let Some(p) = pid {
        #[cfg(unix)]
        let _ = std::process::Command::new("kill").args(["-TERM", &format!("-{p}")]).status();
        #[cfg(windows)]
        let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &p.to_string()]).status();
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    let _ = child.start_kill();
    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), child.wait_with_output()).await {
        log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    if let Some(status) = exited {
        log = format!("The app exited before showing a window ({status}).\n{log}");
        return Some((PathBuf::new(), log));
    }
    shot.is_file().then_some((shot, log))
}

/// True while `cargo` (the process group leader) still has a `rustc` child compiling.
fn cargo_still_compiling(pid: Option<u32>) -> bool {
    let Some(p) = pid else { return false };
    std::process::Command::new("pgrep")
        .args(["-g", &p.to_string(), "rustc"])
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false)
}

/// Asks Gemini to compare the screenshot against the user's request.
/// `Some(problems)`: empty means it looks right. `None`: the check could not run.
pub async fn judge_screenshot(
    state: &Arc<AppState>,
    chat_id: &str,
    thread_url: Option<&str>,
    user_request: &str,
    shot: &Path,
    what: &str,
) -> Option<Vec<String>> {
    let prompt = format!(
        r#"The attached image is a real screenshot of the {what} you just built, captured right now while it runs.
The user's request was:
"""
{user_request}
"""
Look at the screenshot critically, like a demanding user. Is anything broken or clearly not what was asked? Check: blank or partly blank screen, error messages or overlays, unstyled/raw HTML look, overlapping or cut-off elements, missing main features from the request, placeholder text, unreadable contrast.
Ignore small taste differences. Reply with ONLY one line:
VISUAL_OK
or
VISUAL_PROBLEMS: problem 1 | problem 2 | problem 3"#
    );
    let sid = format!("subagent_{}", uuid::Uuid::new_v4());
    let res = state
        .browser
        .send_prompt_with_auto_heal(
            state,
            chat_id,
            &sid,
            thread_url,
            &prompt,
            &[shot.display().to_string()],
            "visual_check",
        )
        .await
        .ok()?;
    Some(parse_verdict(&res.markdown))
}

pub fn parse_verdict(reply: &str) -> Vec<String> {
    let text = reply.trim();
    if let Some(idx) = text.find("VISUAL_PROBLEMS:") {
        let rest = &text[idx + "VISUAL_PROBLEMS:".len()..];
        let line = rest.lines().next().unwrap_or("");
        return line
            .split('|')
            .map(|s| s.trim().trim_matches('`').to_string())
            .filter(|s| !s.is_empty())
            .take(8)
            .collect();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verdicts() {
        assert!(parse_verdict("VISUAL_OK").is_empty());
        assert_eq!(
            parse_verdict("Sure.\nVISUAL_PROBLEMS: blank canvas | HUD overlaps title\n"),
            vec!["blank canvas".to_string(), "HUD overlaps title".to_string()]
        );
    }

    #[test]
    fn detects_desktop_projects() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[dependencies]\neframe = \"0.33\"\n").unwrap();
        assert_eq!(desktop_launch_command(dir.path()).as_deref(), Some("cargo run"));
        let web = tempfile::tempdir().unwrap();
        std::fs::write(web.path().join("package.json"), "{\"dependencies\":{\"react\":\"19\"}}").unwrap();
        assert_eq!(desktop_launch_command(web.path()), None);
    }
}
