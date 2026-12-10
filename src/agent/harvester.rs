use anyhow::{anyhow, Result};
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::agent::tools::resolve_sandboxed_path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestedArtifact {
    pub path: String,
    pub bytes: usize,
    pub source_kind: String, // "xml_file" | "fenced_code" | "targeted_block" | "search_replace" | "zip_archive" | "md_bundle"
    pub diff: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PatchPair {
    pub find: String,
    pub replace: String,
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n")
        .lines()
        .map(|l| l.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Sanitizes a candidate relative file path extracted from prose, headings, or XML attributes.
pub fn clean_candidate_path(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| {
            c == '`'
                || c == '"'
                || c == '\''
                || c == '*'
                || c == ':'
                || c == '('
                || c == ')'
                || c == '['
                || c == ']'
        })
        .trim_start_matches("./")
        .replace('\\', "/");

    if trimmed.is_empty() || trimmed.len() > 180 {
        return None;
    }
    if trimmed.contains("..")
        || trimmed.starts_with('/')
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.contains(' ')
        || trimmed.contains('<')
        || trimmed.contains('>')
    {
        return None;
    }

    let file_name = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let known_dotless = matches!(
        file_name.to_lowercase().as_str(),
        "dockerfile" | "makefile" | "procfile" | "justfile" | "caddyfile"
    );
    if !known_dotless && !file_name.contains('.') {
        return None;
    }
    // Reject pure numbers like "1.2" or version strings like "v1.0.0"
    if file_name.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'v') {
        return None;
    }
    let ext = file_name.rsplit('.').next().unwrap_or("").to_lowercase();
    if !known_dotless && (ext.is_empty() || ext.len() > 12 || !ext.chars().all(|c| c.is_ascii_alphanumeric())) {
        return None;
    }

    Some(trimmed)
}

fn strip_fence_lines(s: &str) -> String {
    let fence_re = Regex::new(r"^\s*```[\w+#.-]*(\s[^`]*)?\s*$").unwrap();
    s.lines()
        .filter(|l| !fence_re.is_match(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_diff_preview(path: &str, old_text: &str, new_text: &str) -> String {
    let mut out = format!("--- a/{path}\n+++ b/{path}\n@@ artifact @@\n");
    for line in old_text.lines().take(24) {
        out.push_str(&format!("-{line}\n"));
    }
    for line in new_text.lines().take(40) {
        out.push_str(&format!("+{line}\n"));
    }
    if new_text.lines().count() > 40 {
        out.push_str(&format!(
            "+... ({} total lines)\n",
            new_text.lines().count()
        ));
    }
    out
}

/// Indentation-forgiving, ambiguity-rejecting locator inspired by BrowserSmith's `locate()`.
pub fn locate_unique_block(hay: &str, needle: &str) -> Option<(usize, usize)> {
    if let Some(exact_idx) = hay.find(needle) {
        // Refuse ambiguous multi-matches so we never silently corrupt the wrong occurrence
        if hay[exact_idx + needle.len()..].contains(needle) {
            return None;
        }
        return Some((exact_idx, exact_idx + needle.len()));
    }

    let hay_lines: Vec<&str> = hay.split('\n').collect();
    let mut need_lines: Vec<&str> = needle.split('\n').collect();
    while need_lines.first().map(|l| l.trim().is_empty()).unwrap_or(false) {
        need_lines.remove(0);
    }
    while need_lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        need_lines.pop();
    }
    if need_lines.is_empty() || need_lines.len() > hay_lines.len() {
        return None;
    }

    let trimmed_need: Vec<&str> = need_lines.iter().map(|l| l.trim()).collect();
    let mut match_line_idx: Option<usize> = None;

    for i in 0..=(hay_lines.len() - trimmed_need.len()) {
        let all_eq = (0..trimmed_need.len()).all(|j| hay_lines[i + j].trim() == trimmed_need[j]);
        if all_eq {
            if match_line_idx.is_some() {
                return None; // Ambiguous match refused
            }
            match_line_idx = Some(i);
        }
    }

    let found = match_line_idx?;
    let start: usize = hay_lines[..found].iter().map(|l| l.len() + 1).sum();
    let span: usize = hay_lines[found..found + trimmed_need.len()]
        .iter()
        .map(|l| l.len() + 1)
        .sum();
    let end = (start + span).saturating_sub(1).min(hay.len());
    Some((start, end))
}

fn reindent_replacement(original_slice: &str, replacement: &str) -> String {
    let leading_ws = |s: &str| -> String {
        s.chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    };
    let orig_indent = leading_ws(original_slice.lines().next().unwrap_or(""));
    let repl_indent = leading_ws(replacement.lines().next().unwrap_or(""));
    if orig_indent == repl_indent {
        return replacement.to_string();
    }
    replacement
        .split('\n')
        .map(|line| {
            if let Some(stripped) = line.strip_prefix(&repl_indent) {
                format!("{orig_indent}{stripped}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parses `<<<<<<< FIND` or `<<<<<<< SEARCH` ... `=======` ... `>>>>>>> REPLACE` blocks.
pub fn parse_patch_blocks(reply: &str) -> Vec<PatchPair> {
    let re = Regex::new(
        r"(?s)<{3,}\s*(?:FIND|SEARCH)\s*\r?\n(.*?)\r?\n={3,}\s*\r?\n(.*?)\r?\n>{3,}\s*REPLACE",
    )
    .expect("valid patch regex");
    let mut out = Vec::new();
    for cap in re.captures_iter(reply) {
        let find = strip_fence_lines(cap.get(1).map(|m| m.as_str()).unwrap_or(""));
        let replace = strip_fence_lines(cap.get(2).map(|m| m.as_str()).unwrap_or(""));
        if !find.trim().is_empty() {
            out.push(PatchPair { find, replace });
        }
    }
    out
}

pub fn apply_patches_to_text(source: &str, patches: &[PatchPair]) -> Result<(String, usize)> {
    let mut text = normalize_newlines(source);
    let mut applied = 0usize;
    for p in patches {
        let find_norm = normalize_newlines(&p.find);
        let repl_norm = normalize_newlines(&p.replace);
        let Some((start, end)) = locate_unique_block(&text, &find_norm) else {
            return Err(anyhow!(
                "FIND/SEARCH block did not match uniquely in file"
            ));
        };
        let orig_slice = &text[start..end];
        let adjusted = reindent_replacement(orig_slice, &repl_norm);
        text = format!("{}{}{}", &text[..start], adjusted, &text[end..]);
        applied += 1;
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok((text, applied))
}

/// Anti-Slop / Anti-Truncation quality gate inspired by BrowserSmith's `rejectReason`.
/// Returns `Some(reason)` if a captured file is truncated, prompt-echoed, or abbreviated with lazy stubs.
pub fn vet_file_content(file_path: &str, content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Some("file content is empty".into());
    }
    if trimmed.len() < 5 && !file_path.ends_with(".gitkeep") && !file_path.ends_with("__init__.py") {
        return Some("file content is suspiciously short (<5 chars)".into());
    }
    if trimmed.contains("[GEMINICODE LOCAL CODING AGENT PROTOCOL]")
        || trimmed.contains("Output ONLY the complete file")
    {
        return Some("echoed system prompt instead of file code".into());
    }

    let lower_path = file_path.to_lowercase();
    if lower_path.ends_with(".html") || lower_path.ends_with(".htm") {
        let lower_body = trimmed.to_lowercase();
        if lower_body.contains("<script") && !lower_body.contains("</script>") && !lower_body.contains("/>") {
            return Some("truncated HTML: unclosed <script> tag".into());
        }
        if lower_body.contains("<style") && !lower_body.contains("</style>") {
            return Some("truncated HTML: unclosed <style> tag".into());
        }
        if lower_body.contains("<html") && !lower_body.contains("</html>") {
            return Some("truncated HTML: unclosed <html> tag".into());
        }
    }

    if lower_path.ends_with(".json") {
        if serde_json::from_str::<serde_json::Value>(trimmed).is_err() {
            return Some("invalid or truncated JSON syntax".into());
        }
    }

    // Detect unmistakable lazy placeholder omissions in code files (never in Markdown docs)
    if !lower_path.ends_with(".md") && !lower_path.ends_with(".txt") {
        let lazy_re = Regex::new(
            r"(?im)^\s*(?://|#|/\*|<!--)\s*(?:\.\.\.\s*)?(?:rest of (?:the )?(?:code|file|implementation|component)|existing code(?: remains)? unchanged|insert remaining .* here|omitted for brevity)",
        )
        .unwrap();
        if lazy_re.is_match(trimmed) {
            return Some("contains lazy placeholder comment omitting real code".into());
        }
    }

    None
}

/// Unescapes Markdown-escaped punctuation (`\[`, `\]`, `\_`, `\=`, `\#`) if a `.md` bundle came from an escaped export.
fn maybe_unescape_markdown_bundle(text: &str) -> String {
    let escaped_hits = text.matches("\\[").count()
        + text.matches("\\_").count()
        + text.matches("\\=").count();
    if escaped_hits >= 8 {
        text.replace("\\[", "[")
            .replace("\\]", "]")
            .replace("\\_", "_")
            .replace("\\=", "=")
            .replace("\\#", "#")
            .replace("\\!", "!")
            .replace("\\-", "-")
            .replace("\\>", ">")
            .replace("\\<", "<")
            .replace("\\&", "&")
            .replace("\\*", "*")
            .replace("\\`", "`")
    } else {
        text.to_string()
    }
}

fn write_workspace_artifact(
    workspace: &Path,
    rel_path: &str,
    content: &str,
    source_kind: &str,
) -> Result<HarvestedArtifact> {
    let target = resolve_sandboxed_path(workspace, rel_path)?;
    let prev = std::fs::read_to_string(&target).unwrap_or_default();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut normalized = content.replace("\r\n", "\n");
    if !normalized.ends_with('\n') {
        normalized.push('\n');
    }
    std::fs::write(&target, &normalized)?;
    let diff = build_diff_preview(rel_path, &prev, &normalized);
    Ok(HarvestedArtifact {
        path: rel_path.to_string(),
        bytes: normalized.len(),
        source_kind: source_kind.to_string(),
        diff: Some(diff),
    })
}

fn extract_path_from_fence_meta(meta: &str) -> Option<String> {
    // Handles: ```tsx path="src/App.tsx", ```rust:src/main.rs, ```ts title="src/api.ts", ```js src/index.js
    if let Some((_, after_colon)) = meta.split_once(':') {
        if let Some(p) = clean_candidate_path(after_colon.split_whitespace().next().unwrap_or("")) {
            return Some(p);
        }
    }
    let attr_re = Regex::new(r#"(?:path|file|filename|title)\s*=\s*["']?([^\s"'>]+)["']?"#).unwrap();
    if let Some(cap) = attr_re.captures(meta) {
        if let Some(p) = clean_candidate_path(&cap[1]) {
            return Some(p);
        }
    }
    for tok in meta.split_whitespace().skip(1) {
        if let Some(p) = clean_candidate_path(tok) {
            return Some(p);
        }
    }
    // Even if first token itself is a filename (` ```package.json `)
    if let Some(first) = meta.split_whitespace().next() {
        if first.contains('/') || first.ends_with(".json") || first.ends_with(".toml") || first.ends_with(".html") {
            if let Some(p) = clean_candidate_path(first) {
                return Some(p);
            }
        }
    }
    None
}

fn extract_path_from_first_comment_line(body: &str) -> Option<(String, String)> {
    let mut lines = body.lines();
    let first = lines.next()?.trim();
    let comment_re = Regex::new(
        r#"^(?://+|#|/\*+|<!--)\s*(?:filepath:|file:|path:)?\s*([A-Za-z0-9_./-]+\.[A-Za-z0-9]+)\s*(?:\*/|-->)?$"#,
    )
    .unwrap();
    if let Some(cap) = comment_re.captures(first) {
        if let Some(p) = clean_candidate_path(&cap[1]) {
            let rest = lines.collect::<Vec<_>>().join("\n");
            return Some((p, rest));
        }
    }
    None
}

fn extract_path_from_preceding_prose(preceding_lines: &[&str]) -> Option<String> {
    let heading_re = Regex::new(
        r#"(?i)(?:^#+\s*(?:\d+[\.\)]\s*)?|(?:file|path|create|save(?:\s+as)?|update)\s*:?\s*|`|\*\*)([A-Za-z0-9_./-]+\.[A-Za-z0-9]{1,10})(?:`|\*\*|:|\s|$)"#,
    )
    .unwrap();
    for line in preceding_lines.iter().rev().take(4) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Direct standalone path in backticks or heading: e.g. "### `src/App.tsx`" or "**package.json**"
        if let Some(cap) = heading_re.captures(trimmed) {
            if let Some(p) = clean_candidate_path(&cap[1]) {
                return Some(p);
            }
        }
        if let Some(p) = clean_candidate_path(trimmed) {
            return Some(p);
        }
    }
    None
}

/// Extracts a ZIP archive (from bytes) safely into `workspace`, stripping a single top-level wrapper dir if present.
pub fn extract_zip_bytes_to_workspace(
    workspace: &Path,
    zip_bytes: &[u8],
    source_label: &str,
) -> Result<Vec<HarvestedArtifact>> {
    let reader = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader)?;
    let mut raw_entries: Vec<(String, Vec<u8>)> = Vec::new();

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        if name.contains("__MACOSX") || name.ends_with(".DS_Store") || name.contains("..") {
            continue;
        }
        if entry.size() > 8 * 1024 * 1024 {
            continue; // skip huge binary blobs >8MB
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        raw_entries.push((name, buf));
    }

    // Detect if all entries share a single project-wrapper folder (e.g. `my-app/package.json`, `wrapper/src/...`)
    // while preserving genuine top-level source directories (`src/`, `app/`, `public/`, `lib/`, etc.)
    let standard_top_dirs = [
        "src", "app", "public", "lib", "components", "pages", "styles", "assets",
        "server", "client", "cmd", "internal", "pkg", "tests", "scripts", "api",
    ];
    let common_prefix: Option<String> = if !raw_entries.is_empty() {
        let first_top = raw_entries[0]
            .0
            .split_once('/')
            .map(|(top, _)| top.to_string());
        if let Some(top) = first_top {
            let pref = format!("{top}/");
            let is_standard = standard_top_dirs.contains(&top.to_lowercase().as_str());
            if !is_standard && raw_entries.iter().all(|(n, _)| n.starts_with(&pref)) {
                Some(pref)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut harvested = Vec::new();
    for (name, bytes) in raw_entries {
        let rel = if let Some(ref pref) = common_prefix {
            name.strip_prefix(pref).unwrap_or(&name).to_string()
        } else {
            name
        };
        if rel.is_empty() {
            continue;
        }
        let target = resolve_sandboxed_path(workspace, &rel)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, &bytes)?;
        harvested.push(HarvestedArtifact {
            path: rel,
            bytes: bytes.len(),
            source_kind: source_label.to_string(),
            diff: None,
        });
    }
    Ok(harvested)
}

/// Scans `download_dir` for any `.zip` or `.md` or source files downloaded after `since` and harvests them!
pub fn harvest_recent_downloads(
    workspace: &Path,
    download_dir: &Path,
    since: SystemTime,
) -> Vec<HarvestedArtifact> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(download_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if fname.ends_with(".crdownload") || fname.starts_with('.') {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if mtime < since {
            continue;
        }

        if fname.to_lowercase().ends_with(".zip") {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(extracted) =
                    extract_zip_bytes_to_workspace(workspace, &bytes, "downloaded_zip")
                {
                    out.extend(extracted);
                }
            }
        } else if fname.to_lowercase().ends_with(".md") {
            if let Ok(raw_md) = std::fs::read_to_string(&path) {
                let unescaped = maybe_unescape_markdown_bundle(&raw_md);
                let extracted = harvest_all_from_markdown(workspace, &unescaped, None);
                if !extracted.is_empty() {
                    out.extend(extracted);
                }
            }
        } else if let Some(clean) = clean_candidate_path(&fname) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(art) =
                    write_workspace_artifact(workspace, &clean, &text, "downloaded_file")
                {
                    out.push(art);
                }
            }
        }
    }
    out
}

/// Salvages raw unfenced code when Gemini's native Copy button strips outer code fences on single-file replies.
fn salvage_unfenced_code(text: &str) -> Option<String> {
    let code_start_re = Regex::new(
        r"(?i)^(?:#!|<!doctype\b|<!--|<html\b|<div\b|<section\b|<main\b|:root\b|@import\b|@charset\b|@tailwind\b|\*\s*[,{]|body\s*\{|/\*|//|import\s+|export\s+|const\s+|let\s+|var\s+|function\s+|class\s+|interface\s+|type\s+|from\s+\S+\s+import\b|def\s+|async\s+|use\s+\w+|pub\s+|fn\s+|mod\s+|package\s+|\[package\]|\{|\[)",
    )
    .unwrap();
    let chatter_re = Regex::new(
        r"(?i)^(?:let me know|hope this|would you like|feel free|next steps?\b|to run\b|i have|this creates)",
    )
    .unwrap();

    let lines: Vec<&str> = text.lines().collect();
    let start_idx = lines.iter().position(|l| {
        let s = l.trim();
        !s.is_empty() && !s.starts_with("### ") && code_start_re.is_match(s)
    })?;

    let mut kept: Vec<&str> = lines[start_idx..].to_vec();
    while let Some(last) = kept.last() {
        let s = last.trim();
        if s.is_empty()
            || (chatter_re.is_match(s)
                && !s.ends_with(';')
                && !s.ends_with('}')
                && !s.ends_with('>')
                && !s.ends_with(')'))
        {
            kept.pop();
        } else {
            break;
        }
    }

    let joined = kept.join("\n");
    if joined.trim().len() >= 10 {
        Some(joined)
    } else {
        None
    }
}

/// Universal Artifact Harvester: scans ANY Gemini Markdown reply and extracts:
/// 1. `<file path="...">...</file>` & `<artifact path="...">...</artifact>` XML blocks
/// 2. `<write_to_file><path>...</path><content>...</content></write_to_file>` (Cline format)
/// 3. `<replace_in_file><path>...</path><diff>...</diff></replace_in_file>` (Cline diff format)
/// 4. Inline base64 ZIP archives (` ```zip-base64 ... ``` ` or `data:application/zip;base64,...`)
/// 5. Path-annotated Markdown fenced code blocks (info-string, preceding heading, or first-line comment)
/// 6. Targeted fallback when `expected_target_path` was explicitly requested by the Orchestrator!
pub fn harvest_all_from_markdown(
    workspace: &Path,
    raw_markdown: &str,
    expected_target_path: Option<&str>,
) -> Vec<HarvestedArtifact> {
    let markdown = maybe_unescape_markdown_bundle(raw_markdown);
    let mut harvested: Vec<HarvestedArtifact> = Vec::new();
    let mut written_paths: HashSet<String> = HashSet::new();

    // 1. XML <file path="...">...</file> or <artifact path="...">...</artifact>
    let xml_file_re = Regex::new(
        r#"(?s)<(?:file|artifact)\b[^>]*\bpath\s*=\s*["']([^"']+)["'][^>]*>\r?\n?(.*?)\r?\n?</(?:file|artifact)>"#,
    )
    .unwrap();
    for cap in xml_file_re.captures_iter(&markdown) {
        if let Some(rel) = clean_candidate_path(&cap[1]) {
            let body = strip_fence_lines(&cap[2]);
            if !body.trim().is_empty() {
                if let Ok(art) = write_workspace_artifact(workspace, &rel, &body, "xml_file") {
                    written_paths.insert(rel);
                    harvested.push(art);
                }
            }
        }
    }

    // 2. Cline <write_to_file><path>...</path><content>...</content></write_to_file>
    let cline_write_re = Regex::new(
        r#"(?s)<write_to_file>\s*<path>([^<]+)</path>\s*<content>\r?\n?(.*?)\r?\n?</content>\s*</write_to_file>"#,
    )
    .unwrap();
    for cap in cline_write_re.captures_iter(&markdown) {
        if let Some(rel) = clean_candidate_path(&cap[1]) {
            if written_paths.contains(&rel) {
                continue;
            }
            let body = strip_fence_lines(&cap[2]);
            if let Ok(art) = write_workspace_artifact(workspace, &rel, &body, "cline_write") {
                written_paths.insert(rel);
                harvested.push(art);
            }
        }
    }

    // 3. Cline <replace_in_file><path>...</path><diff>...</diff></replace_in_file>
    let cline_diff_re = Regex::new(
        r#"(?s)<replace_in_file>\s*<path>([^<]+)</path>\s*<diff>(.*?)</diff>\s*</replace_in_file>"#,
    )
    .unwrap();
    for cap in cline_diff_re.captures_iter(&markdown) {
        if let Some(rel) = clean_candidate_path(&cap[1]) {
            let patches = parse_patch_blocks(&cap[2]);
            if !patches.is_empty() {
                if let Ok(target) = resolve_sandboxed_path(workspace, &rel) {
                    if let Ok(existing) = std::fs::read_to_string(&target) {
                        if let Ok((patched, _)) = apply_patches_to_text(&existing, &patches) {
                            if let Ok(art) =
                                write_workspace_artifact(workspace, &rel, &patched, "search_replace")
                            {
                                written_paths.insert(rel);
                                harvested.push(art);
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Inline Base64 ZIP payloads
    let b64_zip_re = Regex::new(
        r#"(?s)(?:```(?:zip-base64|base64-zip|zip)\s*\r?\n([A-Za-z0-9+/=\s]+)\r?\n```|data:application/zip;base64,([A-Za-z0-9+/=]+))"#,
    )
    .unwrap();
    for cap in b64_zip_re.captures_iter(&markdown) {
        let raw_b64 = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        let compact: String = raw_b64.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.len() > 24 {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&compact) {
                if let Ok(extracted) =
                    extract_zip_bytes_to_workspace(workspace, &bytes, "inline_zip")
                {
                    for art in extracted {
                        written_paths.insert(art.path.clone());
                        harvested.push(art);
                    }
                }
            }
        }
    }

    // 5. Fenced Markdown code blocks (info string path, first-line comment path, or preceding heading path)
    // Skip any fenced blocks nested inside `<tool_call>` so we don't misparse tool JSON!
    let without_tools = Regex::new(r"(?s)<tool_call>.*?</tool_call>")
        .unwrap()
        .replace_all(&markdown, "");
    let lines: Vec<&str> = without_tools.lines().collect();
    let fence_open_re = Regex::new(r"^\s*```+([^`]*)$").unwrap();
    let fence_close_re = Regex::new(r"^\s*```+\s*$").unwrap();

    let mut idx = 0usize;
    let mut unclaimed_code_blocks: Vec<(String, String)> = Vec::new();

    while idx < lines.len() {
        if let Some(cap) = fence_open_re.captures(lines[idx]) {
            let meta = cap[1].trim().to_string();
            let open_line_idx = idx;
            idx += 1;
            let mut block_lines = Vec::new();
            while idx < lines.len() && !fence_close_re.is_match(lines[idx]) {
                block_lines.push(lines[idx]);
                idx += 1;
            }
            let raw_body = block_lines.join("\n");
            let lang = meta
                .split_whitespace()
                .next()
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("")
                .to_lowercase();

            // Ignore pure shell/output/blueprint fences unless explicitly path-tagged
            let is_sidecar_lang = matches!(
                lang.as_str(),
                "bash" | "sh" | "zsh" | "shell" | "console" | "output" | "text" | "plaintext" | "diff" | "mermaid"
            );

            let mut resolved_path = extract_path_from_fence_meta(&meta);
            let mut final_body = raw_body.clone();

            if resolved_path.is_none() {
                if let Some((p, stripped)) = extract_path_from_first_comment_line(&raw_body) {
                    resolved_path = Some(p);
                    final_body = stripped;
                }
            }

            if resolved_path.is_none() && !is_sidecar_lang {
                let start_lookback = open_line_idx.saturating_sub(4);
                resolved_path =
                    extract_path_from_preceding_prose(&lines[start_lookback..open_line_idx]);
            }

            if let Some(rel) = resolved_path {
                if !written_paths.contains(&rel) && !final_body.trim().is_empty() {
                    if let Ok(art) =
                        write_workspace_artifact(workspace, &rel, &final_body, "fenced_code")
                    {
                        written_paths.insert(rel);
                        harvested.push(art);
                    }
                }
            } else if !raw_body.trim().is_empty() {
                unclaimed_code_blocks.push((lang, raw_body));
            }
        }
        idx += 1;
    }

    // 6. Targeted single-file extraction when the Orchestrator specifically asked for `expected_target_path`!
    if let Some(target_rel) = expected_target_path.and_then(clean_candidate_path) {
        if !written_paths.contains(&target_rel) {
            // Check if Gemini replied with FIND/SEARCH -> REPLACE patches for this target file!
            let patches = parse_patch_blocks(&markdown);
            if !patches.is_empty() {
                if let Ok(target_full) = resolve_sandboxed_path(workspace, &target_rel) {
                    if let Ok(existing) = std::fs::read_to_string(&target_full) {
                        if let Ok((patched, _)) = apply_patches_to_text(&existing, &patches) {
                            if let Ok(art) = write_workspace_artifact(
                                workspace,
                                &target_rel,
                                &patched,
                                "search_replace",
                            ) {
                                harvested.push(art);
                                return harvested;
                            }
                        }
                    }
                }
            }

            // Pick best non-sidecar code block (or join if single block)
            let real_blocks: Vec<&(String, String)> = unclaimed_code_blocks
                .iter()
                .filter(|(lang, _)| {
                    !matches!(
                        lang.as_str(),
                        "bash" | "sh" | "zsh" | "shell" | "console" | "output" | "diff"
                    )
                })
                .collect();

            let chosen_body = if !real_blocks.is_empty() {
                // Pick the largest substantive code block
                real_blocks
                    .iter()
                    .max_by_key(|(_, b)| b.len())
                    .map(|(_, b)| b.clone())
            } else if unclaimed_code_blocks.len() == 1 {
                Some(unclaimed_code_blocks[0].1.clone())
            } else {
                salvage_unfenced_code(&without_tools)
            };

            if let Some(body) = chosen_body {
                let cleaned = if target_rel.ends_with(".md") {
                    body
                } else {
                    strip_fence_lines(&body)
                };
                if !cleaned.trim().is_empty() {
                    if let Ok(art) = write_workspace_artifact(
                        workspace,
                        &target_rel,
                        &cleaned,
                        "targeted_block",
                    ) {
                        harvested.push(art);
                    }
                }
            }
        }
    }

    harvested
}

/// Scans written source files in `workspace` for relative imports (`./foo`, `../bar`, `<script src="...">`, `mod foo;`)
/// that point to files missing on disk! Returns missing relative file paths so the Orchestrator can request them before building.
pub fn find_missing_relative_imports(workspace: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    let mut seen = HashSet::new();

    let js_import_re = Regex::new(
        r#"(?:import\s+(?:[^'"]+?\s+from\s+)?|export\s+[^'"]*?\s+from\s+|require\s*\()\s*["'](\.\.?/[^"']+)["']"#,
    )
    .unwrap();
    let html_asset_re =
        Regex::new(r#"(?:src|href)\s*=\s*["']((?:\./)?[A-Za-z0-9_/-]+\.(?:js|mjs|ts|tsx|jsx|css))["']"#)
            .unwrap();
    let rust_mod_re = Regex::new(r"(?m)^\s*(?:pub\s+)?mod\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*;").unwrap();

    for entry in walkdir::WalkDir::new(workspace)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                ".git" | "node_modules" | "target" | "dist" | "build" | ".next" | ".venv" | "__pycache__"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let parent_dir = path.parent().unwrap_or(workspace);

        if matches!(ext.as_str(), "ts" | "tsx" | "js" | "jsx" | "mjs" | "vue" | "svelte") {
            for cap in js_import_re.captures_iter(&content) {
                let raw_spec = &cap[1];
                let candidate_base = parent_dir.join(raw_spec);
                let try_exts = [
                    "",
                    ".ts",
                    ".tsx",
                    ".js",
                    ".jsx",
                    ".css",
                    ".json",
                    "/index.ts",
                    "/index.tsx",
                    "/index.js",
                ];
                let exists = try_exts.iter().any(|suffix| {
                    let p = PathBuf::from(format!("{}{}", candidate_base.display(), suffix));
                    p.exists() && p.is_file()
                });
                if !exists {
                    // Infer default extension based on importer
                    let inferred = if Path::new(raw_spec).extension().is_some() {
                        candidate_base.clone()
                    } else if ext == "tsx" || ext == "jsx" {
                        PathBuf::from(format!("{}.{}", candidate_base.display(), ext))
                    } else {
                        PathBuf::from(format!("{}.{}", candidate_base.display(), ext))
                    };
                    if let Ok(rel) = inferred.strip_prefix(workspace) {
                        let rel_s = rel.display().to_string().replace('\\', "/");
                        if let Some(clean) = clean_candidate_path(&rel_s) {
                            if seen.insert(clean.clone()) {
                                missing.push(clean);
                            }
                        }
                    }
                }
            }
        } else if ext == "html" {
            for cap in html_asset_re.captures_iter(&content) {
                let raw_ref = cap[1].trim_start_matches("./");
                if raw_ref.starts_with("http") || raw_ref.starts_with("//") {
                    continue;
                }
                let candidate = parent_dir.join(raw_ref);
                if !candidate.exists() {
                    if let Ok(rel) = candidate.strip_prefix(workspace) {
                        let rel_s = rel.display().to_string().replace('\\', "/");
                        if let Some(clean) = clean_candidate_path(&rel_s) {
                            if seen.insert(clean.clone()) {
                                missing.push(clean);
                            }
                        }
                    }
                }
            }
        } else if ext == "rs" {
            for cap in rust_mod_re.captures_iter(&content) {
                let mod_name = &cap[1];
                if mod_name == "tests" {
                    continue;
                }
                let p1 = parent_dir.join(format!("{mod_name}.rs"));
                let p2 = parent_dir.join(mod_name).join("mod.rs");
                if !p1.exists() && !p2.exists() {
                    if let Ok(rel) = p1.strip_prefix(workspace) {
                        let rel_s = rel.display().to_string().replace('\\', "/");
                        if let Some(clean) = clean_candidate_path(&rel_s) {
                            if seen.insert(clean.clone()) {
                                missing.push(clean);
                            }
                        }
                    }
                }
            }
        }
    }

    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn test_harvest_xml_fenced_and_zip_formats() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Build an in-memory zip with `wrapper/utils/math.ts`
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("wrapper/src/math.ts", opts).unwrap();
            zw.write_all(b"export const add = (a: number, b: number) => a + b;\n")
                .unwrap();
            zw.finish().unwrap();
        }
        let b64_zip = base64::engine::general_purpose::STANDARD.encode(zip_buf.into_inner());

        let reply = format!(
            r#"Here is the complete application:

<file path="package.json">
{{"name": "demo", "version": "1.0.0"}}
</file>

### `src/App.tsx`
```tsx
import {{ add }} from './math';
export default function App() {{
  return <div>{{add(2, 3)}}</div>;
}}
```

```css
/* src/styles.css */
body {{ background: #09090b; }}
```

```zip-base64
{b64_zip}
```
"#
        );

        let arts = harvest_all_from_markdown(root, &reply, None);
        assert_eq!(arts.len(), 4);
        assert!(root.join("package.json").exists());
        assert!(root.join("src/App.tsx").exists());
        assert!(root.join("src/styles.css").exists());
        assert!(root.join("src/math.ts").exists());
        assert_eq!(find_missing_relative_imports(root).len(), 0);
    }

    #[test]
    fn test_indentation_forgiving_patch_and_vetting() {
        let original = "fn main() {\n    let x = 1;\n    println!(\"{}\", x);\n}\n";
        let patch_reply = r#"
<<<<<<< FIND
let x = 1;
println!("{}", x);
=======
let x = 42;
println!("answer: {}", x);
>>>>>>> REPLACE
"#;
        let patches = parse_patch_blocks(patch_reply);
        assert_eq!(patches.len(), 1);
        let (updated, count) = apply_patches_to_text(original, &patches).unwrap();
        assert_eq!(count, 1);
        assert!(updated.contains("    let x = 42;\n    println!(\"answer: {}\", x);"));

        // Anti-slop gate catches lazy placeholders & unclosed script tags
        assert!(vet_file_content("src/app.ts", "// ... rest of the code remains unchanged\n").is_some());
        assert!(vet_file_content("index.html", "<html><body><script>const a = 1;").is_some());
        assert!(vet_file_content("src/ok.ts", "export const ok = true;\n").is_none());
    }
}
