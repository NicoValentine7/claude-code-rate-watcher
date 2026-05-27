mod api_client;
mod app_bundle;
mod auth;
mod autolaunch;
mod codex_rate;
mod config;
mod diagnostics;
mod file_watcher;
mod icon;
mod notification;
mod rate_state;
mod single_instance;
mod statusline;
mod tray;
mod updater;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tao::window::WindowBuilder;
use tray_icon::TrayIconEvent;
use wry::WebViewBuilder;

enum AppEvent {
    FileChanged,
    StatusLineUpdate,
    TimerTick,
    CodexRefreshTick,
    ApiRefreshComplete,
    ManualRefreshComplete(ManualRefreshResult),
    UpdateAvailable(updater::UpdateInfo),
    UpdateNotAvailable,
    UpdateFailed(String),
    Resize(f64),
    AuthLoginSucceeded,
    AuthLoginFailed(String),
    ManualRefresh,
    ToggleWindow(String),
    ToggleApiDirectRead,
}

enum ManualRefreshResult {
    ApiCalled,
    Cooldown(u64),
}

const FILE_CHANGE_DEBOUNCE_INTERVAL: Duration = Duration::from_millis(250);
const CODEX_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const POPOVER_WIDTH: f64 = 340.0;
const POPOVER_HEIGHT: f64 = 200.0;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ccrw {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    diagnostics::init();

    let _single_instance_guard = match single_instance::acquire() {
        Ok(Some(guard)) => {
            diagnostics::event("single_instance.acquired");
            guard
        }
        Ok(None) => {
            diagnostics::event("single_instance.already_running");
            eprintln!("[single-instance] another ccrw instance is already running");
            return;
        }
        Err(err) => {
            diagnostics::event(format!("single_instance.error err={}", err));
            eprintln!("[single-instance] failed to acquire lock: {}", err);
            return;
        }
    };

    // Create .app bundle in /Applications on first run
    app_bundle::ensure_app_bundle();

    let mut event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let proxy = event_loop.create_proxy();

    // --- Popover window (borderless, hidden initially) ---
    let window = WindowBuilder::new()
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_visible(false)
        .with_inner_size(LogicalSize::new(POPOVER_WIDTH, POPOVER_HEIGHT))
        .with_title("Rate Watcher")
        .build(&event_loop)
        .expect("Failed to create window");

    // --- Updater (check for new versions) ---
    let app_updater = std::sync::Arc::new(updater::Updater::new());

    // --- WebView inside the popover ---
    let html = include_str!("popover.html");

    let proxy_ipc = proxy.clone();
    let updater_ipc = app_updater.clone();
    let webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_html(html)
        .with_ipc_handler(move |msg| {
            match msg.body().as_str() {
                "quit" => std::process::exit(0),
                "open_usage" => {
                    let _ = std::process::Command::new("open")
                        .arg("https://claude.ai/settings/usage")
                        .spawn();
                }
                "auth_login" => {
                    diagnostics::event("ipc.auth_login");
                    let proxy_auth = proxy_ipc.clone();
                    std::thread::spawn(move || {
                        let claude_bin = auth::find_claude_binary()
                            .unwrap_or_else(|| std::path::PathBuf::from("claude"));
                        diagnostics::event(format!(
                            "auth.login.start claude_bin={}",
                            claude_bin.display()
                        ));
                        eprintln!("[auth] Running: {} auth login", claude_bin.display());
                        match std::process::Command::new(&claude_bin)
                            .args(["auth", "login"])
                            .output()
                        {
                            Ok(output) if output.status.success() => {
                                diagnostics::event(format!(
                                    "auth.login.success status={} stdout_bytes={} stderr_bytes={}",
                                    output.status,
                                    output.stdout.len(),
                                    output.stderr.len()
                                ));
                                eprintln!("[auth] Login succeeded");
                                let _ = proxy_auth.send_event(AppEvent::AuthLoginSucceeded);
                            }
                            Ok(output) => {
                                let stderr = String::from_utf8_lossy(&output.stderr);
                                diagnostics::event(format!(
                                    "auth.login.failure status={} stdout_bytes={} stderr_bytes={}",
                                    output.status,
                                    output.stdout.len(),
                                    output.stderr.len()
                                ));
                                eprintln!("[auth] Login failed: {}", stderr);
                                let _ = proxy_auth.send_event(AppEvent::AuthLoginFailed(
                                    stderr.trim().to_string(),
                                ));
                            }
                            Err(e) => {
                                diagnostics::event(format!("auth.login.spawn_error err={}", e));
                                eprintln!("[auth] Failed to run claude: {}", e);
                                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                                    "Claude Code CLI not found. Install it first.".to_string()
                                } else {
                                    format!("Failed to start login: {}", e)
                                };
                                let _ = proxy_auth.send_event(AppEvent::AuthLoginFailed(msg));
                            }
                        }
                    });
                }
                "toggle_launch_at_login" => {
                    let _ = autolaunch::toggle();
                }
                msg if msg.starts_with("toggle_window:") => {
                    let key = msg["toggle_window:".len()..].to_string();
                    let _ = proxy_ipc.send_event(AppEvent::ToggleWindow(key));
                }
                "toggle_api_direct_read" => {
                    diagnostics::event("ipc.toggle_api_direct_read");
                    let _ = proxy_ipc.send_event(AppEvent::ToggleApiDirectRead);
                }
                msg if msg.starts_with("resize:") => {
                    if let Ok(h) = msg[7..].parse::<f64>() {
                        let _ = proxy_ipc.send_event(AppEvent::Resize(h));
                    }
                }
                "manual_refresh" => {
                    diagnostics::event("ipc.manual_refresh");
                    let _ = proxy_ipc.send_event(AppEvent::ManualRefresh);
                }
                "check_update" => {
                    let updater_check = updater_ipc.clone();
                    let proxy_check = proxy_ipc.clone();
                    std::thread::spawn(move || match updater_check.check() {
                        Some(info) => {
                            let _ = proxy_check.send_event(AppEvent::UpdateAvailable(info));
                        }
                        None => {
                            let _ = proxy_check.send_event(AppEvent::UpdateNotAvailable);
                        }
                    });
                }
                "apply_update" => {
                    match updater::current_install_kind() {
                        updater::InstallKind::Homebrew => {
                            // Homebrew install: run brew upgrade in background, then restart via stable bin path.
                            let proxy_update = proxy_ipc.clone();
                            std::thread::spawn(move || {
                                let status = std::process::Command::new(updater::brew_binary())
                                .args(["upgrade", "NicoValentine7/tap/claude-code-rate-watcher"])
                                .status();
                                match status {
                                    Ok(s) if s.success() => match updater::homebrew_relaunch_binary()
                                    {
                                        Ok(binary) => updater::restart_app(&binary),
                                        Err(e) => {
                                            let _ =
                                                proxy_update.send_event(AppEvent::UpdateFailed(e));
                                        }
                                    },
                                    Ok(s) => {
                                        let msg = format!("brew upgrade exited with: {}", s);
                                        eprintln!("{}", msg);
                                        let _ = proxy_update.send_event(AppEvent::UpdateFailed(msg));
                                    }
                                    Err(e) => {
                                        let msg = format!("brew upgrade failed: {}", e);
                                        eprintln!("{}", msg);
                                        let _ = proxy_update.send_event(AppEvent::UpdateFailed(msg));
                                    }
                                }
                            });
                        }
                        updater::InstallKind::LooseBinary => {
                            if let Some(info) = updater_ipc.get_available() {
                                let proxy_update = proxy_ipc.clone();
                                std::thread::spawn(move || {
                                    if let Err(e) = updater::Updater::apply_update(&info) {
                                        eprintln!("Update failed: {}", e);
                                        let _ = proxy_update.send_event(AppEvent::UpdateFailed(e));
                                    }
                                });
                            }
                        }
                        updater::InstallKind::AppBundle => {
                            let _ = proxy_ipc.send_event(AppEvent::UpdateFailed(
                                "This app bundle install cannot be updated in-place yet. Use Homebrew or download the latest release.".to_string(),
                            ));
                        }
                        updater::InstallKind::Unknown => {
                            let _ = proxy_ipc.send_event(AppEvent::UpdateFailed(
                                "This install location cannot be updated safely. Download the latest release or reinstall with Homebrew.".to_string(),
                            ));
                        }
                    }
                }
                _ => {}
            }
            let _ = &proxy_ipc; // keep proxy alive
        })
        .build(&window)
        .expect("Failed to create webview");

    // --- Tray icon (menu bar) ---
    let tray_app = tray::TrayApp::new();

    // --- Notification state ---
    let mut notifier = notification::NotificationState::new();

    // --- API poller (fetches real rate limit data) ---
    let api_poller = api_client::ApiPoller::new();
    // Install/update statusline integration before deciding whether API fallback is needed.
    let statusline_installed = ensure_statusline_installed();
    let initial_statusline_loaded = refresh_statusline(&api_poller);

    // --- Initial data load ---
    let mut codex_cache = codex_rate::CodexRateCache::default();
    let mut app_config = config::load();
    let mut visible = app_config.visible;
    let mut api_direct_read_enabled = app_config.api_direct_read_enabled;
    diagnostics::event(format!(
        "config.loaded api_direct_read={} visible_claude_5h={} visible_claude_week={} visible_codex_5h={} visible_codex_week={} statusline_installed={} initial_statusline_loaded={}",
        api_direct_read_enabled,
        visible.claude_5h,
        visible.claude_week,
        visible.codex_5h,
        visible.codex_week,
        statusline_installed,
        initial_statusline_loaded
    ));
    let api_data = api_poller.get_data();
    render_rate_state(
        &webview,
        &tray_app,
        &mut codex_cache,
        &api_data,
        visible,
        api_direct_read_enabled,
    );
    // Set version in UI
    let _ = webview.evaluate_script(&format!("setVersion('{}')", env!("CARGO_PKG_VERSION")));
    let _ = webview.evaluate_script(&format!("setApiDirectRead({})", api_direct_read_enabled));
    // Enable auto-launch by default on first run
    if !autolaunch::is_enabled() {
        let _ = autolaunch::enable();
    }
    let autolaunch_enabled = autolaunch::is_enabled();
    let _ = webview.evaluate_script(&format!("setAutoLaunch({})", autolaunch_enabled));
    let mut pending_file_refresh = DebouncedRefresh::new(FILE_CHANGE_DEBOUNCE_INTERVAL);
    let mut api_refresh_in_flight = false;
    let mut manual_refresh_in_flight = false;

    // --- File watcher ---
    let (tx, rx) = mpsc::channel();
    let _watcher = file_watcher::start_watcher(tx);

    let proxy_watcher = proxy.clone();
    std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            match msg {
                file_watcher::WatcherMessage::FileChanged => {
                    let _ = proxy_watcher.send_event(AppEvent::FileChanged);
                }
                file_watcher::WatcherMessage::StatusLineUpdate => {
                    let _ = proxy_watcher.send_event(AppEvent::StatusLineUpdate);
                }
            }
        }
    });

    // --- Timer (30s tick for countdown updates) ---
    let proxy_timer = proxy.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(30));
            let _ = proxy_timer.send_event(AppEvent::TimerTick);
        }
    });

    // --- Codex local data fallback refresh (fast, no network call) ---
    let proxy_codex_timer = proxy.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(CODEX_REFRESH_INTERVAL);
            let _ = proxy_codex_timer.send_event(AppEvent::CodexRefreshTick);
        }
    });

    // --- Update checker thread ---
    let proxy_update = proxy.clone();
    let updater_clone = app_updater.clone();
    std::thread::spawn(move || {
        // Check on startup (after a short delay)
        std::thread::sleep(Duration::from_secs(5));
        if let Some(info) = updater_clone.check() {
            let _ = proxy_update.send_event(AppEvent::UpdateAvailable(info));
        }
        // Then check periodically
        loop {
            std::thread::sleep(Duration::from_secs(6 * 3600));
            if let Some(info) = updater_clone.check() {
                let _ = proxy_update.send_event(AppEvent::UpdateAvailable(info));
            }
        }
    });

    if should_request_api_refresh(api_direct_read_enabled, initial_statusline_loaded) {
        diagnostics::event("startup.api_refresh_requested");
        request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
    } else {
        diagnostics::event(format!(
            "startup.api_refresh_skipped api_direct_read={} statusline_loaded={}",
            api_direct_read_enabled, initial_statusline_loaded
        ));
    }

    // --- Event receivers ---
    let tray_channel = TrayIconEvent::receiver();
    let mut popover_visible = false;

    // --- Main event loop ---
    event_loop.run(move |event, _, control_flow| {
        let now = Instant::now();
        *control_flow = ControlFlow::WaitUntil(now + Duration::from_millis(100));

        if pending_file_refresh.take_due(now) {
            diagnostics::event("event.file_refresh_due");
            codex_cache.invalidate();
            let statusline_loaded = refresh_statusline(&api_poller);
            let api_data = api_poller.get_data();
            let effective_pct = render_rate_state(
                &webview,
                &tray_app,
                &mut codex_cache,
                &api_data,
                visible,
                api_direct_read_enabled,
            );
            notifier.check_and_notify(effective_pct);
            if should_request_api_refresh(api_direct_read_enabled, statusline_loaded) {
                diagnostics::event("event.file_refresh.api_refresh_requested");
                request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
            }
        }

        // Tray icon click → toggle popover
        if let Ok(TrayIconEvent::Click {
            button: tray_icon::MouseButton::Left,
            button_state: tray_icon::MouseButtonState::Up,
            rect,
            ..
        }) = tray_channel.try_recv()
        {
            popover_visible = !popover_visible;
            api_poller.set_active(popover_visible);
            diagnostics::event(format!("tray.click popover_visible={}", popover_visible));
            if popover_visible {
                // Position below the tray icon, centered horizontally
                let x = rect.position.x + (rect.size.width as f64 / 2.0) - (POPOVER_WIDTH / 2.0);
                let y = rect.position.y + rect.size.height as f64 + 4.0;
                window.set_outer_position(PhysicalPosition::new(x, y));
                window.set_visible(true);
                window.set_focus();
                // Keep the popover responsive: open immediately, then refresh data off the UI thread.
                if refresh_statusline(&api_poller) {
                    diagnostics::event("tray.open.statusline_loaded");
                    let _ = proxy.send_event(AppEvent::ApiRefreshComplete);
                } else if should_request_api_refresh(api_direct_read_enabled, false) {
                    diagnostics::event("tray.open.api_refresh_requested");
                    request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
                }
            } else {
                window.set_visible(false);
            }
        }

        match event {
            // Hide popover when it loses focus
            Event::WindowEvent {
                event: WindowEvent::Focused(false),
                ..
            } => {
                popover_visible = false;
                api_poller.set_active(false);
                window.set_visible(false);
            }

            Event::UserEvent(AppEvent::StatusLineUpdate) => {
                // StatusLine data file was updated by Claude Code
                if let Some(data) = statusline::read_rate_data() {
                    if data.has_rate_limits() {
                        diagnostics::event(format!(
                            "event.statusline_update.loaded {}",
                            data.diagnostic_summary()
                        ));
                        api_poller.set_statusline_data(data.clone());
                        let effective_pct = render_rate_state(
                            &webview,
                            &tray_app,
                            &mut codex_cache,
                            &data,
                            visible,
                            api_direct_read_enabled,
                        );
                        notifier.check_and_notify(effective_pct);
                    } else {
                        diagnostics::event("event.statusline_update.empty_rate_limits");
                        api_poller.clear_statusline();
                        let api_data = api_poller.get_data();
                        render_rate_state(
                            &webview,
                            &tray_app,
                            &mut codex_cache,
                            &api_data,
                            visible,
                            api_direct_read_enabled,
                        );
                        if should_request_api_refresh(api_direct_read_enabled, false) {
                            diagnostics::event("event.statusline_update.api_refresh_requested");
                            request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
                        }
                    }
                } else {
                    diagnostics::event("event.statusline_update.unusable");
                    api_poller.clear_statusline();
                    let api_data = api_poller.get_data();
                    render_rate_state(
                        &webview,
                        &tray_app,
                        &mut codex_cache,
                        &api_data,
                        visible,
                        api_direct_read_enabled,
                    );
                    if should_request_api_refresh(api_direct_read_enabled, false) {
                        diagnostics::event("event.statusline_update.api_refresh_requested");
                        request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
                    }
                }
            }

            Event::UserEvent(AppEvent::FileChanged) => {
                pending_file_refresh.request(Instant::now());
            }

            Event::UserEvent(AppEvent::TimerTick) => {
                let statusline_loaded = refresh_statusline(&api_poller);
                let api_data = api_poller.get_data();
                render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
                if should_request_api_refresh(api_direct_read_enabled, statusline_loaded) {
                    diagnostics::event("timer.api_refresh_requested");
                    request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
                }
            }

            Event::UserEvent(AppEvent::CodexRefreshTick) => {
                let api_data = api_poller.get_data();
                let effective_pct = render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
                notifier.check_and_notify(effective_pct);
            }

            Event::UserEvent(AppEvent::ManualRefresh) => {
                codex_cache.invalidate();
                if api_direct_read_enabled {
                    diagnostics::event("manual_refresh.api_requested");
                    request_manual_refresh(&api_poller, &proxy, &mut manual_refresh_in_flight);
                } else {
                    diagnostics::event("manual_refresh.local_requested");
                    refresh_statusline(&api_poller);
                    let api_data = api_poller.get_data();
                    render_rate_state(
                        &webview,
                        &tray_app,
                        &mut codex_cache,
                        &api_data,
                        visible,
                        api_direct_read_enabled,
                    );
                    let _ = webview.evaluate_script("setRefreshResult('local')");
                }
            }

            Event::UserEvent(AppEvent::ApiRefreshComplete) => {
                api_refresh_in_flight = false;
                let api_data = api_poller.get_data();
                diagnostics::event(format!(
                    "api_refresh.complete {}",
                    api_data.diagnostic_summary()
                ));
                render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
            }

            Event::UserEvent(AppEvent::ManualRefreshComplete(result)) => {
                manual_refresh_in_flight = false;
                let api_data = api_poller.get_data();
                diagnostics::event(format!(
                    "manual_refresh.complete {}",
                    api_data.diagnostic_summary()
                ));
                render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
                match result {
                    ManualRefreshResult::ApiCalled => {
                        let _ = webview.evaluate_script("setRefreshResult('api')");
                    }
                    ManualRefreshResult::Cooldown(remaining) => {
                        let _ = webview.evaluate_script(&format!(
                            "setRefreshResult('cooldown', {})",
                            remaining
                        ));
                    }
                }
            }

            Event::UserEvent(AppEvent::ToggleWindow(ref key)) => {
                if let Some(next) = visible.toggled(key) {
                    visible = next;
                    app_config.visible = visible;
                    config::save(&app_config);
                    let api_data = api_poller.get_data();
                    render_rate_state(
                        &webview,
                        &tray_app,
                        &mut codex_cache,
                        &api_data,
                        visible,
                        api_direct_read_enabled,
                    );
                }
            }

            Event::UserEvent(AppEvent::ToggleApiDirectRead) => {
                api_direct_read_enabled = !api_direct_read_enabled;
                app_config.api_direct_read_enabled = api_direct_read_enabled;
                config::save(&app_config);
                diagnostics::event(format!(
                    "config.api_direct_read_toggled enabled={}",
                    api_direct_read_enabled
                ));
                let _ = webview
                    .evaluate_script(&format!("setApiDirectRead({})", api_direct_read_enabled));
                let api_data = api_poller.get_data();
                render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
            }

            Event::UserEvent(AppEvent::Resize(height)) => {
                let clamped = height.clamp(100.0, 600.0);
                window.set_inner_size(LogicalSize::new(POPOVER_WIDTH, clamped));
            }

            Event::UserEvent(AppEvent::UpdateAvailable(ref info)) => {
                if let Ok(json) = serde_json::to_string(info) {
                    let _ = webview.evaluate_script(&format!("showUpdateBanner({})", json));
                }
            }

            Event::UserEvent(AppEvent::UpdateNotAvailable) => {
                let _ = webview.evaluate_script("showUpToDate()");
            }

            Event::UserEvent(AppEvent::UpdateFailed(ref msg)) => {
                if let Ok(json) = serde_json::to_string(msg) {
                    let _ = webview.evaluate_script(&format!("showUpdateFailed({})", json));
                }
            }

            Event::UserEvent(AppEvent::AuthLoginSucceeded) => {
                diagnostics::event("auth.login.event_succeeded");
                // Fresh credentials were just written to the keychain. Drop the
                // auth-failure backoff so the new token is read right away
                // instead of waiting out AUTH_FAILURE_BACKOFF.
                api_poller.invalidate_cache();
                let statusline_loaded = refresh_statusline(&api_poller);
                let api_data = api_poller.get_data();
                render_rate_state(
                    &webview,
                    &tray_app,
                    &mut codex_cache,
                    &api_data,
                    visible,
                    api_direct_read_enabled,
                );
                if should_request_api_refresh(api_direct_read_enabled, statusline_loaded) {
                    diagnostics::event("auth.login.api_refresh_requested");
                    request_api_refresh(&api_poller, &proxy, &mut api_refresh_in_flight);
                } else {
                    diagnostics::event(format!(
                        "auth.login.api_refresh_skipped api_direct_read={} statusline_loaded={}",
                        api_direct_read_enabled, statusline_loaded
                    ));
                }
            }

            Event::UserEvent(AppEvent::AuthLoginFailed(ref msg)) => {
                diagnostics::event(format!("auth.login.event_failed msg_bytes={}", msg.len()));
                let escaped = msg
                    .replace('\\', "\\\\")
                    .replace('\'', "\\'")
                    .replace('\n', "\\n");
                let _ = webview.evaluate_script(&format!("showAuthError('{}')", escaped));
            }

            _ => {}
        }
    });
}

fn request_api_refresh(
    api_poller: &api_client::ApiPoller,
    proxy: &EventLoopProxy<AppEvent>,
    in_flight: &mut bool,
) {
    if *in_flight {
        diagnostics::event("api_refresh.skip already_in_flight=true");
        return;
    }
    *in_flight = true;
    diagnostics::event("api_refresh.start");

    let api_poller = api_poller.clone();
    let proxy = proxy.clone();
    std::thread::spawn(move || {
        api_poller.poll();
        diagnostics::event(format!(
            "api_refresh.thread_done {}",
            api_poller.get_data().diagnostic_summary()
        ));
        let _ = proxy.send_event(AppEvent::ApiRefreshComplete);
    });
}

fn request_manual_refresh(
    api_poller: &api_client::ApiPoller,
    proxy: &EventLoopProxy<AppEvent>,
    in_flight: &mut bool,
) {
    if *in_flight {
        diagnostics::event("manual_refresh.skip already_in_flight=true");
        return;
    }
    *in_flight = true;
    diagnostics::event("manual_refresh.start");

    let api_poller = api_poller.clone();
    let proxy = proxy.clone();
    std::thread::spawn(move || {
        let api_called = api_poller.force_poll();
        let result = if api_called {
            ManualRefreshResult::ApiCalled
        } else {
            ManualRefreshResult::Cooldown(api_poller.get_cooldown_remaining().unwrap_or(0))
        };
        diagnostics::event(format!(
            "manual_refresh.thread_done api_called={} {}",
            api_called,
            api_poller.get_data().diagnostic_summary()
        ));
        let _ = proxy.send_event(AppEvent::ManualRefreshComplete(result));
    });
}

fn ensure_statusline_installed() -> bool {
    if statusline::is_installed() {
        diagnostics::event("statusline.install already_current=true");
        return true;
    }

    match statusline::install() {
        Ok(created) => {
            diagnostics::event(format!("statusline.install success changed={}", created));
            true
        }
        Err(e) => {
            diagnostics::event(format!("statusline.install failure err={}", e));
            eprintln!("[statusline] Auto-install failed: {}", e);
            false
        }
    }
}

fn should_request_api_refresh(api_direct_read_enabled: bool, statusline_loaded: bool) -> bool {
    // When API Direct Read is enabled, fall back to the API whenever the
    // statusline could not provide fresh data (not installed, missing, or
    // stale). `statusline_loaded` already reflects read_rate_data's staleness
    // check, so this also covers a statusline that has gone stale.
    api_direct_read_enabled && !statusline_loaded
}

fn refresh_statusline(api_poller: &api_client::ApiPoller) -> bool {
    if let Some(data) = statusline::read_rate_data() {
        if !data.has_rate_limits() {
            diagnostics::event("statusline.refresh empty_rate_limits treated_as_missing=true");
            api_poller.clear_statusline();
            return false;
        }
        diagnostics::event(format!(
            "statusline.refresh loaded {}",
            data.diagnostic_summary()
        ));
        api_poller.set_statusline_data(data);
        true
    } else {
        diagnostics::event("statusline.refresh unavailable");
        api_poller.clear_statusline();
        false
    }
}

fn render_rate_state(
    webview: &wry::WebView,
    tray_app: &tray::TrayApp,
    codex_cache: &mut codex_rate::CodexRateCache,
    api_data: &api_client::ApiRateLimitData,
    visible: config::VisibleWindows,
    api_direct_read_enabled: bool,
) -> u32 {
    let codex_data = codex_cache.load_latest();
    let menu_bar = rate_state::menu_bar_summary_for_visible(api_data, codex_data.as_ref(), visible);
    tray_app.update_percent(menu_bar.percent);
    push_to_webview(
        webview,
        api_data,
        codex_data.as_ref(),
        &menu_bar,
        visible,
        api_direct_read_enabled,
    );
    menu_bar.percent
}

#[derive(Debug)]
struct DebouncedRefresh {
    delay: Duration,
    due_at: Option<Instant>,
}

impl DebouncedRefresh {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            due_at: None,
        }
    }

    fn request(&mut self, now: Instant) {
        self.due_at = Some(now + self.delay);
    }

    fn take_due(&mut self, now: Instant) -> bool {
        if self.due_at.is_some_and(|due_at| now >= due_at) {
            self.due_at = None;
            true
        } else {
            false
        }
    }
}

#[derive(serde::Serialize)]
struct DashboardPayload<'a> {
    claude: &'a api_client::ApiRateLimitData,
    codex: Option<&'a codex_rate::CodexRateLimitData>,
    menu_bar: &'a rate_state::MenuBarSummary,
    visible: config::VisibleWindows,
    api_direct_read_enabled: bool,
}

fn push_to_webview(
    webview: &wry::WebView,
    api_data: &api_client::ApiRateLimitData,
    codex_data: Option<&codex_rate::CodexRateLimitData>,
    menu_bar: &rate_state::MenuBarSummary,
    visible: config::VisibleWindows,
    api_direct_read_enabled: bool,
) {
    let payload = DashboardPayload {
        claude: api_data,
        codex: codex_data,
        menu_bar,
        visible,
        api_direct_read_enabled,
    };

    if let Ok(json) = serde_json::to_string(&payload) {
        let _ = webview.evaluate_script(&format!("updateData({})", json));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounced_refresh_waits_for_quiet_period() {
        let mut debounce = DebouncedRefresh::new(Duration::from_millis(250));
        let start = Instant::now();

        debounce.request(start);
        assert!(!debounce.take_due(start + Duration::from_millis(249)));

        debounce.request(start + Duration::from_millis(200));
        assert!(!debounce.take_due(start + Duration::from_millis(449)));
        assert!(debounce.take_due(start + Duration::from_millis(450)));
        assert!(!debounce.take_due(start + Duration::from_millis(451)));
    }

    #[test]
    fn api_refresh_requires_explicit_opt_in_and_no_fresh_statusline() {
        // API Direct Read disabled → never auto-refresh via API.
        assert!(!should_request_api_refresh(false, false));
        assert!(!should_request_api_refresh(false, true));
        // Enabled + fresh statusline data → prefer statusline, skip API.
        assert!(!should_request_api_refresh(true, true));
        // Enabled + missing/stale statusline data → fall back to the API.
        assert!(should_request_api_refresh(true, false));
    }
}
