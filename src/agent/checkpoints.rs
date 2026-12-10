//! Checkpoints (the Cline approach): a private "shadow" git repository per project that snapshots
//! the working tree at the start of every agent turn, so any turn can be undone. It never touches
//! the project's own .git.

use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const EXCLUDES: &str = "node_modules/\ntarget/\n.next/\ndist/\nbuild/\nout/\n.turbo/\n.cache/\n.venv/\nvenv/\n__pycache__/\n.git/\n*.log\n.DS_Store\n";

fn shadow_dir(workspace: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    workspace.hash(&mut h);
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".geminicode/checkpoints")
        .join(format!("{:016x}", h.finish()))
}

fn git(workspace: &Path, args: &[&str]) -> Result<String> {
    let dir = shadow_dir(workspace);
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(&dir)
        .arg("--work-tree")
        .arg(workspace)
        .args(["-c", "user.name=GeminiCode", "-c", "user.email=checkpoints@geminicode.local", "-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ensure_repo(workspace: &Path) -> Result<()> {
    let dir = shadow_dir(workspace);
    if !dir.join("HEAD").exists() {
        std::fs::create_dir_all(&dir)?;
        let out = Command::new("git").args(["init", "--bare", "-q"]).arg(&dir).output()?;
        if !out.status.success() {
            bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::fs::create_dir_all(dir.join("info"))?;
        std::fs::write(dir.join("info/exclude"), EXCLUDES)?;
        // a bare repo has no work tree by default; we always pass one explicitly
        git(workspace, &["config", "core.bare", "false"])?;
    }
    Ok(())
}

/// Snapshots the project. Returns the checkpoint id (short commit hash).
pub fn create(workspace: &Path, label: &str) -> Result<String> {
    if !workspace.is_dir() {
        bail!("No project folder");
    }
    ensure_repo(workspace)?;
    git(workspace, &["add", "-A"])?;
    git(workspace, &["commit", "-q", "--allow-empty", "--no-verify", "-m", &label.chars().take(120).collect::<String>()])?;
    git(workspace, &["rev-parse", "--short", "HEAD"])
}

/// Newest first: "id  time  label".
pub fn list(workspace: &Path, limit: usize) -> Result<String> {
    ensure_repo(workspace)?;
    let n = format!("-{}", limit.clamp(1, 100));
    git(workspace, &["log", &n, "--format=%h  %cr  %s"]).map_err(|_| anyhow!("No checkpoints yet"))
}

/// Puts every tracked file back to how it was at `id`, and removes files created after it.
pub fn restore(workspace: &Path, id: &str) -> Result<String> {
    ensure_repo(workspace)?;
    if !id.chars().all(|c| c.is_ascii_hexdigit()) || id.len() < 4 {
        bail!("Invalid checkpoint id '{id}'");
    }
    git(workspace, &["cat-file", "-e", &format!("{id}^{{commit}}")]).map_err(|_| anyhow!("Unknown checkpoint '{id}'"))?;
    // save the current state first, so the restore itself can be undone
    let before = create(workspace, &format!("Before restoring {id}"))?;
    let changed = git(workspace, &["diff", "--name-only", id, "HEAD"])?;
    git(workspace, &["read-tree", "-u", "--reset", id])?;
    let n = changed.lines().filter(|l| !l.is_empty()).count();
    Ok(format!("Restored checkpoint {id} ({n} file(s) changed back). To undo this restore, restore {before}."))
}

/// Files changed since `id`, as `git diff --stat`.
pub fn diff_since(workspace: &Path, id: &str) -> Result<String> {
    ensure_repo(workspace)?;
    // "latest", "" or a placeholder the model copied from the docs: use the newest checkpoint
    let newest;
    let id = if id.len() >= 4 && id.chars().all(|c| c.is_ascii_hexdigit()) {
        id
    } else {
        newest = git(workspace, &["rev-parse", "--short", "HEAD"])?;
        newest.as_str()
    };
    git(workspace, &["add", "-A"])?;
    git(workspace, &["diff", "--stat", "--cached", id])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_and_restore() {
        let ws = tempfile::tempdir().unwrap();
        let p = ws.path();
        std::fs::write(p.join("a.txt"), "one").unwrap();
        std::fs::create_dir(p.join("node_modules")).unwrap();
        std::fs::write(p.join("node_modules/x.js"), "dep").unwrap();
        let c1 = create(p, "start").unwrap();
        std::fs::write(p.join("a.txt"), "two").unwrap();
        std::fs::write(p.join("b.txt"), "new").unwrap();
        create(p, "after").unwrap();
        assert!(list(p, 10).unwrap().contains("start"));
        restore(p, &c1).unwrap();
        assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "one");
        assert!(!p.join("b.txt").exists(), "file created after checkpoint should be removed");
        assert!(p.join("node_modules/x.js").exists(), "excluded folders are left alone");
        let _ = std::fs::remove_dir_all(shadow_dir(p));
    }
}
