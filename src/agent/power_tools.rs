//! Research, planning, memory and system tools: web_search, web_fetch, package_version,
//! todo_write, memory_save / memory_recall, free_port.

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Quality bar added to every request the agent receives.
pub const QUALITY_BAR: &str = "[Quality bar, always on] Build this the way the best product teams (Stripe, Linear, Vercel, Notion, Anthropic) would ship it: precise, production-grade engineering on both backend and frontend, and a polished, intentional interface. No AI-slop patterns: no generic purple-gradient heroes, no filler icon-card grids, no placeholder copy, no fake data where real data or schemas are asked for, no TODOs or stubs. Use the latest stable versions of every library and framework (check the real latest version, never guess). Follow the user's own requirements, style and customisations exactly; this bar never overrides what they asked for.";

pub const POWER_TOOLS_DOC: &str = r#"- `web_search` (`{"query": "exact error text"}`): LAST RESORT only. You already have Google Search built in, so use your own search first; call this only when that failed to find a fix (an error that survived two attempts, a very new or obscure package).
- `web_fetch` (`{"url": "https://...", "max_chars": 20000}`): a page as clean text (docs, changelogs, GitHub issues).
- `package_version` (`{"name": "react", "registry": "npm|crates|pypi"}`): latest published version. Never guess versions.
- `todo_write` (`{"todos": [{"content": "Add auth route", "status": "pending|in_progress|completed"}]}`): keep a visible checklist for multi-step work; update it as you go (one item in_progress).
- `memory_save` (`{"fact": "Team uses pnpm, not npm"}`): remember a durable project fact or user preference across sessions. `memory_recall` (`{}`) lists them (they are also in this prompt).
- `free_port` (`{"port": 3000}`): kills whatever process listens on that port."#;

pub fn is_power_tool(name: &str) -> bool {
    matches!(name, "web_search" | "web_fetch" | "package_version" | "todo_write" | "memory_save" | "memory_recall" | "free_port")
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15")
        .timeout(Duration::from_secs(25))
        .build()?)
}

fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty())
}

/// Strips scripts, styles and tags; decodes common entities; collapses whitespace.
pub fn html_to_text(html: &str) -> String {
    let re_drop = regex::Regex::new(r"(?is)<(script|style|noscript|svg|head)[^>]*>.*?</\s*(script|style|noscript|svg|head)\s*>").unwrap();
    let re_block = regex::Regex::new(r"(?i)</?(p|div|br|li|h[1-6]|tr|section|article|pre|ul|ol|table)[^>]*>").unwrap();
    let re_tag = regex::Regex::new(r"(?s)<[^>]+>").unwrap();
    let t = re_drop.replace_all(html, " ");
    let t = re_block.replace_all(&t, "\n");
    let t = re_tag.replace_all(&t, "");
    let t = t
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'");
    let mut out = String::new();
    let mut blank = 0;
    for line in t.lines() {
        let l = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if l.is_empty() {
            blank += 1;
            if blank == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank = 0;
            out.push_str(&l);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// DuckDuckGo's HTML endpoint: no key needed.
pub fn parse_ddg(html: &str) -> Vec<(String, String, String)> {
    let re = regex::Regex::new(r#"(?s)class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>.*?class="result__snippet"[^>]*>(.*?)</a>"#).unwrap();
    let tag = regex::Regex::new(r"<[^>]+>").unwrap();
    re.captures_iter(html)
        .filter_map(|c| {
            let mut href = c[1].to_string();
            if let Some(i) = href.find("uddg=") {
                href = url_decode(href[i + 5..].split('&').next().unwrap_or(""));
            }
            if href.starts_with("//") {
                href = format!("https:{href}");
            }
            if href.contains("duckduckgo.com/y.js") {
                return None;
            }
            let clean = |x: &str| html_to_text(&tag.replace_all(x, "")).replace('\n', " ");
            Some((clean(&c[2]), href, clean(&c[3])))
        })
        .collect()
}

fn memory_path(workspace: &Path) -> PathBuf {
    workspace.join(".geminicode").join("memory.md")
}

/// Saved facts, for the system prompt.
pub fn memory_block(workspace: &Path) -> String {
    let global = dirs::home_dir().map(|h| h.join(".geminicode/memory.md"));
    let mut out = String::new();
    for p in [global, Some(memory_path(workspace))].into_iter().flatten() {
        if let Ok(t) = std::fs::read_to_string(&p) {
            if !t.trim().is_empty() {
                out.push_str(t.trim());
                out.push('\n');
            }
        }
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("Remembered facts about this user and project (follow them):\n{out}\n")
    }
}

pub async fn execute(workspace: &Path, tool: &str, args: &Value) -> Result<String> {
    match tool {
        "web_search" => {
            let q = s(args, "query").ok_or_else(|| anyhow!("Missing 'query'"))?;
            let html = client()?
                .post("https://html.duckduckgo.com/html/")
                .form(&[("q", q)])
                .send()
                .await?
                .text()
                .await?;
            let res = parse_ddg(&html);
            if res.is_empty() {
                return Err(anyhow!("No results (the search service may be rate-limiting); try web_fetch on a known docs URL"));
            }
            Ok(res
                .iter()
                .take(8)
                .enumerate()
                .map(|(i, (t, u, sn))| format!("{}. {t}\n   {u}\n   {sn}", i + 1))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "web_fetch" => {
            let url = s(args, "url").ok_or_else(|| anyhow!("Missing 'url'"))?;
            let url = crate::browser::devpane::strip_link_markup(url);
            let url = if url.starts_with("http") { url } else { format!("https://{url}") };
            let max = args.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(20_000).clamp(1000, 80_000) as usize;
            let resp = client()?.get(&url).send().await?;
            let status = resp.status();
            let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let body = resp.text().await?;
            let mut text = if ctype.contains("html") { html_to_text(&body) } else { body };
            if text.len() > max {
                let mut cut = max;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
                text.push_str("\n…(truncated; pass a larger max_chars)");
            }
            Ok(format!("{url} (HTTP {})\n\n{text}", status.as_u16()))
        }
        "package_version" => {
            let name = s(args, "name").ok_or_else(|| anyhow!("Missing 'name'"))?;
            let reg = s(args, "registry").unwrap_or("npm");
            let c = client()?;
            let v = match reg {
                "crates" | "cargo" => {
                    let j: Value = c.get(format!("https://crates.io/api/v1/crates/{name}")).send().await?.json().await?;
                    j["crate"]["max_stable_version"].as_str().map(String::from)
                }
                "pypi" | "pip" => {
                    let j: Value = c.get(format!("https://pypi.org/pypi/{name}/json")).send().await?.json().await?;
                    j["info"]["version"].as_str().map(String::from)
                }
                _ => {
                    let j: Value = c.get(format!("https://registry.npmjs.org/{name}/latest")).send().await?.json().await?;
                    j["version"].as_str().map(String::from)
                }
            };
            v.map(|v| format!("{name} latest on {reg}: {v}")).ok_or_else(|| anyhow!("Package '{name}' not found on {reg}"))
        }
        "todo_write" => {
            let todos = args.get("todos").and_then(|v| v.as_array()).ok_or_else(|| anyhow!("Missing 'todos' array"))?;
            let mut lines = Vec::new();
            for t in todos {
                let c = t.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
                let mark = match t.get("status").and_then(|v| v.as_str()).unwrap_or("pending") {
                    "completed" | "done" => "[x]",
                    "in_progress" => "[>]",
                    _ => "[ ]",
                };
                if !c.is_empty() {
                    lines.push(format!("{mark} {c}"));
                }
            }
            let body = lines.join("\n");
            let p = workspace.join(".geminicode").join("todo.md");
            if let Some(d) = p.parent() {
                tokio::fs::create_dir_all(d).await?;
            }
            tokio::fs::write(&p, &body).await?;
            Ok(format!("Plan updated:\n{body}"))
        }
        "memory_save" => {
            let fact = s(args, "fact").ok_or_else(|| anyhow!("Missing 'fact'"))?;
            let p = memory_path(workspace);
            if let Some(d) = p.parent() {
                tokio::fs::create_dir_all(d).await?;
            }
            let mut cur = tokio::fs::read_to_string(&p).await.unwrap_or_default();
            let line = format!("- {}", fact.replace('\n', " "));
            if cur.lines().any(|l| l.trim() == line) {
                return Ok("Already remembered".into());
            }
            cur.push_str(&line);
            cur.push('\n');
            tokio::fs::write(&p, cur).await?;
            Ok(format!("Remembered: {fact}"))
        }
        "memory_recall" => {
            let b = memory_block(workspace);
            Ok(if b.is_empty() { "Nothing remembered yet".into() } else { b })
        }
        "free_port" => {
            let port = args.get("port").and_then(|v| v.as_u64()).ok_or_else(|| anyhow!("Missing 'port'"))?;
            if cfg!(windows) {
                let me = std::process::id();
                let ps = format!("$p = (Get-NetTCPConnection -LocalPort {port} -State Listen -ErrorAction SilentlyContinue).OwningProcess | Sort-Object -Unique | Where-Object {{ $_ -ne {me} }}; if ($p) {{ $p | ForEach-Object {{ Stop-Process -Id $_ -Force }}; 'Freed port {port} (killed ' + ($p -join ', ') + ')' }} else {{ 'Port {port} is already free' }}");
                let out = tokio::process::Command::new("powershell").args(["-NoProfile", "-Command", &ps]).output().await?;
                return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
            }
            let out = tokio::process::Command::new("lsof").args(["-ti", &format!("tcp:{port}"), "-sTCP:LISTEN"]).output().await?;
            let pids: Vec<String> = String::from_utf8_lossy(&out.stdout).split_whitespace().map(String::from).collect();
            if pids.is_empty() {
                return Ok(format!("Port {port} is already free"));
            }
            let me = std::process::id().to_string();
            if pids.contains(&me) {
                return Err(anyhow!("Port {port} belongs to GeminiCode itself"));
            }
            tokio::process::Command::new("kill").arg("-9").args(&pids).status().await?;
            Ok(format!("Freed port {port} (killed {})", pids.join(", ")))
        }
        other => Err(anyhow!("Unknown tool {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_text_and_ddg() {
        assert_eq!(html_to_text("<p>Hi&amp;<script>x()</script> <b>there</b></p>"), "Hi& there");
        let h = r#"<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fvite.dev%2Fguide&rut=1">Vite <b>Guide</b></a> <a class="result__snippet" href="x">Next gen tooling</a>"#;
        let r = parse_ddg(h);
        assert_eq!(r[0].1, "https://vite.dev/guide");
        assert_eq!(r[0].0, "Vite Guide");
    }

    #[tokio::test]
    async fn memory_and_todo() {
        let d = std::env::temp_dir().join(format!("gc-mem-{}", std::process::id()));
        execute(&d, "memory_save", &serde_json::json!({"fact": "uses pnpm"})).await.unwrap();
        assert!(memory_block(&d).contains("uses pnpm"));
        let t = execute(&d, "todo_write", &serde_json::json!({"todos": [{"content": "a", "status": "completed"}, {"content": "b", "status": "in_progress"}]})).await.unwrap();
        assert!(t.contains("[x] a") && t.contains("[>] b"));
        let _ = std::fs::remove_dir_all(d);
    }
}

#[cfg(test)]
mod live {
    #[tokio::test]
    #[ignore]
    async fn live_net() {
        let d = std::env::temp_dir();
        for (t, a) in [
            ("web_search", serde_json::json!({"query": "vite documentation"})),
            ("web_fetch", serde_json::json!({"url": "https://example.com"})),
            ("package_version", serde_json::json!({"name": "react"})),
            ("package_version", serde_json::json!({"name": "serde", "registry": "crates"})),
        ] {
            let r = super::execute(&d, t, &a).await;
            println!("== {t}: {}", r.as_ref().map(|s| s.chars().take(200).collect::<String>()).unwrap_or_else(|e| format!("ERR {e}")));
            assert!(r.is_ok(), "{t} failed");
        }
    }
}
