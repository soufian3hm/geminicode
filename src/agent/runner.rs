use anyhow::{anyhow, Result};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::state::{AppState, ManagedServerProcess, RunningServerInfo, UiEvent};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    WebNode,
    NodeCli,
    StaticWeb,
    RustServer,
    RustBinOrLib,
    PythonServer,
    PythonScript,
    GoApp,
    SwiftPackage,
    Generic,
}

#[derive(Debug, Clone)]
pub struct ProjectBuildPlan {
    pub kind: ProjectKind,
    pub required_bins: Vec<String>,
    pub install_cmd: Option<String>,
    pub check_or_build_cmd: Option<String>,
    pub test_cmd: Option<String>,
    pub serve_cmd_template: Option<String>, // `{port}` placeholder replaced with free port
    pub run_once_cmd: Option<String>,
    pub default_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: String,
    pub exit_code: i32,
    pub success: bool,
    pub timed_out: bool,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationOutcome {
    pub passed: bool,
    pub kind: ProjectKind,
    pub preview_url: Option<String>,
    pub preview_port: Option<u16>,
    pub preview_image_url: Option<String>,
    pub summary: String,
    pub diagnostics: String,
    pub offending_file_excerpt: Option<String>,
}

/// Builds an enriched `PATH` covering Homebrew, Rustup, Cargo, Bun, Volta, Pyenv, NVM/fnm, and local bins
/// so commands succeed even when GeminiCode is launched from Finder/Dock with a minimal macOS GUI environment.
pub fn enriched_env_path() -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".bun/bin"));
        dirs.push(home.join(".volta/bin"));
        dirs.push(home.join(".pyenv/shims"));
        // Probe NVM node versions (pick newest installed if present)
        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(entries) = std::fs::read_dir(&nvm_versions) {
            let mut versions: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.exists())
                .collect();
            versions.sort();
            versions.reverse();
            dirs.extend(versions.into_iter().take(2));
        }
    }
    dirs.push(PathBuf::from("/opt/homebrew/opt/rustup/bin"));
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/opt/homebrew/sbin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.push(PathBuf::from("/usr/bin"));
    dirs.push(PathBuf::from("/bin"));
    dirs.push(PathBuf::from("/usr/sbin"));
    dirs.push(PathBuf::from("/sbin"));

    let existing = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut parts: Vec<String> = dirs
        .into_iter()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .collect();
    if !existing.is_empty() {
        parts.push(existing);
    }
    parts.join(sep)
}

pub fn binary_exists(bin_name: &str) -> bool {
    let path_str = enriched_env_path();
    let sep = if cfg!(windows) { ';' } else { ':' };
    for dir in path_str.split(sep) {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(bin_name);
        if candidate.is_file() {
            return true;
        }
        if cfg!(windows) {
            for ext in [".exe", ".cmd", ".bat"] {
                if Path::new(dir).join(format!("{bin_name}{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

pub fn find_free_port(preferred: u16) -> u16 {
    for p in preferred..(preferred.saturating_add(80)) {
        if p == 3847 || (9229..=9250).contains(&p) {
            continue; // Never collide with GeminiCode HTTP server or Chrome CDP ports
        }
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(4173)
}

pub async fn wait_for_port_open(port: u16, max_wait_ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(max_wait_ms);
    while tokio::time::Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(180)).await;
    }
    false
}

fn load_safe_dotenv(workspace: &Path) -> HashMap<String, String> {
    let mut env_map = HashMap::new();
    let protected = ["PATH", "HOME", "SHELL", "USER", "NODE_OPTIONS"];
    for fname in [".env", ".env.local"] {
        let p = workspace.join(fname);
        if let Ok(txt) = std::fs::read_to_string(&p) {
            for line in txt.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let stripped = trimmed.strip_prefix("export ").unwrap_or(trimmed);
                if let Some((k, v)) = stripped.split_once('=') {
                    let key = k.trim();
                    if protected.contains(&key) || key.is_empty() {
                        continue;
                    }
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    env_map.insert(key.to_string(), val.to_string());
                }
            }
        }
    }
    env_map
}

fn kill_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .status();
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).status();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status();
    }
}

/// Runs a shell command inside `workspace` with enriched PATH, `.env` loading, process-group isolation,
/// live `TerminalLine` streaming to the UI, and bounded ring output.
pub async fn run_logged_command(
    state: Option<&Arc<AppState>>,
    chat_id: Option<&str>,
    workspace: &Path,
    cmd_str: &str,
    timeout_secs: u64,
) -> Result<CommandResult> {
    let shell = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    let mut cmd = Command::new(shell.0);
    cmd.arg(shell.1)
        .arg(cmd_str)
        .current_dir(workspace)
        .env("PATH", enriched_env_path())
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .env("BROWSER", "none")
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in load_safe_dotenv(workspace) {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    {
        unsafe {
            cmd.pre_exec(|| {
                libc_setpgid();
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let lines_buf: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pump = |reader: tokio::process::ChildStdout,
                buf: Arc<Mutex<Vec<String>>>,
                st: Option<Arc<AppState>>,
                cid: Option<String>,
                label: String| async move {
        let mut rdr = BufReader::new(reader).lines();
        while let Ok(Some(line)) = rdr.next_line().await {
            if let Some(ref s) = st {
                s.emit(UiEvent::TerminalLine {
                    chat_id: cid.clone(),
                    cmd: label.clone(),
                    line: line.clone(),
                });
            }
            let mut guard = buf.lock().await;
            guard.push(line);
            if guard.len() > 400 {
                guard.remove(0);
            }
        }
    };

    let pump_err = |reader: tokio::process::ChildStderr,
                    buf: Arc<Mutex<Vec<String>>>,
                    st: Option<Arc<AppState>>,
                    cid: Option<String>,
                    label: String| async move {
        let mut rdr = BufReader::new(reader).lines();
        while let Ok(Some(line)) = rdr.next_line().await {
            if let Some(ref s) = st {
                s.emit(UiEvent::TerminalLine {
                    chat_id: cid.clone(),
                    cmd: label.clone(),
                    line: line.clone(),
                });
            }
            let mut guard = buf.lock().await;
            guard.push(line);
            if guard.len() > 400 {
                guard.remove(0);
            }
        }
    };

    let t_out = tokio::spawn(pump(
        stdout,
        lines_buf.clone(),
        state.cloned(),
        chat_id.map(|s| s.to_string()),
        cmd_str.to_string(),
    ));
    let t_err = tokio::spawn(pump_err(
        stderr,
        lines_buf.clone(),
        state.cloned(),
        chat_id.map(|s| s.to_string()),
        cmd_str.to_string(),
    ));

    let wait_res = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await;
    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
        Ok(Err(_)) => (-1, false),
        Err(_) => {
            if pid > 0 {
                kill_process_tree(pid);
            }
            let _ = child.kill().await;
            (-1, true)
        }
    };

    let _ = tokio::time::timeout(Duration::from_millis(400), t_out).await;
    let _ = tokio::time::timeout(Duration::from_millis(400), t_err).await;

    let mut output = lines_buf.lock().await.join("\n");
    if output.len() > 14_000 {
        let keep_tail = &output[output.len() - 14_000..];
        output = format!("[... earlier output truncated ...]\n{keep_tail}");
    }

    Ok(CommandResult {
        command: cmd_str.to_string(),
        exit_code,
        success: exit_code == 0 && !timed_out,
        timed_out,
        output,
    })
}

#[cfg(unix)]
fn libc_setpgid() {
    extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    unsafe {
        let _ = setpgid(0, 0);
    }
}

/// Automatically installs a missing CLI toolchain if possible (via `npm install -g` or `brew install`).
pub async fn ensure_binary_available(
    state: &Arc<AppState>,
    chat_id: Option<&str>,
    workspace: &Path,
    bin_name: &str,
) -> Result<bool> {
    if binary_exists(bin_name) {
        return Ok(true);
    }

    let install_cmd = match bin_name {
        "pnpm" if binary_exists("npm") => Some("npm install -g pnpm"),
        "yarn" if binary_exists("npm") => Some("npm install -g yarn"),
        "node" | "npm" if binary_exists("brew") => Some("brew install node"),
        "bun" if binary_exists("brew") => Some("brew install oven-sh/bun/bun"),
        "uv" if binary_exists("brew") => Some("brew install uv"),
        "go" if binary_exists("brew") => Some("brew install go"),
        "python3" if binary_exists("brew") => Some("brew install python"),
        _ => None,
    };

    let Some(cmd) = install_cmd else {
        return Ok(false);
    };

    let res = run_logged_command(Some(state), chat_id, workspace, cmd, 240).await?;
    Ok(res.success && binary_exists(bin_name))
}

fn workspace_mentions_socket_server(workspace: &Path) -> bool {
    let server_re = Regex::new(
        r"(?i)\b(express|fastify|hono|koa|next|nuxt|vite|astro|http\.createServer|Bun\.serve|fastapi|uvicorn|flask|django|streamlit|gradio|http\.server|actix_web|axum|rocket|warp|tiny_http|http\.ListenAndServe|gin\.|fiber\.New)\b",
    )
    .unwrap();

    for entry in walkdir::WalkDir::new(workspace)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(n.as_ref(), ".git" | "node_modules" | "target" | "dist" | ".next" | ".venv")
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Ok(txt) = std::fs::read_to_string(entry.path()) {
            if server_re.is_match(&txt) {
                return true;
            }
        }
    }
    false
}

/// Inspects the actual files on disk to construct a zero-guesswork build, test, and run/serve plan.
pub fn detect_workspace_plan(workspace: &Path) -> ProjectBuildPlan {
    // 1. Node / TypeScript / Vite / Next.js / Fullstack JS
    let pkg_json_path = workspace.join("package.json");
    if pkg_json_path.is_file() {
        let pkg_raw = std::fs::read_to_string(&pkg_json_path).unwrap_or_default();
        let pkg: serde_json::Value = serde_json::from_str(&pkg_raw).unwrap_or_default();
        let scripts = pkg.get("scripts").and_then(|s| s.as_object());

        let pm = if workspace.join("pnpm-lock.yaml").exists() && binary_exists("pnpm") {
            "pnpm"
        } else if (workspace.join("bun.lock").exists() || workspace.join("bun.lockb").exists())
            && binary_exists("bun")
        {
            "bun"
        } else if workspace.join("yarn.lock").exists() && binary_exists("yarn") {
            "yarn"
        } else {
            "npm"
        };

        let has_script = |name: &str| -> bool {
            scripts
                .and_then(|s| s.get(name))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        };
        let script_val = |name: &str| -> String {
            scripts
                .and_then(|s| s.get(name))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };

        // Dependencies are pinned to the newest releases, so peer ranges of slower-moving plugins can
        // lag behind; npm's strict peer resolution would then abort the whole install (ERESOLVE).
        let peer_flag = if pm == "npm" { " --legacy-peer-deps" } else { "" };
        let install_cmd = if !workspace.join("node_modules").exists() {
            Some(format!("{pm} install{peer_flag}"))
        } else {
            Some(format!("{pm} install --prefer-offline{peer_flag}"))
        };

        let check_or_build_cmd = if has_script("build") {
            Some(format!("{pm} run build"))
        } else if has_script("typecheck") {
            Some(format!("{pm} run typecheck"))
        } else if workspace.join("tsconfig.json").exists() {
            Some("npx tsc --noEmit".to_string())
        } else {
            None
        };

        let test_cmd = if has_script("test") && !script_val("test").contains("no test specified") {
            // Only Jest understands --watchAll; Vitest/Mocha/node:test reject it. CI=1 (set for every
            // command) already makes Jest and Vitest run once and exit.
            let t = script_val("test");
            if t.contains("jest") && !t.contains("--watchAll") {
                Some(format!("{pm} test -- --watchAll=false"))
            } else {
                Some(format!("{pm} test"))
            }
        } else {
            None
        };

        let is_web = has_script("dev")
            || has_script("serve")
            || (has_script("start") && workspace_mentions_socket_server(workspace))
            || workspace.join("index.html").exists();

        if is_web {
            let dev_body = script_val("dev");
            let serve_template = if has_script("dev") {
                if dev_body.contains("vite") || dev_body.contains("astro") {
                    let sep = if pm == "npm" { " -- " } else { " " };
                    Some(format!("{pm} run dev{sep}--port {{port}} --host 127.0.0.1"))
                } else if dev_body.contains("next") {
                    let sep = if pm == "npm" { " -- " } else { " " };
                    Some(format!("{pm} run dev{sep}-p {{port}} -H 127.0.0.1"))
                } else {
                    Some(format!("{pm} run dev"))
                }
            } else if has_script("start") {
                Some(format!("{pm} start"))
            } else {
                Some("python3 -m http.server {port} --bind 127.0.0.1".to_string())
            };

            return ProjectBuildPlan {
                kind: ProjectKind::WebNode,
                required_bins: vec!["node".into(), pm.into()],
                install_cmd,
                check_or_build_cmd,
                test_cmd,
                serve_cmd_template: serve_template,
                run_once_cmd: None,
                default_port: 5173,
            };
        } else {
            let entry = pkg
                .get("main")
                .and_then(|v| v.as_str())
                .unwrap_or("index.js");
            let run_cmd = if has_script("start") {
                Some(format!("{pm} start"))
            } else if workspace.join(entry).exists() {
                Some(format!("node ./{entry}"))
            } else {
                None
            };
            return ProjectBuildPlan {
                kind: ProjectKind::NodeCli,
                required_bins: vec!["node".into(), pm.into()],
                install_cmd,
                check_or_build_cmd,
                test_cmd,
                serve_cmd_template: None,
                run_once_cmd: run_cmd,
                default_port: 3000,
            };
        }
    }

    // 2. Rust (Cargo.toml)
    if workspace.join("Cargo.toml").is_file() {
        let is_srv = workspace_mentions_socket_server(workspace);
        return ProjectBuildPlan {
            kind: if is_srv {
                ProjectKind::RustServer
            } else {
                ProjectKind::RustBinOrLib
            },
            required_bins: vec!["cargo".into()],
            install_cmd: None,
            check_or_build_cmd: Some("cargo build --color=never".into()),
            test_cmd: Some("cargo test --color=never".into()),
            serve_cmd_template: if is_srv {
                Some("cargo run --color=never".into())
            } else {
                None
            },
            run_once_cmd: None,
            default_port: 8080,
        };
    }

    // 3. Static HTML/CSS/JS site (index.html at root or public/index.html)
    if workspace.join("index.html").is_file() {
        return ProjectBuildPlan {
            kind: ProjectKind::StaticWeb,
            required_bins: vec!["python3".into()],
            install_cmd: None,
            check_or_build_cmd: None,
            test_cmd: None,
            serve_cmd_template: Some("python3 -m http.server {port} --bind 127.0.0.1".into()),
            run_once_cmd: None,
            default_port: 4173,
        };
    }

    // 4. Python (requirements.txt / pyproject.toml / app.py / main.py)
    let py_entry = ["app.py", "main.py", "server.py", "manage.py"]
        .into_iter()
        .find(|f| workspace.join(f).is_file());
    if workspace.join("requirements.txt").is_file()
        || workspace.join("pyproject.toml").is_file()
        || py_entry.is_some()
    {
        let is_srv = workspace_mentions_socket_server(workspace);
        let install_cmd = if workspace.join("requirements.txt").is_file() {
            Some("python3 -m venv .venv && ./.venv/bin/pip install -q -r requirements.txt".into())
        } else {
            None
        };
        let py_bin = if workspace.join("requirements.txt").is_file() {
            "./.venv/bin/python"
        } else {
            "python3"
        };
        let serve_cmd = if is_srv {
            let entry = py_entry.unwrap_or("app.py");
            let entry_stem = entry.trim_end_matches(".py");
            let content = std::fs::read_to_string(workspace.join(entry)).unwrap_or_default();
            if content.contains("FastAPI(") {
                Some(format!(
                    "{py_bin} -m uvicorn {entry_stem}:app --host 127.0.0.1 --port {{port}}"
                ))
            } else if content.contains("Flask(") {
                Some(format!(
                    "{py_bin} -m flask --app {entry_stem} run --host 127.0.0.1 --port {{port}}"
                ))
            } else {
                Some(format!("{py_bin} ./{entry}"))
            }
        } else {
            None
        };
        let run_once = if !is_srv {
            py_entry.map(|e| format!("{py_bin} ./{e}"))
        } else {
            None
        };
        return ProjectBuildPlan {
            kind: if is_srv {
                ProjectKind::PythonServer
            } else {
                ProjectKind::PythonScript
            },
            required_bins: vec!["python3".into()],
            install_cmd,
            check_or_build_cmd: Some("python3 -m compileall -q .".into()),
            test_cmd: None,
            serve_cmd_template: serve_cmd,
            run_once_cmd: run_once,
            default_port: 8000,
        };
    }

    // 5. Go (go.mod)
    if workspace.join("go.mod").is_file() {
        return ProjectBuildPlan {
            kind: ProjectKind::GoApp,
            required_bins: vec!["go".into()],
            install_cmd: None,
            check_or_build_cmd: Some("go build ./...".into()),
            test_cmd: Some("go test ./...".into()),
            serve_cmd_template: if workspace_mentions_socket_server(workspace) {
                Some("go run .".into())
            } else {
                None
            },
            run_once_cmd: None,
            default_port: 8080,
        };
    }

    // 6. Swift Package (Package.swift)
    if workspace.join("Package.swift").is_file() {
        return ProjectBuildPlan {
            kind: ProjectKind::SwiftPackage,
            required_bins: vec!["swift".into()],
            install_cmd: None,
            check_or_build_cmd: Some("swift build".into()),
            test_cmd: None,
            serve_cmd_template: None,
            run_once_cmd: None,
            default_port: 8080,
        };
    }

    ProjectBuildPlan {
        kind: ProjectKind::Generic,
        required_bins: Vec::new(),
        install_cmd: None,
        check_or_build_cmd: None,
        test_cmd: None,
        serve_cmd_template: None,
        run_once_cmd: None,
        default_port: 4173,
    }
}

pub async fn stop_project_server(state: &Arc<AppState>, workspace: &Path) -> bool {
    let key = workspace.display().to_string();
    let removed = state.running_servers.write().await.remove(&key);
    if let Some(mut proc) = removed {
        kill_process_tree(proc.info.pid);
        let _ = proc.child.kill().await;
        return true;
    }
    false
}

/// Starts (or restarts) a long-running dev/app server in the background, waits until it binds its TCP port
/// or prints a localhost URL, and keeps it running in `AppState::running_servers` so the user can inspect it!
pub async fn start_project_server(
    state: &Arc<AppState>,
    chat_id: Option<&str>,
    workspace: &Path,
    cmd_template: &str,
    preferred_port: u16,
) -> Result<RunningServerInfo> {
    stop_project_server(state, workspace).await;

    let port = find_free_port(preferred_port);
    let final_cmd = cmd_template.replace("{port}", &port.to_string());
    let shell = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };

    let mut cmd = Command::new(shell.0);
    cmd.arg(shell.1)
        .arg(&final_cmd)
        .current_dir(workspace)
        .env("PATH", enriched_env_path())
        .env("PORT", port.to_string())
        .env("HOST", "127.0.0.1")
        .env("BROWSER", "none")
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in load_safe_dotenv(workspace) {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    {
        unsafe {
            cmd.pre_exec(|| {
                libc_setpgid();
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let log_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let detected_url: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let url_re = Regex::new(
        r#"(?i)https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1?\]):(\d+)(?:/[^\s\x1b)"']*)?"#,
    )
    .unwrap();

    {
        let log_clone = log_lines.clone();
        let url_clone = detected_url.clone();
        let re_clone = url_re.clone();
        let st_clone = state.clone();
        let cid_owned = chat_id.map(|s| s.to_string());
        let cmd_lbl = final_cmd.clone();
        tokio::spawn(async move {
            let mut rdr = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = rdr.next_line().await {
                if let Some(m) = re_clone.find(&line) {
                    let mut u = m.as_str().replace("0.0.0.0", "127.0.0.1");
                    u = u.trim_end_matches([',', '.', ')']).to_string();
                    let mut guard = url_clone.lock().await;
                    if guard.is_none() {
                        *guard = Some(u);
                    }
                }
                st_clone.emit(UiEvent::TerminalLine {
                    chat_id: cid_owned.clone(),
                    cmd: cmd_lbl.clone(),
                    line: line.clone(),
                });
                let mut lg = log_clone.lock().await;
                lg.push(line);
                if lg.len() > 300 {
                    lg.remove(0);
                }
            }
        });
    }

    {
        let log_clone = log_lines.clone();
        let url_clone = detected_url.clone();
        let re_clone = url_re;
        let st_clone = state.clone();
        let cid_owned = chat_id.map(|s| s.to_string());
        let cmd_lbl = final_cmd.clone();
        tokio::spawn(async move {
            let mut rdr = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = rdr.next_line().await {
                if let Some(m) = re_clone.find(&line) {
                    let mut u = m.as_str().replace("0.0.0.0", "127.0.0.1");
                    u = u.trim_end_matches([',', '.', ')']).to_string();
                    let mut guard = url_clone.lock().await;
                    if guard.is_none() {
                        *guard = Some(u);
                    }
                }
                st_clone.emit(UiEvent::TerminalLine {
                    chat_id: cid_owned.clone(),
                    cmd: cmd_lbl.clone(),
                    line: line.clone(),
                });
                let mut lg = log_clone.lock().await;
                lg.push(line);
                if lg.len() > 300 {
                    lg.remove(0);
                }
            }
        });
    }

    // Wait up to 25s for either stdout URL banner OR TCP port bind (or early crash!)
    let mut final_url: Option<String> = None;
    let mut final_port = port;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);

    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(exit_status)) = child.try_wait() {
            let tail = log_lines.lock().await.join("\n");
            return Err(anyhow!(
                "Dev server `{}` exited early ({}):\n{}",
                final_cmd,
                exit_status,
                tail
            ));
        }

        if let Some(u) = detected_url.lock().await.clone() {
            if let Some(cap) = Regex::new(r":(\d+)").unwrap().captures(&u) {
                if let Ok(p) = cap[1].parse::<u16>() {
                    final_port = p;
                }
            }
            if wait_for_port_open(final_port, 2500).await {
                final_url = Some(format!("http://localhost:{final_port}"));
                break;
            }
        }

        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            final_url = Some(format!("http://localhost:{port}"));
            final_port = port;
            break;
        }

        tokio::time::sleep(Duration::from_millis(220)).await;
    }

    let Some(live_url) = final_url else {
        kill_process_tree(pid);
        let _ = child.kill().await;
        let tail = log_lines.lock().await.join("\n");
        return Err(anyhow!(
            "Server `{}` did not listen on port {} within 25s.\nLogs:\n{}",
            final_cmd,
            port,
            tail
        ));
    };

    let info = RunningServerInfo {
        workspace_dir: workspace.display().to_string(),
        pid,
        port: final_port,
        url: live_url,
        cmd: final_cmd,
        started_at: Utc::now(),
        preview_image_url: None,
        log_tail: String::new(),
    };

    state.running_servers.write().await.insert(
        workspace.display().to_string(),
        ManagedServerProcess {
            info: info.clone(),
            child,
            log_lines,
        },
    );

    Ok(info)
}

/// Extracts `file:line` from compiler or runtime diagnostics and returns 70 numbered context lines
/// around that exact location so Gemini can issue a surgical fix!
pub fn extract_offending_file_excerpt(workspace: &Path, diagnostics: &str) -> Option<String> {
    let normalized = diagnostics.replace('\\', "/");
    let patterns = [
        r"([A-Za-z0-9_./-]+\.[A-Za-z0-9]{1,6}):(\d+):(\d+)",
        r"([A-Za-z0-9_./-]+\.[A-Za-z0-9]{1,6})\s*\((\d+):(\d+)\)",
        r"([A-Za-z0-9_./-]+\.[A-Za-z0-9]{1,6}):(\d+)",
    ];
    for pat in patterns {
        let Ok(re) = Regex::new(pat) else { continue };
        for cap in re.captures_iter(&normalized) {
            let raw_file = cap[1]
                .trim_start_matches("./")
                .trim_start_matches('/');
            if raw_file.contains("node_modules") || raw_file.starts_with("http") {
                continue;
            }
            let line_num: usize = cap[2].parse().unwrap_or(1);
            let candidate = if Path::new(&cap[1]).is_absolute() {
                PathBuf::from(&cap[1])
            } else {
                workspace.join(raw_file)
            };
            if candidate.is_file() {
                if let Ok(src) = std::fs::read_to_string(&candidate) {
                    let src_lines: Vec<&str> = src.lines().collect();
                    let from = line_num.saturating_sub(35);
                    let to = (line_num + 35).min(src_lines.len());
                    let rel = candidate
                        .strip_prefix(workspace)
                        .unwrap_or(&candidate)
                        .display()
                        .to_string();
                    let numbered: Vec<String> = src_lines[from..to]
                        .iter()
                        .enumerate()
                        .map(|(i, l)| {
                            let n = from + i + 1;
                            let marker = if n == line_num { ">>" } else { "  " };
                            format!("{marker} {n:>4} | {l}")
                        })
                        .collect();
                    return Some(format!(
                        "Relevant source excerpt from `{rel}` around line {line_num}:\n```\n{}\n```",
                        numbered.join("\n")
                    ));
                }
            }
        }
    }
    None
}

/// Catches the classic silent Next.js/Vite Tailwind failure where `tailwindcss` is in `package.json`
/// (or `@tailwind base` is in CSS) but `postcss.config.*` or `tailwind.config.*` was forgotten!
pub fn check_tailwind_config_health(workspace: &Path) -> Option<String> {
    let pkg_path = workspace.join("package.json");
    let pkg_raw = std::fs::read_to_string(&pkg_path).ok()?;
    if !pkg_raw.contains("\"tailwindcss\"") {
        return None;
    }

    let has_postcss = ["postcss.config.mjs", "postcss.config.js", "postcss.config.cjs", "postcss.config.ts"]
        .iter()
        .any(|f| workspace.join(f).is_file());
    if !has_postcss {
        return Some(
            "[MISSING TAILWIND POSTCSS CONFIG] `package.json` includes `tailwindcss`, but no `postcss.config.mjs` exists! Without `postcss.config.mjs`, Tailwind utility classes silently fail to compile and the page renders unstyled with giant SVGs. Create `postcss.config.mjs` (and `tailwind.config.ts` if using Tailwind v3)."
                .to_string(),
        );
    }

    // Check if globals.css uses Tailwind v3 `@tailwind base` without a tailwind.config.*
    let globals_candidates = [
        workspace.join("app/globals.css"),
        workspace.join("src/app/globals.css"),
        workspace.join("src/index.css"),
    ];
    let uses_v3_directives = globals_candidates.iter().any(|p| {
        std::fs::read_to_string(p)
            .map(|s| s.contains("@tailwind base") || s.contains("@tailwind utilities"))
            .unwrap_or(false)
    });
    if uses_v3_directives {
        let has_tw_cfg = [
            "tailwind.config.ts",
            "tailwind.config.js",
            "tailwind.config.mjs",
            "tailwind.config.cjs",
        ]
        .iter()
        .any(|f| workspace.join(f).is_file());
        if !has_tw_cfg {
            return Some(
                "[MISSING TAILWIND CONFIG] CSS uses `@tailwind base/components/utilities` (Tailwind v3), but `tailwind.config.ts` is missing! Create `tailwind.config.ts` with `content: ['./app/**/*.{ts,tsx}', './components/**/*.{ts,tsx}', './src/**/*.{ts,tsx}']`."
                    .to_string(),
            );
        }
    }

    None
}

/// Full end-to-end verification pipeline:
/// 1. Ensures required binaries are installed (auto-installs if missing)
/// 2. Installs project dependencies (`npm install`, `pip install`, etc.)
/// 3. Runs compiler/build verification (`npm run build`, `cargo build`, `tsc`, `compileall`, etc.)
/// 4. Starts the dev/app server (for Web / API / Fullstack projects) AND probes it in headless Chrome
///    (capturing Shadow-DOM error overlays, `console.error`, uncaught exceptions, blank screen, & PNG screenshot!)
///    OR runs test/smoke execution for CLI / library projects!
pub async fn verify_project_end_to_end(
    state: &Arc<AppState>,
    chat_id: &str,
    workspace: &Path,
) -> Result<VerificationOutcome> {
    let plan = detect_workspace_plan(workspace);

    // 0. Static Tailwind/PostCSS sanity check (catches silent unstyled-page builds before wasting time)
    if let Some(tw_err) = check_tailwind_config_health(workspace) {
        return Ok(VerificationOutcome {
            passed: false,
            kind: plan.kind,
            preview_url: None,
            preview_port: None,
            preview_image_url: None,
            summary: "Missing Tailwind/PostCSS configuration (would render unstyled)".into(),
            diagnostics: tw_err,
            offending_file_excerpt: None,
        });
    }

    // 1. Ensure required runtimes exist (attempt auto-install if missing)
    for bin in &plan.required_bins {
        if !ensure_binary_available(state, Some(chat_id), workspace, bin).await? {
            return Ok(VerificationOutcome {
                passed: false,
                kind: plan.kind,
                preview_url: None,
                preview_port: None,
                preview_image_url: None,
                summary: format!("Missing required runtime `{bin}` on host PATH"),
                diagnostics: format!(
                    "Required executable `{bin}` is not installed on this machine and could not be auto-installed."
                ),
                offending_file_excerpt: None,
            });
        }
    }

    // 2. Install dependencies
    if let Some(ref icmd) = plan.install_cmd {
        let ires = run_logged_command(Some(state), Some(chat_id), workspace, icmd, 240).await?;
        if !ires.success {
            let excerpt = extract_offending_file_excerpt(workspace, &ires.output);
            return Ok(VerificationOutcome {
                passed: false,
                kind: plan.kind,
                preview_url: None,
                preview_port: None,
                preview_image_url: None,
                summary: format!("Dependency install failed (`{icmd}`)"),
                diagnostics: format!("[INSTALL FAILED: `{icmd}`]\n{}", ires.output),
                offending_file_excerpt: excerpt,
            });
        }
    }

    // 3. Compile / Typecheck / Build check
    if let Some(ref bcmd) = plan.check_or_build_cmd {
        let bres = run_logged_command(Some(state), Some(chat_id), workspace, bcmd, 240).await?;
        if !bres.success {
            let excerpt = extract_offending_file_excerpt(workspace, &bres.output);
            return Ok(VerificationOutcome {
                passed: false,
                kind: plan.kind,
                preview_url: None,
                preview_port: None,
                preview_image_url: None,
                summary: format!("Build failed (`{bcmd}`)"),
                diagnostics: format!("[BUILD / COMPILER ERROR: `{bcmd}`]\n{}", bres.output),
                offending_file_excerpt: excerpt,
            });
        }
    }

    // 4. Unit tests: always, when the project has a test script (web apps too; a build that passes
    //    with failing tests is not done). CI=1 keeps watch-mode runners from hanging.
    {
        if let Some(ref tcmd) = plan.test_cmd {
            let tres = run_logged_command(Some(state), Some(chat_id), workspace, tcmd, 180).await?;
            if !tres.success {
                let excerpt = extract_offending_file_excerpt(workspace, &tres.output);
                return Ok(VerificationOutcome {
                    passed: false,
                    kind: plan.kind,
                    preview_url: None,
                    preview_port: None,
                    preview_image_url: None,
                    summary: format!("Test suite failed (`{tcmd}`)"),
                    diagnostics: format!("[TEST SUITE FAILURE: `{tcmd}`]\n{}", tres.output),
                    offending_file_excerpt: excerpt,
                });
            }
        }
    }

    // 5. Web / Server launch + Real Headless Browser Inspection & Screenshot
    if let Some(ref serve_tpl) = plan.serve_cmd_template {
        match start_project_server(state, Some(chat_id), workspace, serve_tpl, plan.default_port)
            .await
        {
            Ok(srv) => {
                let shot_name = format!("preview_{}.png", &chat_id.replace('-', "")[..10]);
                let shot_path = state.data_dir.join("attachments").join(&shot_name);
                let preview_img_url = format!(
                    "/api/attachments/{shot_name}?t={}",
                    Utc::now().timestamp_millis()
                );

                // Probe in isolated headless Chrome CDP tab!
                let mut probe_healthy = true;
                let mut probe_diag = String::new();
                let mut has_shot = false;

                if let Ok(chrome) = state.browser.active_chrome(state).await {
                    if let Ok(report) = chrome.probe_webapp_url(&srv.url, Some(&shot_path)).await {
                        probe_healthy = report.healthy;
                        probe_diag = report.combined_diagnostics;
                        has_shot = report.screenshot_saved;
                    }
                }

                // Also inspect dev-server stderr/stdout tail for any hidden compiler/runtime errors
                let srv_log_tail = {
                    let map = state.running_servers.read().await;
                    if let Some(proc) = map.get(&workspace.display().to_string()) {
                        let lg = proc.log_lines.lock().await;
                        lg.iter()
                            .rev()
                            .take(25)
                            .cloned()
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    }
                };

                if has_shot {
                    let mut map = state.running_servers.write().await;
                    if let Some(proc) = map.get_mut(&workspace.display().to_string()) {
                        proc.info.preview_image_url = Some(preview_img_url.clone());
                    }
                }

                let _ = state.db.upsert_project(
                    workspace
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Project"),
                    workspace
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("project"),
                    &workspace.display().to_string(),
                    Some(chat_id),
                    Some(&format!("{:?}", plan.kind)),
                    Some(&srv.url),
                );

                state.emit(UiEvent::ServerReady {
                    chat_id: Some(chat_id.to_string()),
                    workspace_dir: workspace.display().to_string(),
                    url: srv.url.clone(),
                    port: srv.port,
                    pid: srv.pid,
                    cmd: srv.cmd.clone(),
                    preview_image_url: if has_shot {
                        Some(preview_img_url.clone())
                    } else {
                        None
                    },
                    healthy: probe_healthy,
                    diagnostics: if probe_diag.is_empty() {
                        None
                    } else {
                        Some(probe_diag.clone())
                    },
                });

                if !probe_healthy {
                    let full_diag = if srv_log_tail.trim().is_empty() {
                        probe_diag
                    } else {
                        format!("{probe_diag}\n\n[DEV SERVER LOG TAIL]\n{srv_log_tail}")
                    };
                    let excerpt = extract_offending_file_excerpt(workspace, &full_diag);
                    return Ok(VerificationOutcome {
                        passed: false,
                        kind: plan.kind,
                        preview_url: Some(srv.url),
                        preview_port: Some(srv.port),
                        preview_image_url: if has_shot { Some(preview_img_url) } else { None },
                        summary: "Server started, but headless browser probe detected runtime/overlay errors".into(),
                        diagnostics: full_diag,
                        offending_file_excerpt: excerpt,
                    });
                }

                return Ok(VerificationOutcome {
                    passed: true,
                    kind: plan.kind,
                    preview_url: Some(srv.url.clone()),
                    preview_port: Some(srv.port),
                    preview_image_url: if has_shot { Some(preview_img_url) } else { None },
                    summary: format!("Build & live runtime probe passed at {}", srv.url),
                    diagnostics: String::new(),
                    offending_file_excerpt: None,
                });
            }
            Err(e) => {
                let diag = e.to_string();
                let excerpt = extract_offending_file_excerpt(workspace, &diag);
                return Ok(VerificationOutcome {
                    passed: false,
                    kind: plan.kind,
                    preview_url: None,
                    preview_port: None,
                    preview_image_url: None,
                    summary: "Dev server failed to start".into(),
                    diagnostics: format!("[DEV SERVER STARTUP FAILURE]\n{diag}"),
                    offending_file_excerpt: excerpt,
                });
            }
        }
    }

    // 6. CLI / Script smoke run
    if let Some(ref rcmd) = plan.run_once_cmd {
        let rres = run_logged_command(Some(state), Some(chat_id), workspace, rcmd, 45).await?;
        if !rres.success {
            let excerpt = extract_offending_file_excerpt(workspace, &rres.output);
            return Ok(VerificationOutcome {
                passed: false,
                kind: plan.kind,
                preview_url: None,
                preview_port: None,
                preview_image_url: None,
                summary: format!("Runtime execution failed (`{rcmd}`)"),
                diagnostics: format!("[RUNTIME CRASH / EXIT ERROR: `{rcmd}`]\n{}", rres.output),
                offending_file_excerpt: excerpt,
            });
        }
    }

    Ok(VerificationOutcome {
        passed: true,
        kind: plan.kind,
        preview_url: None,
        preview_port: None,
        preview_image_url: None,
        summary: "All build & verification checks passed".into(),
        diagnostics: String::new(),
        offending_file_excerpt: None,
    })
}

/// Files that hold the agent shell's working directory and exported variables between commands.
pub fn shell_state_files(workspace: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    workspace.hash(&mut h);
    let dir = dirs::home_dir().unwrap_or_else(std::env::temp_dir).join(".geminicode/shell");
    let _ = std::fs::create_dir_all(&dir);
    let k = format!("{:016x}", h.finish());
    (dir.join(format!("{k}.cwd")), dir.join(format!("{k}.env")))
}

/// Wraps a command so it starts where the previous one ended, with the variables it exported,
/// and saves both afterwards. The directory never leaves the project. Unix shells only.
pub fn persistent_wrap(workspace: &Path, cmd: &str) -> String {
    if cfg!(windows) {
        return cmd.to_string();
    }
    let (cwd_f, env_f) = shell_state_files(workspace);
    // single-quote for sh: ' -> '\''
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
    let canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    // quoted words in a case pattern match literally; allow both spellings (/var vs /private/var)
    let pats = [workspace, canon.as_path()]
        .iter()
        .map(|p| format!("{0}|{0}/*", q(p)))
        .collect::<Vec<_>>()
        .join("|");
    let (cf, ef) = (q(&cwd_f), q(&env_f));
    format!(
        "__gc_d=$(cat {cf} 2>/dev/null); case \"$__gc_d\" in {pats}) cd \"$__gc_d\" 2>/dev/null;; esac; [ -f {ef} ] && . {ef} 2>/dev/null; \n{cmd}\n__gc_rc=$?; pwd > {cf}; export -p | grep -v -E '^(export |declare -x )?(PWD|OLDPWD|SHLVL|_|__gc_[a-z]+)=' > {ef}; exit $__gc_rc"
    )
}
