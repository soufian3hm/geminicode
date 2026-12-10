//! Parallel repair: collect every compiler/type error in one pass, group them by file, and fix all broken
//! files at the same time with several Gemini workers (each in its own background tab, across accounts).
//! Files that other broken files import are fixed first, so consumers are repaired against the final API.
//! Works for any project with a whole-project checker: TypeScript (`tsc`), Rust (`cargo check`), Go
//! (`go vet`), Python (`pyright`/`mypy` when installed), and falls back to parsing whatever build output we have.

use crate::state::{AppState, UiEvent};
use regex::Regex;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

/// The whole-project checker for this workspace, if one exists.
pub fn diagnostics_command(ws: &Path) -> Option<String> {
    let has = |p: &str| ws.join(p).exists();
    if has("tsconfig.json") && has("node_modules/typescript") {
        return Some("node node_modules/typescript/bin/tsc --noEmit --pretty false -p .".into());
    }
    if has("Cargo.toml") {
        return Some("cargo check --all-targets --message-format short 2>&1".into());
    }
    if has("go.mod") {
        return Some("go vet ./... 2>&1".into());
    }
    if (has("pyproject.toml") || has("requirements.txt")) && crate::agent::runner::binary_exists("pyright") {
        return Some("pyright --outputjson >/dev/null; pyright 2>&1".into());
    }
    None
}

/// `path → error lines`, for files inside the workspace (never node_modules / target / build output).
pub fn errors_by_file(ws: &Path, output: &str) -> BTreeMap<String, Vec<String>> {
    // tsc:            src/a.tsx(12,5): error TS2322: ...
    // short formats:  src/main.rs:3:5: error[E0425]: ...   ./pkg/x.go:10:2: ...   a.py:4:1 - error: ...
    let ts = Regex::new(r"^\s*([^\s(][^(\n]*?\.[A-Za-z0-9]+)\((\d+),(\d+)\):\s*(error.*)$").expect("valid regex");
    let short = Regex::new(r"^\s*([^\s:][^:\n]*?\.[A-Za-z0-9]+):(\d+):(\d+):?\s*-?\s*((?:error|Error|E\d|\[E).*)$").expect("valid regex");
    let rust_arrow = Regex::new(r"^\s*-->\s*([^:\s]+\.rs):(\d+):(\d+)").expect("valid regex");
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let canon = ws.canonicalize().unwrap_or_else(|_| ws.to_path_buf());
    let mut pending_rust_msg: Option<String> = None;
    let mut last_key: Option<String> = None;
    for line in output.lines() {
        // tsc continues one error over indented lines ("  Property 'x' does not exist on type ..."): keep them.
        if line.starts_with("  ") && !line.trim().is_empty() && ts.captures(line).is_none() {
            if let Some(k) = &last_key {
                if let Some(last) = out.get_mut(k).and_then(|v| v.last_mut()) {
                    if last.len() < 1200 {
                        last.push_str(" | ");
                        last.push_str(line.trim());
                    }
                }
            }
            continue;
        }
        if line.trim_start().starts_with("error") && !line.contains("aborting due to") && !line.contains("could not compile") {
            pending_rust_msg = Some(line.trim().to_string());
        }
        let hit = ts
            .captures(line)
            .map(|c| (c[1].to_string(), format!("line {}:{} {}", &c[2], &c[3], c[4].trim())))
            .or_else(|| short.captures(line).map(|c| (c[1].to_string(), format!("line {}:{} {}", &c[2], &c[3], c[4].trim()))))
            .or_else(|| {
                rust_arrow.captures(line).map(|c| {
                    (c[1].to_string(), format!("line {}:{} {}", &c[2], &c[3], pending_rust_msg.clone().unwrap_or_default()))
                })
            });
        let Some((raw, msg)) = hit else {
            last_key = None;
            continue;
        };
        let raw = raw.trim().trim_start_matches("./").to_string();
        let abs = if Path::new(&raw).is_absolute() { PathBuf::from(&raw) } else { ws.join(&raw) };
        let Ok(abs) = abs.canonicalize() else { continue };
        let Ok(rel) = abs.strip_prefix(&canon) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if rel.starts_with("node_modules/") || rel.starts_with("target/") || rel.starts_with(".next/") || rel.starts_with("dist/") {
            continue;
        }
        let v = out.entry(rel.clone()).or_default();
        if !v.contains(&msg) {
            v.push(msg);
            last_key = Some(rel);
        } else {
            last_key = None;
        }
    }
    out
}

/// Local modules a source file imports, as workspace-relative paths that exist.
pub fn local_imports(ws: &Path, file: &str, body: &str) -> Vec<String> {
    let re = Regex::new(r#"(?:from\s+|import\s*\(\s*|require\(\s*|import\s+)["']([^"']+)["']"#).expect("valid regex");
    let rust_mod = Regex::new(r"(?m)^\s*(?:pub\s+)?(?:mod|use)\s+(?:crate::)?([a-z_][a-z0-9_]*)").expect("valid regex");
    let dir = Path::new(file).parent().unwrap_or(Path::new(""));
    let mut out = BTreeSet::new();
    let exts = ["", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".d.ts", "/index.ts", "/index.tsx", "/index.js"];
    for c in re.captures_iter(body) {
        let spec = &c[1];
        let base = if let Some(rest) = spec.strip_prefix("@/") {
            if ws.join("src").is_dir() { PathBuf::from("src").join(rest) } else { PathBuf::from(rest) }
        } else if let Some(rest) = spec.strip_prefix("~/") {
            PathBuf::from("src").join(rest)
        } else if spec.starts_with('.') {
            dir.join(spec)
        } else {
            continue;
        };
        for e in exts {
            let cand = PathBuf::from(format!("{}{e}", base.display()));
            let norm = normalize(&cand);
            if ws.join(&norm).is_file() {
                out.insert(norm.to_string_lossy().replace('\\', "/"));
                break;
            }
        }
    }
    if file.ends_with(".rs") {
        for c in rust_mod.captures_iter(body) {
            for cand in [format!("src/{}.rs", &c[1]), format!("src/{}/mod.rs", &c[1])] {
                if ws.join(&cand).is_file() && cand != file {
                    out.insert(cand);
                }
            }
        }
    }
    out.into_iter().filter(|p| p != file).collect()
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn numbered(body: &str) -> String {
    body.lines().enumerate().map(|(i, l)| format!("{:>4} | {l}", i + 1)).collect::<Vec<_>>().join("\n")
}

/// Pulls the fixed file out of a reply: the fenced block under `### path`, else the largest fenced block.
pub fn extract_file(reply: &str, path: &str) -> Option<String> {
    let fence = Regex::new(r"(?s)```[^\n]*\n(.*?)\n```").expect("valid regex");
    let blocks: Vec<(usize, String)> = fence.captures_iter(reply).map(|c| (c.get(0).map(|m| m.start()).unwrap_or(0), c[1].to_string())).collect();
    if blocks.is_empty() {
        return None;
    }
    if let Some(h) = reply.find(&format!("### {path}")) {
        if let Some((_, b)) = blocks.iter().find(|(start, _)| *start > h) {
            return Some(b.clone());
        }
    }
    blocks.into_iter().map(|(_, b)| b).max_by_key(|b| b.len())
}

/// Splits broken files into rounds: files imported by other broken files ("providers") first.
pub fn order_in_tiers(ws: &Path, broken: &BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
    let mut imported_by_broken: BTreeSet<String> = BTreeSet::new();
    for f in broken.keys() {
        let body = std::fs::read_to_string(ws.join(f)).unwrap_or_default();
        for dep in local_imports(ws, f, &body) {
            if broken.contains_key(&dep) {
                imported_by_broken.insert(dep);
            }
        }
    }
    let providers: Vec<String> = broken.keys().filter(|f| imported_by_broken.contains(*f)).cloned().collect();
    let consumers: Vec<String> = broken.keys().filter(|f| !imported_by_broken.contains(*f)).cloned().collect();
    [providers, consumers].into_iter().filter(|t| !t.is_empty()).collect()
}

fn fix_prompt(ws: &Path, file: &str, errors: &[String], is_provider: bool, installed: &str, attempt_note: &str) -> String {
    let body = std::fs::read_to_string(ws.join(file)).unwrap_or_default();
    let mut deps = String::new();
    for dep in local_imports(ws, file, &body) {
        if deps.len() > 45_000 {
            break;
        }
        let Ok(d) = std::fs::read_to_string(ws.join(&dep)) else { continue };
        let clipped: String = d.chars().take(9000).collect();
        deps.push_str(&format!("\n### {dep}\n```\n{clipped}\n```\n"));
    }
    let role = if is_provider {
        "Other files import this one. Keep every export they use working (add a missing export rather than renaming or removing one)."
    } else {
        "The modules it imports (shown below) are the source of truth: change THIS file to match their real exports, prop types and data shapes. Never invent exports that don't exist there."
    };
    format!(
        r#"Fix every error in `{file}`. You only fix this one file; other files are being fixed at the same time.
{role}
{attempt_note}
Errors reported by the project's checker:
{errs}
{installed}
Current `{file}` (line numbers added for reference only, don't include them):
```
{numbered}
```

Modules it imports, exactly as they are on disk now:
{deps}

Fix the ROOT CAUSE with correct types (no `any`, no `@ts-ignore`/`@ts-expect-error`, no `#[allow]`, no deleting features to silence errors). Tests are the specification: never rename, remove or change the signature of a function, export or route that a test file uses; fix the implementation so the tests pass (change a test only if it contradicts the user's request). Reply with the COMPLETE corrected file in ONE fenced code block with `### {file}` right above it."#,
        errs = errors.iter().take(60).map(|e| format!("- {e}")).collect::<Vec<_>>().join("\n"),
        numbered = numbered(&body),
        deps = if deps.is_empty() { "(none)".into() } else { deps },
    )
}

struct Pool {
    state: Arc<AppState>,
    chat_id: String,
    ws: PathBuf,
    jobs: Mutex<VecDeque<(String, String)>>,
    fixed: Mutex<Vec<String>>,
    failed: Mutex<Vec<String>>,
}

async fn pool_worker(pool: Arc<Pool>, w: usize) -> (Option<String>, bool) {
    let st = &pool.state;
    let mut thread: Option<String> = None;
    let mut clean = true;
    while !st.is_stopped() {
        let Some((file, prompt)) = pool.jobs.lock().await.pop_front() else { break };
        let sid = format!("subagent_{}", Uuid::new_v4());
        match st.browser.send_prompt_with_auto_heal(st, &pool.chat_id, &sid, thread.as_deref(), &prompt, &[], "parallel_repair").await {
            Ok(res) => {
                if let Some(u) = res.gemini_url.as_ref().filter(|u| u.contains("/app/")) {
                    thread = Some(u.clone());
                }
                let new_body = extract_file(&res.markdown, &file).filter(|b| b.trim().len() > 20);
                match new_body {
                    Some(b) if crate::agent::harvester::vet_file_content(&file, &b).is_none() => {
                        let _ = std::fs::write(pool.ws.join(&file), if b.ends_with('\n') { b } else { format!("{b}\n") });
                        pool.fixed.lock().await.push(file);
                    }
                    _ => {
                        clean = false;
                        pool.failed.lock().await.push(file);
                    }
                }
            }
            Err(e) => {
                crate::eventlog::record("repair_worker_error", json!({ "worker": w, "file": file, "error": format!("{e:#}") }));
                if thread.is_none() {
                    // Can't reach Gemini from this tab/account: hand the job back and retire.
                    pool.jobs.lock().await.push_back((file, prompt));
                    return (None, false);
                }
                clean = false;
                pool.failed.lock().await.push(file);
            }
        }
    }
    (thread, clean)
}

/// Runs one batch of `(file, prompt)` jobs across parallel worker tabs. Returns the files rewritten.
async fn run_pool(state: &Arc<AppState>, chat_id: &str, ws: &Path, jobs: Vec<(String, String)>) -> Vec<String> {
    let main = state.effective_account_id().await;
    let mut accounts = state.db.list_accounts().unwrap_or_default();
    accounts.sort_by_key(|a| a.id != main);
    if accounts.is_empty() || jobs.is_empty() {
        return Vec::new();
    }
    let workers = jobs.len().min(accounts.len() * 4).min(10);
    let pool = Arc::new(Pool {
        state: state.clone(),
        chat_id: chat_id.to_string(),
        ws: ws.to_path_buf(),
        jobs: Mutex::new(jobs.into_iter().collect()),
        fixed: Mutex::new(Vec::new()),
        failed: Mutex::new(Vec::new()),
    });
    let mut handles = Vec::new();
    for w in 0..workers {
        let acct = accounts[w % accounts.len()].clone();
        let pool = pool.clone();
        handles.push(tokio::spawn(crate::state::PINNED_ACCOUNT.scope(acct.id.clone(), async move {
            tokio::time::sleep(std::time::Duration::from_millis(500 * w as u64)).await;
            let st = pool.state.clone();
            let chrome = st.browser.chrome_for_account(&acct).await;
            let Ok(tab) = chrome.open_worker_tab().await else { return };
            let (thread, clean) = crate::state::WORKER_TAB.scope(tab.clone(), pool_worker(pool.clone(), w)).await;
            if thread.is_some() && clean {
                crate::state::WORKER_TAB.scope(tab.clone(), async { st.browser.delete_current_gemini_conversation(&st).await }).await;
            }
            chrome.close_worker_tab(&tab).await;
        })));
    }
    for h in handles {
        let _ = h.await;
    }
    // Anything no worker could take (all tabs failed) is left for the caller's sequential repair.
    let fixed = pool.fixed.lock().await.clone();
    fixed
}

pub struct SweepResult {
    pub fixed_files: Vec<String>,
    pub waves: usize,
    pub errors_before: usize,
    pub errors_after: usize,
}

/// Repeats "check everything → fix all broken files in parallel" until the checker is clean, stops making
/// progress, or the user stops. The caller then runs the full build/launch verification.
pub async fn parallel_repair_sweep(
    state: &Arc<AppState>,
    chat_id: &str,
    ws: &Path,
    build_output: &str,
    installed: &str,
) -> SweepResult {
    let cmd = diagnostics_command(ws);
    let mut fixed_files = Vec::new();
    let mut waves = 0usize;
    let mut best = usize::MAX;
    let mut stalls = 0usize;
    let mut errors_before = 0usize;
    let mut last_errors: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut errors_after;
    loop {
        let output = match &cmd {
            Some(c) => crate::agent::runner::run_logged_command(Some(state), Some(chat_id), ws, c, 600)
                .await
                .map(|r| r.output)
                .unwrap_or_default(),
            None if waves == 0 => build_output.to_string(),
            None => String::new(),
        };
        let broken = errors_by_file(ws, &output);
        let count: usize = broken.values().map(Vec::len).sum();
        if waves == 0 {
            errors_before = count;
        }
        errors_after = count;
        crate::eventlog::record("repair_sweep", json!({ "chat_id": chat_id, "wave": waves, "errors": count, "files": broken.len() }));
        if broken.is_empty() || state.is_stopped() || waves >= 8 || (cmd.is_none() && waves >= 1) {
            break;
        }
        if count < best {
            best = count;
            stalls = 0;
        } else {
            stalls += 1;
            if stalls >= 2 {
                break;
            }
        }
        waves += 1;
        let tiers = order_in_tiers(ws, &broken);
        let n_tiers = tiers.len();
        for (ti, tier) in tiers.into_iter().enumerate() {
            if state.is_stopped() {
                break;
            }
            let is_provider = n_tiers == 2 && ti == 0;
            state.emit(UiEvent::BuildPhase {
                chat_id: chat_id.to_string(),
                phase: "repairing".into(),
                title: format!("Parallel repair · wave {waves}"),
                detail: format!(
                    "{count} errors in {} files · fixing {} {} at once",
                    broken.len(),
                    tier.len(),
                    if is_provider { "shared files" } else { "files" }
                ),
                progress_pct: 88,
                model_used: String::new(),
                workspace_dir: ws.display().to_string(),
                files_done: fixed_files.len(),
                files_total: broken.len(),
            });
            let jobs: Vec<(String, String)> = tier
                .iter()
                .map(|f| {
                    let same = last_errors.get(f).map(|prev| prev == &broken[f]).unwrap_or(false);
                    let note = if same {
                        "IMPORTANT: the previous fix for this file did not change these errors. Take a different approach.".to_string()
                    } else {
                        String::new()
                    };
                    let inst = if installed.is_empty() { String::new() } else { format!("Installed versions (use THEIR current APIs): {installed}\n") };
                    (f.clone(), fix_prompt(ws, f, &broken[f], is_provider, &inst, &note))
                })
                .collect();
            let done = run_pool(state, chat_id, ws, jobs).await;
            for f in done {
                if !fixed_files.contains(&f) {
                    fixed_files.push(f);
                }
            }
        }
        last_errors = broken;
    }
    SweepResult { fixed_files, waves, errors_before, errors_after }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsc_and_short_formats() {
        let dir = std::env::temp_dir().join(format!("repair_t_{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src/app")).unwrap();
        std::fs::write(dir.join("src/app/page.tsx"), "x").unwrap();
        std::fs::write(dir.join("src/main.rs"), "x").unwrap();
        let out = "src/app/page.tsx(3,9): error TS2322: Type 'x' is not assignable.\nsrc/main.rs:3:5: error[E0425]: cannot find value `y`\nnode_modules/a/b.d.ts(1,1): error TS1: z\n";
        let m = errors_by_file(&dir, out);
        assert_eq!(m.len(), 2);
        assert!(m["src/app/page.tsx"][0].contains("TS2322"));
        assert!(m["src/main.rs"][0].contains("E0425"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn providers_come_first() {
        let dir = std::env::temp_dir().join(format!("repair_o_{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src/types")).unwrap();
        std::fs::create_dir_all(dir.join("src/app")).unwrap();
        std::fs::write(dir.join("src/types/atlas.ts"), "export type A = 1").unwrap();
        std::fs::write(dir.join("src/app/page.tsx"), "import { A } from '@/types/atlas'").unwrap();
        let mut broken = BTreeMap::new();
        broken.insert("src/types/atlas.ts".to_string(), vec!["e".to_string()]);
        broken.insert("src/app/page.tsx".to_string(), vec!["e".to_string()]);
        let tiers = order_in_tiers(&dir, &broken);
        assert_eq!(tiers, vec![vec!["src/types/atlas.ts".to_string()], vec!["src/app/page.tsx".to_string()]]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extracts_headed_block() {
        let r = "intro\n```ts\nsmall\n```\n### src/a.ts\n```ts\nreal body here\n```";
        assert_eq!(extract_file(r, "src/a.ts").as_deref(), Some("real body here"));
    }
}

#[cfg(test)]
mod live_probe {
    /// `REPAIR_PROBE_DIR=/path cargo test live_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_real_project() {
        let Ok(dir) = std::env::var("REPAIR_PROBE_DIR") else { return };
        let ws = std::path::Path::new(&dir);
        let cmd = super::diagnostics_command(ws).expect("checker");
        let out = std::process::Command::new("sh").arg("-c").arg(&cmd).current_dir(ws).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        let m = super::errors_by_file(ws, &text);
        println!("files={} errors={}", m.len(), m.values().map(Vec::len).sum::<usize>());
        let tiers = super::order_in_tiers(ws, &m);
        for (i, t) in tiers.iter().enumerate() {
            println!("tier {i}: {} files e.g. {:?}", t.len(), &t[..t.len().min(4)]);
        }
        if let Some((f, e)) = m.iter().find(|(f, _)| f.contains("fleet/page")) {
            println!("{f}: {}", e[..e.len().min(2)].join("\n  "));
        }
    }
}
