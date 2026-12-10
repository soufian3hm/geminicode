//! "Latest version of everything" enforcement.
//!
//! Past builds pinned stale versions from model memory (Next.js 15.1 when 16.x was current, Tailwind v3
//! configs mixed with v4 imports), which caused build failures and wasted repair rounds. Three layers fix it:
//! 1. `LATEST_VERSIONS_RULE`: hard rules added to every agent prompt.
//! 2. `registry_snapshot`: real current versions fetched from the npm registry and pasted into prompts,
//!    so the model never has to guess a version number.
//! 3. `pin_package_json_to_latest`: before installing, every npm dependency in `package.json` is
//!    rewritten to `^<latest published version>`, whatever the model wrote.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::process::Command;

pub const LATEST_VERSIONS_RULE: &str = r#"HARD RULES — LATEST VERSIONS ONLY (no exceptions, for every language, framework, package, crate, gem, module, toolchain, Docker image and CLI):
- Always use the newest stable release that exists TODAY. Your memory of version numbers is outdated: never write a version from memory. Use the "Live registry versions" list when given; otherwise use `latest`, an unpinned dependency, or the ecosystem's add command (`npm install pkg@latest`, `bun add pkg`, `cargo add crate`, `uv add pkg` / unpinned requirements, `go get pkg@latest`).
- Use the newest APIs and conventions of that latest major version, not older ones: e.g. Next.js App Router with async `params`, React 19, Tailwind CSS v4 (`@import "tailwindcss";` + `@tailwindcss/postcss`, NO `tailwind.config` and NO `@tailwind base;` directives), `motion` (`motion/react`) instead of `framer-motion`, ESLint flat config, Rust edition 2024, Python 3.13+ syntax.
- Never mix major versions (e.g. Tailwind v3 config with v4 CSS). Keep paired packages aligned (`react` = `react-dom`, `next` = `eslint-config-next`, `@types/react` matching React).
- When the user asks to update/upgrade something, move it to the newest version AND apply the migration steps that version requires (renamed APIs, config changes), then say exactly which versions changed."#;

/// Packages whose current versions are pasted into prompts for JS/TS projects.
const JS_BASELINE: &[&str] = &[
    "next", "react", "react-dom", "typescript", "tailwindcss", "@tailwindcss/postcss", "vite",
    "@vitejs/plugin-react", "motion", "lucide-react", "eslint", "eslint-config-next", "@types/react",
    "@types/react-dom", "@types/node", "zod",
];

const CACHE_TTL: Duration = Duration::from_secs(60 * 60);

static CACHE: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);

fn cached(pkg: &str) -> Option<String> {
    let guard = CACHE.lock().ok()?;
    let (at, v) = guard.as_ref()?.get(pkg)?;
    (at.elapsed() < CACHE_TTL).then(|| v.clone())
}

fn remember(pkg: &str, version: &str) {
    if let Ok(mut guard) = CACHE.lock() {
        guard.get_or_insert_with(HashMap::new).insert(pkg.to_string(), (Instant::now(), version.to_string()));
    }
}

/// Valid npm package name (blocks shell/argument injection before it reaches `npm view`).
fn is_npm_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 214
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "@/._-".contains(c))
}

/// Latest published version of one npm package, or `None` if npm is missing/offline/unknown package.
pub async fn latest_npm(pkg: &str) -> Option<String> {
    if !is_npm_name(pkg) {
        return None;
    }
    if let Some(v) = cached(pkg) {
        return Some(v);
    }
    let fut = Command::new("npm")
        .args(["view", pkg, "version", "--silent"])
        .env("PATH", crate::agent::runner::enriched_env_path())
        .stdin(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(15), fut).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().lines().last()?.trim().to_string();
    if v.is_empty() || !v.chars().next()?.is_ascii_digit() {
        return None;
    }
    remember(pkg, &v);
    Some(v)
}

async fn latest_many(pkgs: &[String]) -> HashMap<String, String> {
    let mut set = tokio::task::JoinSet::new();
    for p in pkgs.iter().cloned() {
        set.spawn(async move { latest_npm(&p).await.map(|v| (p, v)) });
    }
    let mut out = HashMap::new();
    while let Some(r) = set.join_next().await {
        if let Ok(Some((p, v))) = r {
            out.insert(p, v);
        }
    }
    out
}

fn looks_like_js(prompt: &str, workspace: &Path) -> bool {
    if workspace.join("package.json").is_file() {
        return true;
    }
    let l = prompt.to_lowercase();
    ["next", "react", "vite", "tailwind", "node", "typescript", "javascript", "bun", "svelte", "vue", "astro", "landing", "website", "web app", "saas", "dashboard"]
        .iter()
        .any(|k| l.contains(k))
}

/// A prompt block listing the real current versions of the packages this build is likely to use.
/// Empty when not a JS project or the registry is unreachable.
pub async fn registry_snapshot(prompt: &str, workspace: &Path) -> String {
    if !looks_like_js(prompt, workspace) || !crate::agent::runner::binary_exists("npm") {
        return String::new();
    }
    let mut pkgs: Vec<String> = JS_BASELINE.iter().map(|s| s.to_string()).collect();
    for name in package_json_deps(workspace).into_keys() {
        if !pkgs.contains(&name) {
            pkgs.push(name);
        }
    }
    pkgs.truncate(60);
    let found = latest_many(&pkgs).await;
    if found.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = pkgs.iter().filter_map(|p| found.get(p).map(|v| format!("{p}@{v}"))).collect();
    lines.sort();
    format!(
        "Live registry versions (fetched from npm just now; these are the ONLY versions to use):\n{}\n",
        lines.join(", ")
    )
}

fn package_json_deps(workspace: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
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

/// Specs that point somewhere other than the npm registry are left alone.
fn is_registry_spec(spec: &str) -> bool {
    let s = spec.trim();
    !(s.starts_with("workspace:")
        || s.starts_with("file:")
        || s.starts_with("link:")
        || s.starts_with("npm:")
        || s.starts_with("git")
        || s.starts_with("http")
        || s.starts_with("github:")
        || s.contains('/'))
}

/// Rewrites one `"name": "spec"` pair in package.json text, keeping formatting and key order.
fn replace_spec(text: &str, name: &str, old: &str, new: &str) -> Option<String> {
    let pat = format!(
        r#""{}"(\s*:\s*)"{}""#,
        regex::escape(name),
        regex::escape(old)
    );
    let re = regex::Regex::new(&pat).ok()?;
    if !re.is_match(text) {
        return None;
    }
    Some(re.replace_all(text, |c: &regex::Captures| format!(r#""{}"{}"{}""#, name, &c[1], new)).into_owned())
}

/// Moves every npm-registry dependency in `package.json` to `^<latest>`.
/// Returns `(package, old_spec, new_spec)` for each change made.
pub async fn pin_package_json_to_latest(workspace: &Path) -> Vec<(String, String, String)> {
    let path = workspace.join("package.json");
    let Ok(mut text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let deps = package_json_deps(workspace);
    let names: Vec<String> = deps.iter().filter(|(_, s)| is_registry_spec(s)).map(|(k, _)| k.clone()).collect();
    if names.is_empty() || !crate::agent::runner::binary_exists("npm") {
        return Vec::new();
    }
    let latest = latest_many(&names).await;
    let mut changes = Vec::new();
    let mut sorted = names;
    sorted.sort();
    for name in sorted {
        let (Some(old), Some(ver)) = (deps.get(&name), latest.get(&name)) else { continue };
        let new = format!("^{ver}");
        if old.trim() == new || old.trim().trim_start_matches(['^', '~', '=']) == ver {
            continue;
        }
        if let Some(t) = replace_spec(&text, &name, old, &new) {
            text = t;
            changes.push((name, old.clone(), new));
        }
    }
    if !changes.is_empty() && serde_json::from_str::<serde_json::Value>(&text).is_ok() {
        if std::fs::write(&path, &text).is_err() {
            return Vec::new();
        }
    } else if !changes.is_empty() {
        return Vec::new();
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_spec_preserving_layout() {
        let src = "{\n  \"dependencies\": {\n    \"next\": \"15.1.0\",\n    \"react\": \"^19.0.0\"\n  }\n}";
        let out = replace_spec(src, "next", "15.1.0", "^16.5.1").unwrap();
        assert!(out.contains("\"next\": \"^16.5.1\""));
        assert!(out.contains("\"react\": \"^19.0.0\""));
    }

    #[test]
    fn skips_non_registry_specs() {
        assert!(is_registry_spec("^1.2.3"));
        assert!(is_registry_spec("latest"));
        assert!(!is_registry_spec("workspace:*"));
        assert!(!is_registry_spec("github:user/repo"));
        assert!(!is_registry_spec("file:../lib"));
    }

    #[test]
    fn rejects_unsafe_package_names() {
        assert!(is_npm_name("@tailwindcss/postcss"));
        assert!(!is_npm_name("--registry=evil"));
        assert!(!is_npm_name("a; rm -rf /"));
    }
}
