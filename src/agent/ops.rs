//! Ops toolkit: the things a senior engineer does outside the editor.
//! Remote servers over SSH (credentials from the project's `.env`), file sync with rsync,
//! Postgres/Supabase SQL and migrations via `psql`, web page fetching, CLI discovery
//! (gh, vercel, docker, ...), persistent memory, and MCP servers (stdio, same config format as Claude).
//!
//! Secrets in `.env` are passed to child processes as environment variables or argv and are
//! never echoed back into tool output: outputs are scrubbed of every `.env` value before they
//! reach the model.

use crate::agent::tools::{resolve_sandboxed_path, ToolCall, ToolOutput};
use crate::state::AppState;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub const OPS_TOOLS_DOC: &str = r#"
Terminal, servers, databases, web, memory and MCP (you have the same power as a senior engineer at a terminal):
- `run_command` also accepts `"timeout_secs"` (up to 1800) and `"cwd"` (a subfolder). Every command already has the project's `.env`/`.env.local` variables set, so `psql "$DATABASE_URL"`, `vercel --token "$VERCEL_TOKEN"`, `gh`, `curl -H "Authorization: Bearer $API_KEY"` work. `gh` (GitHub: repos, PRs, issues, releases, actions) and `vercel` (deploy, env, logs, domains) are installed and logged in when `cli_status` says so. Never run interactive commands (no editors, no prompts): pass `--yes`/`--confirm`/`-y` flags.
- `env_keys` (`{}`): names (never values) of the variables in `.env` / `.env.local`.
- `cli_status` (`{}`): which CLIs exist (gh, vercel, docker, psql, supabase, node, bun, pnpm, cargo, python3, ...) and which are authenticated.
- `ssh_exec` (`{"command": "cd /var/www/app && git pull && pm2 restart all", "timeout_secs": 600}`): runs on the project's server using `SSH_HOST`, `SSH_USER`, `SSH_PORT`, `SSH_KEY`/`SSH_KEY_PATH` or `SSH_PASSWORD` from `.env` (any prefix works, e.g. `HOSTINGER_SSH_HOST`; pick one with `"profile": "HOSTINGER"`).
- `ssh_copy` (`{"local": "dist/", "remote": "/var/www/app/", "direction": "upload"}`): rsync over SSH; `"direction": "download"` copies the other way. `"delete": true` mirrors exactly.
- `sql` (`{"query": "select count(*) from orders"}` or `{"file": "supabase/migrations/2026_add_index.sql"}`): runs on Postgres/Supabase via `DATABASE_URL` (or `SUPABASE_DB_URL`, `POSTGRES_URL`, `DIRECT_URL`) with `ON_ERROR_STOP`. Use `file` to apply migrations; wrap risky changes in a transaction.
- `web_fetch` (`{"url": "https://nextjs.org/docs/app/guides/upgrading"}`): page text, for current docs, changelogs and error lookups. Prefer it over memory for any API you are unsure of.
- `memory_save` (`{"fact": "Deploys go to Vercel team acme, project shop", "scope": "project"}`; scope `project` or `global`): remember durable facts and user preferences across chats. Saved memories are shown to you at the start of every chat.
- `mcp_list` (`{}`) / `mcp_tools` (`{"server": "supabase"}`) / `mcp_call` (`{"server": "supabase", "tool": "execute_sql", "arguments": {...}}`): use the user's MCP servers.
Rules: confirm with the user before destructive actions on production (dropping tables, deleting data, force-pushing, deleting deployments). Report exactly what you ran and what changed."#;

pub fn is_ops_tool(name: &str) -> bool {
    matches!(
        name,
        "env_keys" | "cli_status" | "ssh_exec" | "ssh_copy" | "sql" | "web_fetch" | "memory_save"
            | "mcp_list" | "mcp_tools" | "mcp_call"
    )
}

// ---------------------------------------------------------------- env & secrets

/// `.env` then `.env.local` (later wins), parsed like the command runner does.
pub fn project_env(workspace: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in [".env", ".env.local"] {
        let Ok(txt) = std::fs::read_to_string(workspace.join(f)) else { continue };
        for line in txt.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let t = t.strip_prefix("export ").unwrap_or(t);
            if let Some((k, v)) = t.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    out.insert(k.to_string(), v.trim().trim_matches('"').trim_matches('\'').to_string());
                }
            }
        }
    }
    out
}

/// Replaces every `.env` value (6+ chars) found in `text` with `[KEY]`.
pub fn scrub(text: &str, env: &BTreeMap<String, String>) -> String {
    let mut s = text.to_string();
    let mut vals: Vec<(&String, &String)> = env.iter().filter(|(_, v)| v.len() >= 6).collect();
    vals.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    for (k, v) in vals {
        if s.contains(v.as_str()) {
            s = s.replace(v.as_str(), &format!("[{k}]"));
        }
    }
    s
}

fn env_pick<'a>(env: &'a BTreeMap<String, String>, profile: Option<&str>, names: &[&str]) -> Option<&'a String> {
    if let Some(p) = profile {
        let p = p.trim_end_matches('_').to_uppercase();
        for n in names {
            if let Some(v) = env.get(&format!("{p}_{n}")) {
                return Some(v);
            }
        }
    }
    for n in names {
        if let Some(v) = env.get(*n) {
            return Some(v);
        }
    }
    // Any prefix: HOSTINGER_SSH_HOST, VPS_HOST, ...
    for n in names {
        if let Some((_, v)) = env.iter().find(|(k, _)| k.ends_with(&format!("_{n}"))) {
            return Some(v);
        }
    }
    None
}

// ---------------------------------------------------------------- process helper

struct Ran {
    code: i32,
    out: String,
    timed_out: bool,
}

async fn run(program: &str, args: &[String], cwd: &Path, extra_env: &[(String, String)], timeout: u64) -> Result<Ran> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env("PATH", crate::agent::runner::enriched_env_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().with_context(|| format!("could not start `{program}`"))?;
    match tokio::time::timeout(Duration::from_secs(timeout), child.wait_with_output()).await {
        Ok(Ok(o)) => Ok(Ran {
            code: o.status.code().unwrap_or(-1),
            out: format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
            timed_out: false,
        }),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Ok(Ran { code: -1, out: String::new(), timed_out: true }),
    }
}

fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        format!("…[{} earlier chars cut]\n{}", n - max, s.chars().skip(n - max).collect::<String>())
    }
}

fn report(r: &Ran) -> String {
    let status = if r.timed_out { "TIMED OUT".to_string() } else { format!("exit {}", r.code) };
    format!("{status}\n{}", tail(r.out.trim_end(), 30_000))
}

// ---------------------------------------------------------------- SSH

struct SshTarget {
    host: String,
    user: String,
    port: String,
    key_file: Option<PathBuf>,
    password: Option<String>,
}

fn ssh_target(state: &AppState, env: &BTreeMap<String, String>, profile: Option<&str>) -> Result<SshTarget> {
    let host = env_pick(env, profile, &["SSH_HOST", "HOST", "SERVER_IP", "VPS_IP", "IP"])
        .filter(|h| !h.contains("://"))
        .cloned()
        .ok_or_else(|| anyhow!("No SSH host in .env. Add SSH_HOST=1.2.3.4 (plus SSH_USER, and SSH_KEY_PATH or SSH_PASSWORD)."))?;
    let user = env_pick(env, profile, &["SSH_USER", "SSH_USERNAME", "USER_NAME"]).cloned().unwrap_or_else(|| "root".into());
    let port = env_pick(env, profile, &["SSH_PORT"]).cloned().unwrap_or_else(|| "22".into());
    let password = env_pick(env, profile, &["SSH_PASSWORD", "SSH_PASS"]).cloned();
    let key_file = match env_pick(env, profile, &["SSH_KEY_PATH", "SSH_KEY_FILE", "SSH_PRIVATE_KEY", "SSH_KEY"]) {
        Some(k) if k.contains("PRIVATE KEY") => {
            let dir = state.data_dir.join("ssh");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("key_{:x}", fxhash(k)));
            let body = k.replace("\\n", "\n");
            std::fs::write(&path, if body.ends_with('\n') { body } else { format!("{body}\n") })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            Some(path)
        }
        Some(k) => {
            let expanded = if let Some(rest) = k.strip_prefix("~/") {
                dirs::home_dir().map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(k))
            } else {
                PathBuf::from(k)
            };
            Some(expanded)
        }
        None => None,
    };
    Ok(SshTarget { host, user, port, key_file, password })
}

fn fxhash(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// `(program, args-before-destination, extra env)`: ssh options for this target, password via sshpass.
fn ssh_base(t: &SshTarget) -> Result<(String, Vec<String>, Vec<(String, String)>)> {
    let mut opts = vec![
        "-o".into(), "StrictHostKeyChecking=accept-new".into(),
        "-o".into(), "ConnectTimeout=15".into(),
        "-o".into(), "ServerAliveInterval=20".into(),
        "-p".into(), t.port.clone(),
    ];
    if let Some(k) = &t.key_file {
        opts.extend(["-i".into(), k.display().to_string(), "-o".into(), "IdentitiesOnly=yes".into()]);
    }
    if let Some(pw) = &t.password {
        if t.key_file.is_none() {
            if !crate::agent::runner::binary_exists("sshpass") {
                return Err(anyhow!("SSH_PASSWORD is set but `sshpass` isn't installed. Install it (`brew install hudochenkov/sshpass/sshpass`) or use an SSH key (SSH_KEY_PATH)."));
            }
            let mut args = vec!["-e".to_string(), "ssh".to_string()];
            args.extend(opts);
            return Ok(("sshpass".into(), args, vec![("SSHPASS".into(), pw.clone())]));
        }
    }
    opts.extend(["-o".into(), "BatchMode=yes".into()]);
    Ok(("ssh".into(), opts, Vec::new()))
}

// ---------------------------------------------------------------- MCP (stdio)

fn mcp_config() -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let mut load = |path: PathBuf| {
        let Ok(raw) = std::fs::read_to_string(path) else { return };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { return };
        if let Some(servers) = v.get("mcpServers").and_then(|s| s.as_object()) {
            for (name, cfg) in servers {
                // stdio servers only (they have a `command`); remote OAuth servers aren't supported here.
                if cfg.get("command").is_some() && !out.contains_key(name) {
                    out.insert(name.clone(), cfg.clone());
                }
            }
        }
    };
    if let Some(home) = dirs::home_dir() {
        load(home.join(".geminicode").join("mcp.json"));
        load(home.join(".claude.json"));
        load(home.join(".cursor").join("mcp.json"));
    }
    out
}

/// Starts the server, performs the MCP handshake, sends one request and returns its `result`.
async fn mcp_request(cfg: &Value, method: &str, params: Value, workspace: &Path) -> Result<Value> {
    let program = cfg.get("command").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("server has no command"))?;
    let args: Vec<String> = cfg
        .get("args")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut cmd = Command::new(program);
    cmd.args(&args)
        .current_dir(workspace)
        .env("PATH", crate::agent::runner::enriched_env_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(env) = cfg.get("env").and_then(|e| e.as_object()) {
        for (k, v) in env {
            if let Some(s) = v.as_str() {
                cmd.env(k, s);
            }
        }
    }
    let mut child = cmd.spawn().with_context(|| format!("could not start MCP server `{program}`"))?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
    let mut lines = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?).lines();

    async fn send(stdin: &mut tokio::process::ChildStdin, v: Value) -> Result<()> {
        let mut s = v.to_string();
        s.push('\n');
        stdin.write_all(s.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
    async fn wait_for(lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>, id: i64) -> Result<Value> {
        while let Some(line) = lines.next_line().await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v.get("id").and_then(|i| i.as_i64()) == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(anyhow!("MCP error: {err}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(anyhow!("MCP server closed the connection"))
    }

    let work = async {
        send(&mut stdin, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"geminicode","version":env!("CARGO_PKG_VERSION")}}})).await?;
        wait_for(&mut lines, 1).await?;
        send(&mut stdin, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await?;
        send(&mut stdin, json!({"jsonrpc":"2.0","id":2,"method":method,"params":params})).await?;
        wait_for(&mut lines, 2).await
    };
    let res = tokio::time::timeout(Duration::from_secs(120), work).await.map_err(|_| anyhow!("MCP server timed out"))?;
    let _ = child.start_kill();
    res
}

// ---------------------------------------------------------------- memory

pub fn memory_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("memory")
}

fn project_memory_file(state: &AppState, workspace: &Path) -> PathBuf {
    let canon = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let name = canon.file_name().and_then(|s| s.to_str()).unwrap_or("project");
    let slug: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    memory_dir(state).join("projects").join(format!("{slug}-{:08x}.md", fxhash(&canon.display().to_string()) as u32))
}

/// Instructions + memories injected at the top of every agent prompt.
pub fn context_block(state: &AppState, workspace: &Path) -> String {
    let mut parts = Vec::new();
    let read = |p: PathBuf| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(g) = read(state.data_dir.join("GEMINICODE.md")) {
        parts.push(format!("User's global instructions (always follow):\n{}", cap(&g, 6000)));
    }
    for f in ["GEMINICODE.md", "AGENTS.md", "CLAUDE.md", ".cursorrules"] {
        if let Some(t) = read(workspace.join(f)) {
            parts.push(format!("Project instructions from `{f}` (always follow):\n{}", cap(&t, 8000)));
            break;
        }
    }
    if let Some(m) = read(memory_dir(state).join("global.md")) {
        parts.push(format!("What you remember about the user:\n{}", cap(&m, 4000)));
    }
    if let Some(m) = read(project_memory_file(state, workspace)) {
        parts.push(format!("What you remember about this project:\n{}", cap(&m, 4000)));
    }
    let env = project_env(workspace);
    if !env.is_empty() {
        parts.push(format!(
            "Variables available in this project's .env (values hidden): {}",
            env.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", parts.join("\n\n"))
    }
}

fn cap(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

// ---------------------------------------------------------------- web

fn html_to_text(html: &str) -> String {
    let mut owned = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "head"] {
        let re = regex::Regex::new(&format!(r"(?is)<{tag}\b[^>]*>.*?</\s*{tag}\s*>")).expect("valid regex");
        owned = re.replace_all(&owned, " ").into_owned();
    }
    let re_block = regex::Regex::new(r"(?i)<\s*(br|/p|/div|/li|/h[1-6]|/tr|/pre|/section|/article)[^>]*>").expect("valid regex");
    let re_tag = regex::Regex::new(r"(?s)<[^>]+>").expect("valid regex");
    let re_ws = regex::Regex::new(r"[ \t\r\f]+").expect("valid regex");
    let re_nl = regex::Regex::new(r"\n\s*\n+").expect("valid regex");
    let s = re_block.replace_all(&owned, "\n");
    let s = re_tag.replace_all(&s, " ");
    let s = s.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'");
    let s = re_ws.replace_all(&s, " ");
    re_nl.replace_all(&s, "\n\n").trim().to_string()
}

// ---------------------------------------------------------------- dispatcher

fn arg<'a>(call: &'a ToolCall, k: &str) -> Option<&'a str> {
    call.args.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

async fn exec(state: &Arc<AppState>, workspace: &Path, call: &ToolCall, allow_shell: bool) -> Result<String> {
    let env = project_env(workspace);
    let needs_shell = !matches!(call.tool.as_str(), "env_keys" | "cli_status" | "web_fetch" | "memory_save" | "mcp_list");
    if needs_shell && !allow_shell {
        return Err(anyhow!("Command execution is disabled by the safety toggle; ask the user to enable it."));
    }
    match call.tool.as_str() {
        "env_keys" => Ok(if env.is_empty() {
            "No .env or .env.local in the project.".into()
        } else {
            env.keys().cloned().collect::<Vec<_>>().join("\n")
        }),
        "cli_status" => {
            let bins = ["git", "gh", "vercel", "netlify", "railway", "fly", "docker", "psql", "supabase", "node", "npm", "bun", "pnpm", "yarn", "deno", "cargo", "go", "python3", "uv", "ssh", "rsync", "sshpass", "ffmpeg", "aws", "gcloud", "stripe", "wrangler"];
            let mut lines: Vec<String> = bins
                .iter()
                .map(|b| format!("{b}: {}", if crate::agent::runner::binary_exists(b) { "installed" } else { "missing" }))
                .collect();
            for (bin, args) in [("gh", vec!["auth", "status"]), ("vercel", vec!["whoami"])] {
                if crate::agent::runner::binary_exists(bin) {
                    let r = run(bin, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), workspace, &[], 20).await;
                    let txt = r.map(|r| format!("{} (exit {})", r.out.lines().filter(|l| !l.trim().is_empty()).take(3).collect::<Vec<_>>().join(" · "), r.code)).unwrap_or_else(|e| e.to_string());
                    lines.push(format!("{bin} auth: {}", scrub(&txt, &env)));
                }
            }
            Ok(lines.join("\n"))
        }
        "ssh_exec" => {
            let command = arg(call, "command").ok_or_else(|| anyhow!("Missing 'command'"))?;
            let t = ssh_target(state, &env, arg(call, "profile"))?;
            let (prog, mut args, extra) = ssh_base(&t)?;
            args.push(format!("{}@{}", t.user, t.host));
            args.push(command.to_string());
            let timeout = call.args.get("timeout_secs").and_then(|v| v.as_u64()).unwrap_or(300).clamp(5, 3600);
            let r = run(&prog, &args, workspace, &extra, timeout).await?;
            Ok(scrub(&format!("[{}@{}] {}", t.user, t.host, report(&r)), &env))
        }
        "ssh_copy" => {
            let local = arg(call, "local").ok_or_else(|| anyhow!("Missing 'local'"))?;
            let remote = arg(call, "remote").ok_or_else(|| anyhow!("Missing 'remote'"))?;
            let local_path = resolve_sandboxed_path(workspace, local)?;
            let mut local_s = local_path.display().to_string();
            if local.ends_with('/') && !local_s.ends_with('/') {
                local_s.push('/');
            }
            let t = ssh_target(state, &env, arg(call, "profile"))?;
            let (prog, ssh_args, extra) = ssh_base(&t)?;
            let ssh_cmd = std::iter::once(if prog == "sshpass" { "sshpass".to_string() } else { "ssh".to_string() })
                .chain(ssh_args.into_iter().map(|a| if a.contains(' ') { format!("'{a}'") } else { a }))
                .collect::<Vec<_>>()
                .join(" ");
            let dest = format!("{}@{}:{}", t.user, t.host, remote);
            let mut args = vec!["-az".to_string(), "--stats".to_string(), "--exclude".into(), "node_modules".into(), "--exclude".into(), ".git".into(), "-e".into(), ssh_cmd];
            if call.args.get("delete").and_then(|v| v.as_bool()).unwrap_or(false) {
                args.push("--delete".into());
            }
            if arg(call, "direction") == Some("download") {
                args.extend([dest, local_s]);
            } else {
                args.extend([local_s, dest]);
            }
            let r = run("rsync", &args, workspace, &extra, 1800).await?;
            Ok(scrub(&report(&r), &env))
        }
        "sql" => {
            let url = ["DATABASE_URL", "SUPABASE_DB_URL", "POSTGRES_URL", "DIRECT_URL", "POSTGRES_URL_NON_POOLING", "SUPABASE_DATABASE_URL"]
                .iter()
                .find_map(|k| env.get(*k))
                .cloned()
                .ok_or_else(|| anyhow!("No database URL in .env (DATABASE_URL / SUPABASE_DB_URL / POSTGRES_URL / DIRECT_URL)."))?;
            if !crate::agent::runner::binary_exists("psql") {
                return Err(anyhow!("`psql` is not installed (brew install libpq)."));
            }
            let mut args = vec!["-X".into(), "-v".into(), "ON_ERROR_STOP=1".into(), "--pset=pager=off".into(), "-d".into(), url];
            if let Some(file) = arg(call, "file") {
                args.extend(["-f".into(), resolve_sandboxed_path(workspace, file)?.display().to_string()]);
            } else {
                args.extend(["-c".into(), arg(call, "query").ok_or_else(|| anyhow!("Give 'query' or 'file'"))?.to_string()]);
            }
            let r = run("psql", &args, workspace, &[], 600).await?;
            Ok(scrub(&report(&r), &env))
        }
        "web_fetch" => {
            let url = arg(call, "url").ok_or_else(|| anyhow!("Missing 'url'"))?;
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(anyhow!("Only http(s) URLs"));
            }
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0) geminicode-agent")
                .build()?;
            let resp = client.get(url).send().await?;
            let status = resp.status();
            let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let body = resp.text().await?;
            let text = if ctype.contains("html") { html_to_text(&body) } else { body };
            Ok(format!("HTTP {status} · {ctype}\n{}", cap(&text, 24_000)))
        }
        "memory_save" => {
            let fact = arg(call, "fact").ok_or_else(|| anyhow!("Missing 'fact'"))?;
            let path = if arg(call, "scope") == Some("global") {
                memory_dir(state).join("global.md")
            } else {
                project_memory_file(state, workspace)
            };
            std::fs::create_dir_all(path.parent().ok_or_else(|| anyhow!("bad path"))?)?;
            let existing = std::fs::read_to_string(&path).unwrap_or_default();
            if existing.lines().any(|l| l.trim_start_matches("- ").trim() == fact) {
                return Ok("Already remembered.".into());
            }
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            use std::io::Write;
            writeln!(f, "- {fact}")?;
            Ok(format!("Remembered ({}).", if path.ends_with("global.md") { "global" } else { "this project" }))
        }
        "mcp_list" => {
            let cfg = mcp_config();
            if cfg.is_empty() {
                return Ok("No stdio MCP servers configured. Add them to ~/.geminicode/mcp.json as {\"mcpServers\": {\"name\": {\"command\": \"npx\", \"args\": [...], \"env\": {...}}}} (servers in ~/.claude.json and ~/.cursor/mcp.json are picked up too).".into());
            }
            Ok(cfg.keys().cloned().collect::<Vec<_>>().join("\n"))
        }
        "mcp_tools" | "mcp_call" => {
            let server = arg(call, "server").ok_or_else(|| anyhow!("Missing 'server'"))?;
            let cfgs = mcp_config();
            let cfg = cfgs.get(server).ok_or_else(|| anyhow!("Unknown MCP server '{server}'. Known: {}", cfgs.keys().cloned().collect::<Vec<_>>().join(", ")))?;
            if call.tool == "mcp_tools" {
                let res = mcp_request(cfg, "tools/list", json!({}), workspace).await?;
                let tools = res.get("tools").and_then(|t| t.as_array()).cloned().unwrap_or_default();
                Ok(tools
                    .iter()
                    .map(|t| format!(
                        "- {}: {}\n  input: {}",
                        t.get("name").and_then(|v| v.as_str()).unwrap_or("?"),
                        t.get("description").and_then(|v| v.as_str()).unwrap_or("").chars().take(300).collect::<String>(),
                        t.get("inputSchema").map(|s| s.to_string()).unwrap_or_default().chars().take(600).collect::<String>()
                    ))
                    .collect::<Vec<_>>()
                    .join("\n"))
            } else {
                let tool = arg(call, "tool").ok_or_else(|| anyhow!("Missing 'tool'"))?;
                let arguments = call.args.get("arguments").cloned().unwrap_or(json!({}));
                let res = mcp_request(cfg, "tools/call", json!({"name": tool, "arguments": arguments}), workspace).await?;
                let text = res
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|items| items.iter().filter_map(|i| i.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("\n"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| res.to_string());
                let err = res.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
                Ok(format!("{}{}", if err { "TOOL ERROR: " } else { "" }, cap(&text, 30_000)))
            }
        }
        other => Err(anyhow!("Unknown ops tool '{other}'")),
    }
}

pub async fn execute_ops_tool(state: &Arc<AppState>, workspace: &Path, call: &ToolCall, allow_shell: bool) -> ToolOutput {
    let started = std::time::Instant::now();
    let res = exec(state, workspace, call, allow_shell).await;
    let (success, output) = match res {
        Ok(o) => (true, o),
        Err(e) => (false, format!("Error: {e:#}")),
    };
    crate::eventlog::record("ops_tool", json!({ "tool": call.tool, "success": success, "elapsed_ms": started.elapsed().as_millis() as u64 }));
    ToolOutput { tool: call.tool.clone(), success, output, diff: None }
}

/// Requests that are operations (deploy, push, SSH, SQL, migrations...) rather than "write me an app".
/// These must run in the tool-using agent loop even when Build mode is on.
pub fn is_ops_request(prompt: &str) -> bool {
    let l = prompt.to_lowercase();
    let ops = regex::Regex::new(r"\b(deploy|redeploy|vercel|netlify|git push|push (it|this|that|to|the|my|changes)|pull (from|the latest)|git pull|commit|pull request|\bpr\b|github|gh |ssh|scp|rsync|vps|hostinger|server logs|migrations?|migrate|psql|run (the |this |a )?(sql|query|script|command|migration|tests?)|terminal|shell|mcp|supabase|database|env var|environment variable|install (the )?(cli|package|deps|dependencies)|docker|pm2|nginx|domain|dns|ssl|cron|(open|use|launch|with|in) [a-z' -]{0,40}browser|youtube|google (it|this|for)|search (google|youtube|the web)|go to [a-z0-9-]+\.[a-z]{2,}|navigate to|play (the|a|that) (first )?video|click (on )?(the )?)\b").expect("valid regex");
    let new_build = regex::Regex::new(r"\b(build|create|make|design|generate)\b[^.]{0,60}\b(app|site|website|page|landing|game|dashboard|platform|clone|ui|component)\b").expect("valid regex");
    ops.is_match(&l) && !new_build.is_match(&l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_secret_values() {
        let mut env = BTreeMap::new();
        env.insert("DB_PASS".to_string(), "hunter2-very-secret".to_string());
        env.insert("SHORT".to_string(), "ab".to_string());
        assert_eq!(scrub("pw=hunter2-very-secret ab", &env), "pw=[DB_PASS] ab");
    }

    #[test]
    fn picks_prefixed_env_keys() {
        let mut env = BTreeMap::new();
        env.insert("HOSTINGER_SSH_HOST".to_string(), "1.2.3.4".to_string());
        assert_eq!(env_pick(&env, None, &["SSH_HOST"]).map(String::as_str), Some("1.2.3.4"));
        assert_eq!(env_pick(&env, Some("hostinger"), &["SSH_HOST"]).map(String::as_str), Some("1.2.3.4"));
    }

    #[test]
    fn routes_ops_requests_to_agent_loop() {
        assert!(is_ops_request("deploy it to vercel"));
        assert!(is_ops_request("push my changes to github"));
        assert!(is_ops_request("apply the migrations on my hostinger server over ssh"));
        assert!(!is_ops_request("build a landing page for my saas with a database section"));
        assert!(!is_ops_request("make the hero bigger"));
        assert!(is_ops_request("Yo, I want you to open your browser, go to YouTube, look up Beard Meets Food, and play the first video."));
        assert!(is_ops_request("Dude, literally use your own installed built-in browser"));
    }

    #[test]
    fn html_becomes_text() {
        let t = html_to_text("<html><head><title>x</title></head><body><script>bad()</script><h1>Hi</h1><p>a &amp; b</p></body></html>");
        assert!(t.contains("Hi"));
        assert!(t.contains("a & b"));
        assert!(!t.contains("bad()"));
    }
}
