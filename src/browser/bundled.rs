//! GeminiCode's own browser: when no Chrome/Edge/Brave is installed, download Google's official
//! "Chrome for Testing" build into the app's data folder, once, and use it from then on.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

const VERSIONS_URL: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

fn platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("mac-arm64"),
        ("macos", "x86_64") => Some("mac-x64"),
        ("windows", "x86_64") => Some("win64"),
        ("windows", "x86") => Some("win32"),
        ("linux", "x86_64") => Some("linux64"),
        _ => None,
    }
}

pub fn root() -> PathBuf {
    dirs::home_dir().unwrap_or_else(std::env::temp_dir).join(".geminicode").join("browser")
}

/// Path of the executable inside an extracted Chrome for Testing archive.
fn exe_in(dir: &Path, plat: &str) -> PathBuf {
    let base = dir.join(format!("chrome-{plat}"));
    match plat {
        "mac-arm64" | "mac-x64" => base.join("Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
        "win64" | "win32" => base.join("chrome.exe"),
        _ => base.join("chrome"),
    }
}

/// The bundled browser, if it was already installed.
pub fn installed() -> Option<PathBuf> {
    let p = exe_in(&root(), platform()?);
    p.exists().then_some(p)
}

/// Downloads and unpacks the browser (about 150 MB) unless it is already there.
pub async fn install(progress: impl Fn(&str)) -> Result<PathBuf> {
    if let Some(p) = installed() {
        return Ok(p);
    }
    let plat = platform().ok_or_else(|| anyhow!("No bundled browser for this platform; install Google Chrome"))?;
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(900)).build()?;
    progress("Finding the latest browser build…");
    let v: serde_json::Value = client.get(VERSIONS_URL).send().await?.error_for_status()?.json().await?;
    let url = v["channels"]["Stable"]["downloads"]["chrome"]
        .as_array()
        .and_then(|a| a.iter().find(|d| d["platform"] == plat))
        .and_then(|d| d["url"].as_str())
        .ok_or_else(|| anyhow!("No Chrome for Testing download for {plat}"))?
        .to_string();
    let version = v["channels"]["Stable"]["version"].as_str().unwrap_or("?").to_string();

    let root = root();
    let tmp = root.with_extension("partial");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let zip = tmp.join("chrome.zip");

    progress(&format!("Downloading browser {version}…"));
    let mut resp = client.get(&url).send().await?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&zip).await?;
    let mut got: u64 = 0;
    let mut last = 0;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
        got += chunk.len() as u64;
        let pct = if total > 0 { got * 100 / total } else { 0 };
        if pct >= last + 5 {
            last = pct;
            progress(&format!("Downloading browser {version}… {pct}%"));
        }
    }
    file.flush().await?;
    drop(file);

    progress("Unpacking browser…");
    let ok = if cfg!(target_os = "macos") {
        // ditto keeps the app bundle's symlinks and signatures intact
        tokio::process::Command::new("ditto").args(["-x", "-k"]).arg(&zip).arg(&tmp).status().await?
    } else {
        // tar (bsdtar) ships with Windows 10+ and reads zip files
        tokio::process::Command::new("tar").arg("-xf").arg(&zip).arg("-C").arg(&tmp).status().await?
    };
    if !ok.success() {
        bail!("Could not unpack the browser archive");
    }
    let _ = std::fs::remove_file(&zip);
    if !exe_in(&tmp, plat).exists() {
        bail!("Browser archive did not contain the expected executable");
    }
    let _ = std::fs::remove_dir_all(&root);
    std::fs::rename(&tmp, &root).context("installing browser")?;
    let exe = exe_in(&root, plat);
    progress(&format!("Browser {version} installed"));
    Ok(exe)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[ignore]
    async fn installs_and_runs() {
        let exe = super::install(|m| println!("{m}")).await.expect("install");
        let out = std::process::Command::new(&exe).arg("--version").output().expect("run");
        println!("{}", String::from_utf8_lossy(&out.stdout));
        assert!(String::from_utf8_lossy(&out.stdout).contains("Chrome"));
    }
}
