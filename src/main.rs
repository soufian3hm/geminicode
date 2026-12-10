// No console window behind the app on Windows release builds.
#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

use geminicode::browser::GeminiBrowserController;
use geminicode::db::Database;
use geminicode::server::spawn_http_server;
use geminicode::state::{AppState, DesktopCommand};

fn resolve_data_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".geminicode")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "geminicode=info".into()),
        )
        .init();

    // Used by the Windows installer (and available to anyone): fetch the built-in browser, then exit.
    if std::env::args().any(|a| a == "--install-browser") {
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async {
            if geminicode::browser::cdp::TrustedChromeEngine::find_chrome_binary().is_some() {
                println!("A Chromium browser is already available.");
                return Ok(());
            }
            geminicode::browser::bundled::install(|m| println!("{m}")).await.map(|_| ())
        });
    }
    let headless_only = std::env::args().any(|a| a == "--headless-server");
    let data_dir = resolve_data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let db = Database::open(&data_dir.join("geminicode.db"))?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    if headless_only || !cfg!(feature = "desktop") {
        rt.block_on(async move {
            let state = AppState::new(db, data_dir, None);
            let addr = spawn_http_server(state.clone(), 3847).await?;
            GeminiBrowserController::start_background_watcher(state.clone());
            println!("GeminiCode server running at http://{}", addr);
            println!("Press Ctrl+C to stop.");
            tokio::signal::ctrl_c().await?;
            Ok::<(), anyhow::Error>(())
        })?;
        return Ok(());
    }

    #[cfg(feature = "desktop")]
    {
        desktop_app::run_desktop(rt, db, data_dir)?;
    }

    Ok(())
}

#[cfg(feature = "desktop")]
mod desktop_app {
    use super::*;
    use tao::{
        dpi::LogicalSize as TaoLogicalSize,
        event::{Event, StartCause, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        window::WindowBuilder,
    };
    use wry::{
        dpi::{LogicalPosition, LogicalSize},
        Rect, WebContext, WebViewBuilder,
    };

    use geminicode::browser::devpane;

    /// Share of the window width given to the Dev Browser pane (mirrored in the UI's CSS).
    const DEV_PANE_FRACTION: f64 = 0.46;
    /// Minimum Dev Browser pane width in logical pixels (mirrored in the UI's CSS).
    const DEV_PANE_MIN_W: f64 = 380.0;
    /// Height of the UI-drawn toolbar above the Dev Browser pane (mirrored in the UI's CSS).
    const DEV_PANE_TOOLBAR_H: f64 = 52.0;

    /// Routes a `{request_id, ok, value|error}` IPC reply from a child webview to its waiter.
    fn resolve_ipc_reply(state: &Arc<AppState>, rt: &tokio::runtime::Handle, raw: &str) {
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) else {
            return;
        };
        let Some(req_id) = parsed.get("request_id").and_then(|v| v.as_str()) else {
            return;
        };
        let req_id_owned = req_id.to_string();
        let val = if parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            serde_json::json!({
                "__ipc_error": parsed
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown WebView JS error")
            })
        } else {
            parsed.get("value").cloned().unwrap_or(serde_json::Value::Null)
        };
        let st = state.clone();
        rt.spawn(async move {
            if let Some(tx) = st.embedded_ipc_Waiters.write().await.remove(&req_id_owned) {
                let _ = tx.send(val);
            }
        });
    }

    pub fn run_desktop(
        rt: tokio::runtime::Runtime,
        db: Database,
        data_dir: PathBuf,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if std::env::var("GDK_BACKEND").is_err() {
            std::env::set_var("GDK_BACKEND", "x11");
        }

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<DesktopCommand>();
        let state = AppState::new(db, data_dir.clone(), Some(cmd_tx));

        let addr = rt.block_on(spawn_http_server(state.clone(), 3847))?;
        let ui_url = format!("http://{}", addr);
        tracing::info!("GeminiCode UI server listening on {}", ui_url);

        // Start automatic background watcher: probes all linked Gmails silently in --headless=new
        // and auto-detects/tucks new sign-ins without manual "Scan Models" clicks.
        {
            let _enter = rt.enter();
            GeminiBrowserController::start_background_watcher(state.clone());
        }

        let event_loop = EventLoopBuilder::<DesktopCommand>::with_user_event().build();
        #[cfg(target_os = "macos")]
        install_macos_native_menus();
        let proxy = event_loop.create_proxy();

        // Forward async DesktopCommands from Tokio into the native Tao main-thread event loop
        rt.spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if proxy.send_event(cmd).is_err() {
                    break;
                }
            }
        });

        let window = WindowBuilder::new()
            .with_title("GeminiCode — Rust Coding Agent (Gemini Subscription)")
            .with_inner_size(TaoLogicalSize::new(1420.0, 880.0))
            .build(&event_loop)?;

        let mut ui_context = WebContext::new(Some(data_dir.join("ui-webview-profile")));
        let mut gemini_context = WebContext::new(Some(data_dir.join("embedded-gemini-profile")));

        let scale = window.scale_factor();
        let logical = window.inner_size().to_logical::<f64>(scale);

        // Left / Main WebView: ChatGPT-style Rust Coding Agent Interface
        let ui_webview = WebViewBuilder::new_with_web_context(&mut ui_context)
            .with_url(&ui_url)
            .with_bounds(Rect {
                position: LogicalPosition::new(0.0, 0.0).into(),
                size: LogicalSize::new(logical.width, logical.height).into(),
            })
            .with_devtools(true)
            .build_as_child(&window)?;

        // Authentic platform Chrome User-Agent for the Embedded Native WebView split-pane
        let platform_ua = if cfg!(target_os = "macos") {
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        } else if cfg!(target_os = "windows") {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        } else {
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        };

        let ipc_state: Arc<AppState> = state.clone();
        let rt_handle = rt.handle().clone();

        // Right Split-Pane Child WebView: Persistent-cookie Embedded Gemini Browser
        let gemini_webview = WebViewBuilder::new_with_web_context(&mut gemini_context)
            .with_url("https://gemini.google.com/app")
            .with_user_agent(platform_ua)
            .with_visible(false)
            .with_bounds(Rect {
                position: LogicalPosition::new(logical.width * 0.56, 0.0).into(),
                size: LogicalSize::new(logical.width * 0.44, logical.height).into(),
            })
            .with_ipc_handler(move |req| {
                resolve_ipc_reply(&ipc_state, &rt_handle, req.body());
            })
            .with_devtools(true)
            .build_as_child(&window)?;

        // Right Docked Child WebView: in-window Dev Browser shared by the user and the agent.
        // Own profile so dev sites never see the Gemini cookies.
        let mut dev_context = WebContext::new(Some(data_dir.join("dev-browser-profile")));
        let dev_ipc_state = state.clone();
        let dev_rt = rt.handle().clone();
        let load_state = state.clone();
        let title_state = state.clone();
        let popup_tx = state.desktop_tx.clone();
        // Time of the last page-load event: windows a page opens by itself while loading are helpers.
        let last_load = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let last_load_w = last_load.clone();
        let dev_webview = WebViewBuilder::new_with_web_context(&mut dev_context)
            .with_url(devpane::DEV_PANE_BLANK_URL)
            .with_visible(false)
            .with_accept_first_mouse(true)
            // A plain WKWebView UA has no Safari token; sites like YouTube then bail to about:blank.
            .with_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15")
            .with_initialization_script(devpane::DEV_PANE_INIT_JS)
            .with_bounds(Rect {
                position: LogicalPosition::new(logical.width, 0.0).into(),
                size: LogicalSize::new(1.0, 1.0).into(),
            })
            .with_ipc_handler(move |req| {
                resolve_ipc_reply(&dev_ipc_state, &dev_rt, req.body());
            })
            .with_on_page_load_handler(move |ev, url| {
                if let Ok(mut t) = last_load_w.lock() {
                    *t = std::time::Instant::now();
                }
                let loading = matches!(ev, wry::PageLoadEvent::Started);
                load_state.update_dev_pane(|s| {
                    s.url = url;
                    s.loading = loading;
                });
            })
            .with_document_title_changed_handler(move |title| {
                title_state.update_dev_pane(|s| s.title = title);
            })
            .with_new_window_req_handler(move |url| {
                // Keep target=_blank links and window.open() inside the pane.
                // Sites (YouTube) open blank helper windows on load; following those blanks the page.
                // Google sign-in also opens hidden helper frames (accounts.google.com/_/bscframe).
                let helper = url.contains("/_/") || url.contains("bscframe") || url.contains("iframerpc");
                let during_load = last_load.lock().map(|t| t.elapsed() < std::time::Duration::from_secs(4)).unwrap_or(false);
                let real = (url.starts_with("http://") || url.starts_with("https://")) && !helper && !during_load;
                if let (true, Some(tx)) = (real, &popup_tx) {
                    let _ = tx.send(DesktopCommand::DevPaneNavigate(url));
                }
                false
            })
            .with_devtools(true)
            .build_as_child(&window)?;

        let mut split_open = false;
        let mut dev_open = false;
        let mut dev_rect: Option<(f64, f64, f64, f64)> = None;

        let apply_layout = |win: &tao::window::Window,
                            ui: &wry::WebView,
                            gem: &wry::WebView,
                            dev: &wry::WebView,
                            is_split: bool,
                            is_dev: bool,
                            rect: Option<(f64, f64, f64, f64)>| {
            let sf = win.scale_factor();
            let sz = win.inner_size().to_logical::<f64>(sf);
            if is_dev {
                // The UI keeps the full width and draws the browser toolbar in the right column;
                // the native pane sits under that toolbar. Width formula matches the UI's CSS
                // `max(DEV_PANE_MIN_W, DEV_PANE_FRACTION * 100vw)`.
                let right_w = (sz.width * DEV_PANE_FRACTION).max(DEV_PANE_MIN_W).min(sz.width - 320.0).max(0.0).round();
                let _ = gem.set_visible(false);
                let _ = ui.set_bounds(Rect {
                    position: LogicalPosition::new(0.0, 0.0).into(),
                    size: LogicalSize::new(sz.width, sz.height).into(),
                });
                if let Some((x, y, w, h)) = rect {
                    let _ = dev.set_bounds(Rect {
                        position: LogicalPosition::new(x, y).into(),
                        size: LogicalSize::new(w.max(0.0), h.max(0.0)).into(),
                    });
                    let _ = dev.set_visible(w > 1.0 && h > 1.0);
                } else {
                    let _ = dev.set_bounds(Rect {
                        position: LogicalPosition::new(sz.width - right_w, DEV_PANE_TOOLBAR_H).into(),
                        size: LogicalSize::new(right_w, (sz.height - DEV_PANE_TOOLBAR_H).max(0.0)).into(),
                    });
                    let _ = dev.set_visible(true);
                }
            } else if is_split {
                let _ = dev.set_visible(false);
                let left_w = (sz.width * 0.56).round();
                let right_w = (sz.width - left_w).max(320.0);
                let _ = ui.set_bounds(Rect {
                    position: LogicalPosition::new(0.0, 0.0).into(),
                    size: LogicalSize::new(left_w, sz.height).into(),
                });
                let _ = gem.set_bounds(Rect {
                    position: LogicalPosition::new(left_w, 0.0).into(),
                    size: LogicalSize::new(right_w, sz.height).into(),
                });
                let _ = gem.set_visible(true);
            } else {
                let _ = gem.set_visible(false);
                let _ = dev.set_visible(false);
                let _ = ui.set_bounds(Rect {
                    position: LogicalPosition::new(0.0, 0.0).into(),
                    size: LogicalSize::new(sz.width, sz.height).into(),
                });
            }
        };
        let loop_state = state.clone();

        event_loop.run(move |event, _, control_flow| {
            // Keep WebContexts and Tokio runtime alive for the entire window lifetime
            let _keep_alive = (&rt, &ui_context, &gemini_context, &dev_context);
            *control_flow = ControlFlow::Wait;

            match event {
                Event::NewEvents(StartCause::Init) => {}
                Event::WindowEvent {
                    event: WindowEvent::Resized(_),
                    ..
                } => {
                    apply_layout(&window, &ui_webview, &gemini_webview, &dev_webview, split_open, dev_open, dev_rect);
                }
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                } => {
                    *control_flow = ControlFlow::Exit;
                }
                Event::UserEvent(cmd) => match cmd {
                    DesktopCommand::SetEmbeddedVisible(vis) => {
                        split_open = vis;
                        if vis && dev_open {
                            dev_open = false;
                            loop_state.update_dev_pane(|s| s.visible = false);
                        }
                        apply_layout(&window, &ui_webview, &gemini_webview, &dev_webview, split_open, dev_open, dev_rect);
                    }
                    DesktopCommand::DevPaneShow(vis) => {
                        if vis != dev_open {
                            dev_open = vis;
                            if vis {
                                split_open = false;
                            }
                            apply_layout(&window, &ui_webview, &gemini_webview, &dev_webview, split_open, dev_open, dev_rect);
                            loop_state.update_dev_pane(|s| s.visible = vis);
                        }
                    }
                    DesktopCommand::DevPaneNavigate(url) => {
                        let _ = dev_webview.load_url(&url);
                    }
                    DesktopCommand::DevPaneEval { script } => {
                        let _ = dev_webview.evaluate_script(&script);
                    }
                    DesktopCommand::DevPaneRect(r) => {
                        dev_rect = r;
                        apply_layout(&window, &ui_webview, &gemini_webview, &dev_webview, split_open, dev_open, dev_rect);
                    }
                    DesktopCommand::DevPaneReload => {
                        let _ = dev_webview.reload();
                    }
                    DesktopCommand::NavigateEmbedded(url) => {
                        let _ = gemini_webview.load_url(&url);
                    }
                    DesktopCommand::EvalEmbedded { script, .. } => {
                        let _ = gemini_webview.evaluate_script(&script);
                    }
                    DesktopCommand::OpenDevtools => {
                        gemini_webview.open_devtools();
                    }
                },
                _ => {}
            }
        });
    }

    /// Installs a native macOS NSMenu bar with App (Quit ⌘Q) + Edit (Undo ⌘Z, Redo ⇧⌘Z, Cut ⌘X, Copy ⌘C, Paste ⌘V, Select All ⌘A)
    /// so WKWebView receives all standard clipboard and editing keyboard shortcuts through the macOS Responder Chain.
    #[cfg(target_os = "macos")]
    fn install_macos_native_menus() {
        use objc2::{sel, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
        use objc2_foundation::ns_string;

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        unsafe {
            let app = NSApplication::sharedApplication(mtm);
            let main_menu = NSMenu::new(mtm);

            // 1. Application Menu (Quit GeminiCode ⌘Q)
            let app_menu_item = NSMenuItem::new(mtm);
            let app_menu = NSMenu::initWithTitle(mtm.alloc(), ns_string!("GeminiCode"));
            let quit_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Quit GeminiCode"),
                Some(sel!(terminate:)),
                ns_string!("q"),
            );
            app_menu.addItem(&quit_item);
            app_menu_item.setSubmenu(Some(&app_menu));
            main_menu.addItem(&app_menu_item);

            // 2. Edit Menu (Undo, Redo, Cut, Copy, Paste, Select All)
            let edit_menu_item = NSMenuItem::new(mtm);
            let edit_menu = NSMenu::initWithTitle(mtm.alloc(), ns_string!("Edit"));

            let undo_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Undo"),
                Some(sel!(undo:)),
                ns_string!("z"),
            );
            let redo_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Redo"),
                Some(sel!(redo:)),
                ns_string!("Z"),
            );
            redo_item.setKeyEquivalentModifierMask(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            );
            let cut_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Cut"),
                Some(sel!(cut:)),
                ns_string!("x"),
            );
            let copy_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Copy"),
                Some(sel!(copy:)),
                ns_string!("c"),
            );
            let paste_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Paste"),
                Some(sel!(paste:)),
                ns_string!("v"),
            );
            let select_all_item = NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                ns_string!("Select All"),
                Some(sel!(selectAll:)),
                ns_string!("a"),
            );

            edit_menu.addItem(&undo_item);
            edit_menu.addItem(&redo_item);
            edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
            edit_menu.addItem(&cut_item);
            edit_menu.addItem(&copy_item);
            edit_menu.addItem(&paste_item);
            edit_menu.addItem(&select_all_item);

            edit_menu_item.setSubmenu(Some(&edit_menu));
            main_menu.addItem(&edit_menu_item);

            app.setMainMenu(Some(&main_menu));
        }
    }
}
