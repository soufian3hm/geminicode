//! Process & dev-server control tools for the agent: start a long-running server in the background,
//! read its logs, stop it, list listening ports and kill whatever holds a port.
//!
//! These exist because `run_command` blocks until the command exits, so `npm run dev` would hang
//! the agent until its timeout. Port inspection uses `lsof` (macOS/Linux).

use crate::agent::tools::{ToolCall, ToolOutput};
use crate::state::AppState;
use anyhow::{anyhow, Result};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

pub const PROCESS_TOOLS_DOC: &str = r#"
Dev servers & processes (never start a dev server with `run_command`: it blocks until the command exits):
- `server_start` (`{"command": "npm run dev -- --port {port}", "port": 5173}`): starts it in the background, waits until it listens, returns its URL. `{port}` is replaced with a free port; `PORT` is also set. Starting again restarts it.
- `server_logs` (`{"lines": 80}`): latest output of the server started with `server_start`.
- `server_stop` (`{}`): stops that server.
- `list_ports` (`{}`): every process listening on a TCP port: port, pid, command and working directory.
- `kill_port` (`{"port": 3000}`): stops whatever listens on that port (SIGTERM, then SIGKILL after 2s). Use it for "address already in use".
- `kill_process` (`{"pid": 12345}`): stops one process by pid.
Workflow: `list_ports` → `kill_port` stale servers → `server_start` → `browser_open` the URL → `server_logs` if it misbehaves."#;

pub fn is_process_tool(name: &str) -> bool {
    matches!(
        name,
        "server_start" | "server_logs" | "server_stop" | "list_ports" | "kill_port" | "kill_process"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub pid: u32,
    pub command: String,
    pub port: u16,
    pub address: String,
}

/// Parses `lsof -nP -iTCP -sTCP:LISTEN -FpcnT` field output (`p<pid>`, `c<cmd>`, `n<addr:port>`).
pub fn parse_lsof_fields(raw: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    let mut pid: Option<u32> = None;
    let mut command = String::new();
    for line in raw.lines() {
        let (tag, val) = match line.chars().next() {
            Some(c) => (c, &line[c.len_utf8()..]),
            None => continue,
        };
        match tag {
            'p' => {
                pid = val.trim().parse().ok();
                command.clear();
            }
            'c' => command = val.to_string(),
            'n' => {
                let Some(p) = pid else { continue };
                let Some((addr, port)) = val.rsplit_once(':') else { continue };
                let Ok(port) = port.trim().parse::<u16>() else { continue };
                let l = Listener { pid: p, command: command.clone(), port, address: addr.to_string() };
                if !out.iter().any(|o: &Listener| o.pid == l.pid && o.port == l.port) {
                    out.push(l);
                }
            }
            _ => {}
        }
    }
    out.sort_by_key(|l| (l.port, l.pid));
    out
}

async fn lsof(args: &[&str]) -> Result<String> {
    if !cfg!(unix) {
        return Err(anyhow!("Port inspection needs `lsof`, which is only available on macOS/Linux."));
    }
    let out = Command::new("lsof")
        .args(args)
        .env("PATH", crate::agent::runner::enriched_env_path())
        .output()
        .await
        .map_err(|e| anyhow!("Could not run lsof: {e}"))?;
    // lsof exits 1 when nothing matches; that's an empty result, not an error.
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn listeners() -> Result<Vec<Listener>> {
    Ok(parse_lsof_fields(&lsof(&["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"]).await?))
}

async fn process_cwd(pid: u32) -> Option<String> {
    let raw = lsof(&["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"]).await.ok()?;
    raw.lines().find_map(|l| l.strip_prefix('n')).map(str::to_string)
}

fn app_port(state: &AppState) -> Option<u16> {
    state
        .server_base_url
        .get()
        .and_then(|u| u.rsplit_once(':'))
        .and_then(|(_, p)| p.trim_end_matches('/').parse().ok())
}

fn guard_pid(pid: u32) -> Result<()> {
    let me = std::process::id();
    if pid <= 1 || pid == me {
        return Err(anyhow!("Refusing to kill pid {pid}: it is this app (or the system)."));
    }
    Ok(())
}

fn alive(pid: u32) -> bool {
    if cfg!(windows) {
        return std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false);
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// SIGTERM, wait up to 2s, then SIGKILL. Returns a one-line report.
async fn terminate(pid: u32) -> String {
    let send = |sig: &str| {
        if cfg!(windows) {
            // taskkill has no signal levels: /F for the final kill, a polite close otherwise
            let mut c = std::process::Command::new("taskkill");
            c.args(["/T", "/PID", &pid.to_string()]);
            if sig == "-KILL" || sig == "-9" {
                c.arg("/F");
            }
            return c.stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        }
        std::process::Command::new("kill")
            .args([sig, &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    if !alive(pid) {
        return format!("pid {pid}: already gone");
    }
    if !send("-TERM") {
        return format!("pid {pid}: could not signal (owned by another user?)");
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !alive(pid) {
            return format!("pid {pid}: stopped (SIGTERM)");
        }
    }
    send("-KILL");
    tokio::time::sleep(Duration::from_millis(200)).await;
    if alive(pid) {
        format!("pid {pid}: still running after SIGKILL")
    } else {
        format!("pid {pid}: killed (SIGKILL)")
    }
}

fn arg_u64(call: &ToolCall, key: &str) -> Option<u64> {
    let v = call.args.get(key)?;
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

async fn tail(state: &AppState, workspace: &Path, n: usize) -> Option<String> {
    let map = state.running_servers.read().await;
    let proc = map.get(&workspace.display().to_string())?;
    let lines = proc.log_lines.lock().await;
    let start = lines.len().saturating_sub(n);
    Some(lines[start..].join("\n"))
}

async fn run(
    state: &Arc<AppState>,
    chat_id: &str,
    workspace: &Path,
    call: &ToolCall,
) -> Result<String> {
    match call.tool.as_str() {
        "server_start" => {
            let cmd = call
                .args
                .get("command")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Missing 'command' argument"))?;
            let port = arg_u64(call, "port").and_then(|p| u16::try_from(p).ok()).unwrap_or(5173);
            let info = crate::agent::runner::start_project_server(state, Some(chat_id), workspace, cmd, port).await?;
            let logs = tail(state, workspace, 20).await.unwrap_or_default();
            Ok(format!(
                "Server running: {} (pid {}, port {})\nCommand: {}\nRecent output:\n{}",
                info.url, info.pid, info.port, info.cmd, logs
            ))
        }
        "server_logs" => {
            let n = arg_u64(call, "lines").unwrap_or(80).clamp(1, 300) as usize;
            match tail(state, workspace, n).await {
                Some(t) if !t.trim().is_empty() => Ok(t),
                Some(_) => Ok("The server has printed nothing yet.".into()),
                None => Ok("No server was started with `server_start` in this workspace. Use `list_ports` to see others.".into()),
            }
        }
        "server_stop" => {
            if crate::agent::runner::stop_project_server(state, workspace).await {
                Ok("Stopped the workspace dev server.".into())
            } else {
                Ok("No server was started with `server_start` in this workspace. Use `list_ports` + `kill_port` for others.".into())
            }
        }
        "list_ports" => {
            let ls = listeners().await?;
            if ls.is_empty() {
                return Ok("Nothing is listening on a TCP port.".into());
            }
            let own = app_port(state);
            let me = std::process::id();
            let mut out = String::from("PORT   PID     COMMAND          CWD\n");
            let mut seen_cwd: std::collections::HashMap<u32, String> = Default::default();
            for l in &ls {
                let cwd = match seen_cwd.get(&l.pid) {
                    Some(c) => c.clone(),
                    None => {
                        let c = process_cwd(l.pid).await.unwrap_or_else(|| "?".into());
                        seen_cwd.insert(l.pid, c.clone());
                        c
                    }
                };
                let note = if l.pid == me || Some(l.port) == own { "  (this app, do not kill)" } else { "" };
                out.push_str(&format!("{:<6} {:<7} {:<16} {}{}\n", l.port, l.pid, l.command, cwd, note));
            }
            Ok(out)
        }
        "kill_port" => {
            let port = arg_u64(call, "port")
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| anyhow!("Missing or invalid 'port' argument"))?;
            if Some(port) == app_port(state) {
                return Err(anyhow!("Port {port} is this app's own server; refusing to kill it."));
            }
            let mut pids: Vec<u32> = listeners().await?.into_iter().filter(|l| l.port == port).map(|l| l.pid).collect();
            pids.dedup();
            if pids.is_empty() {
                return Ok(format!("Nothing is listening on port {port}."));
            }
            // If it's our own tracked server, drop it from the registry too.
            {
                let key = workspace.display().to_string();
                let tracked = state.running_servers.read().await.get(&key).map(|p| p.info.pid);
                if tracked.is_some_and(|t| pids.contains(&t)) {
                    crate::agent::runner::stop_project_server(state, workspace).await;
                }
            }
            let mut report = Vec::new();
            for pid in pids {
                guard_pid(pid)?;
                report.push(terminate(pid).await);
            }
            let still = listeners().await?.iter().any(|l| l.port == port);
            report.push(if still { format!("Port {port} is STILL in use.") } else { format!("Port {port} is free.") });
            Ok(report.join("\n"))
        }
        "kill_process" => {
            let pid = arg_u64(call, "pid")
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| anyhow!("Missing or invalid 'pid' argument"))?;
            guard_pid(pid)?;
            if let Some(own) = app_port(state) {
                if listeners().await?.iter().any(|l| l.pid == pid && l.port == own) {
                    return Err(anyhow!("pid {pid} serves this app; refusing to kill it."));
                }
            }
            Ok(terminate(pid).await)
        }
        other => Err(anyhow!("Unknown process tool '{other}'")),
    }
}

/// Stops every server that runs from `workspace`: the one started by the app plus any other process
/// listening on a port whose working directory is inside the workspace. Returns what was stopped.
pub async fn stop_workspace_servers(state: &Arc<AppState>, workspace: &Path) -> Vec<String> {
    let mut report = Vec::new();
    let tracked = {
        let map = state.running_servers.read().await;
        map.get(&workspace.display().to_string()).map(|p| (p.info.port, p.info.cmd.clone()))
    };
    if crate::agent::runner::stop_project_server(state, workspace).await {
        if let Some((port, cmd)) = tracked {
            report.push(format!("`{cmd}` on port {port}"));
        }
    }
    let ws = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let own = app_port(state);
    if let Ok(ls) = listeners().await {
        let mut done: Vec<u32> = Vec::new();
        for l in ls {
            if done.contains(&l.pid) || l.pid == std::process::id() || Some(l.port) == own {
                continue;
            }
            let Some(cwd) = process_cwd(l.pid).await else { continue };
            if Path::new(&cwd).starts_with(&ws) && guard_pid(l.pid).is_ok() {
                terminate(l.pid).await;
                done.push(l.pid);
                report.push(format!("{} (pid {}) on port {}", l.command, l.pid, l.port));
            }
        }
    }
    report
}

pub async fn execute_process_tool(
    state: &Arc<AppState>,
    chat_id: &str,
    workspace: &Path,
    call: &ToolCall,
    allow_shell: bool,
) -> ToolOutput {
    let read_only = matches!(call.tool.as_str(), "server_logs" | "list_ports");
    let res = if !allow_shell && !read_only {
        Err(anyhow!("Shell command execution is currently disabled in UI safety toggle."))
    } else {
        run(state, chat_id, workspace, call).await
    };
    match res {
        Ok(output) => ToolOutput { tool: call.tool.clone(), success: true, output, diff: None },
        Err(e) => ToolOutput { tool: call.tool.clone(), success: false, output: format!("Error: {e}"), diff: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsof_field_output() {
        let raw = "p501\ncnode\nf23\nn*:5173\nf24\nn[::1]:5173\np777\ncpython3\nf3\nn127.0.0.1:8000\n";
        let ls = parse_lsof_fields(raw);
        assert_eq!(ls.len(), 2);
        assert_eq!(ls[0], Listener { pid: 501, command: "node".into(), port: 5173, address: "*".into() });
        assert_eq!(ls[1].port, 8000);
        assert_eq!(ls[1].command, "python3");
    }

    #[test]
    fn recognises_tools() {
        assert!(is_process_tool("kill_port"));
        assert!(!is_process_tool("run_command"));
    }
}
