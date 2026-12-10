<div align="center">

# GeminiCode

**A native desktop coding agent that runs on your Gemini subscription.**
It plans, writes and repairs whole projects, runs your terminal, and drives a real browser that lives inside the app.

[Download](https://github.com/soufian3hm/geminicode/releases/latest) · [Build from source](#build-from-source) · [How it works](#how-it-works)

</div>

---

## Why GeminiCode

- **No API key, no per-token bill.** GeminiCode drives the Gemini web app with the account you already pay for. Add several Google accounts and it spreads work across them.
- **Builds real software, not snippets.** A planner writes the architecture, then files are written one by one or in parallel across several Gemini tabs. Every build is compiled, run and checked with a screenshot, and failures go into an automatic repair loop.
- **A browser it can actually use.** The in-app browser is shared between you and the agent. It can open sites, click, type, play and control video, extract tables and links, remove elements, inject scripts, and copy and paste with your clipboard. Your logins are kept between sessions.
- **Safe by default.** Dangerous commands (`sudo`, `rm -rf ~`, `curl | sh`, force-pushing over `main`, `DROP DATABASE` and more) are blocked before they run.

## Features

| Area | What you get |
|---|---|
| **Agent loop** | Tool calling, visible plan (`todo_write`), loop detection, ask-a-question and finish-with-proof tools |
| **Editing** | `apply_patch` multi-file patches with whitespace-tolerant matching, `edit_file`, `multi_edit`, atomic writes |
| **Build mode** | Blueprint, foundation files first, then pages or components written in parallel, then compile, run and visual check, then repair |
| **Terminal** | `run_command` with a safety guard, background processes, `free_port` |
| **Browser** | `browser_open`, snapshot with element refs, click, type, press, scroll, hover, select, wait, extract, remove, inject, media, copy, paste, console, screenshot |
| **Research** | Gemini's own Google Search, plus `web_fetch`, `web_search` (fallback) and `package_version` for npm, crates.io and PyPI |
| **Memory and skills** | `memory_save` keeps project facts and preferences; `SKILL.md` playbooks load from `.geminicode/skills`, `.cline/skills` or `.claude/skills` |
| **Git** | Status, diff, commit, pull and push tools |
| **Accounts** | Several Gemini accounts, automatic rotation on rate limits, per-model selection and thinking level |

## Install

Download the latest build from [Releases](https://github.com/soufian3hm/geminicode/releases/latest):

| Platform | File |
|---|---|
| macOS, Apple Silicon | `GeminiCode-<version>-macos-apple-silicon.dmg` |
| macOS, Intel | `GeminiCode-<version>-macos-intel.dmg` |
| Windows 10/11 (x64) | `GeminiCode-<version>-windows-x64-setup.exe` (installer) or `…-windows-x64.zip` (portable) |

**Everything is included.** You only need a Google account with Gemini access:

- **Browser:** if Chrome, Edge or Brave isn't installed, GeminiCode downloads its own private browser (Google's official *Chrome for Testing*). The Windows installer does this during setup; on macOS it happens on first launch. To fetch it ahead of time, run `GeminiCode --install-browser`.
- **WebView2 (Windows):** the installer adds Microsoft's WebView2 runtime if it's missing.

> The macOS build is ad-hoc signed, not notarized. The first time, right-click **GeminiCode.app** and choose **Open**, or run `xattr -dr com.apple.quarantine /Applications/GeminiCode.app`.

> Windows support is newer than macOS. Please [open an issue](https://github.com/soufian3hm/geminicode/issues) if something misbehaves.

## Quick start

1. Open GeminiCode and sign in to Gemini in the window that appears.
2. Click **Open project** and pick a folder.
3. Pick a mode in the composer:
   - **Build**: plans and builds a whole app, then verifies it.
   - **Agent**: works step by step with tools.
   - **Ask**: answers without touching files.
4. Describe what you want. Watch the work log, the live browser and the terminal while it works.

## How it works

```
 ┌──────────────── GeminiCode (Rust: tao + wry + axum + tokio) ────────────────┐
 │                                                                              │
 │  UI (Next.js, embedded) ◄──WebSocket──►  Agent loop ──► tools (fs, shell,    │
 │                                             │             git, web, memory)  │
 │                                             │                                │
 │              Gemini web app ◄── Chrome DevTools Protocol                     │
 │              (your subscription, one or more accounts/tabs)                  │
 │                                             │                                │
 │              In-app browser (native WebView) ◄── browser_* tools             │
 └──────────────────────────────────────────────────────────────────────────────┘
```

The agent reads Gemini's replies, runs the `<tool_call>` blocks it finds, and sends the results back until the task is done and verified.

## Build from source

```bash
git clone https://github.com/soufian3hm/geminicode
cd geminicode
cargo run --release
```

Requires the stable Rust toolchain. The UI ships prebuilt inside `src/ui/next` and is compiled into the binary. To change the UI:

```bash
./scripts/build-ui.sh   # builds ui/ (Next.js) and copies the export into src/ui/next
cargo run               # or: GEMINICODE_UI_DIR=src/ui/next cargo run  to serve from disk
```

Run the tests:

```bash
cargo test
```

## Project layout

```
src/agent/        agent loop, tools, build orchestrator, repair, skills, memory
src/browser/      Chrome/CDP control of Gemini, in-app browser tools
src/server.rs     HTTP + WebSocket API used by the UI
src/main.rs       native window, webviews, menus
ui/               Next.js + Tailwind + shadcn UI source
```

## Releasing

Push a tag such as `v0.2.0`. GitHub Actions builds macOS (Apple Silicon and Intel) and Windows, then attaches them to the release.

## Disclaimer

GeminiCode is an independent open-source project. It is not affiliated with, endorsed by or sponsored by Google. "Gemini" is a trademark of Google LLC. You are responsible for using your Google account in line with Google's terms.

## License

[Apache 2.0](LICENSE). See [NOTICE](NOTICE) for third-party attributions.
