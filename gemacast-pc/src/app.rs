//! Tray application event loop.
//!
//! Runs the `tao` event loop on the main thread, processing [`TrayEvent`]s
//! from background tasks and [`MenuEvent`]s from user clicks on the system tray.

use crate::dialog as rfd;
use crate::events::{AppCommand, TrayEvent};
use crate::tray::TrayManager;
use std::path::PathBuf;
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::MenuEvent;

/// Display a native error dialog to the user.
fn display_error_dialog(message: String) {
    tracing::error!("FATAL ERROR: {}", message);
    crate::dialog::MessageDialog::new()
        .set_title("Gemacast Error!")
        .set_description(message)
        .set_level(crate::dialog::MessageLevel::Error)
        .set_topmost(true)
        .show();
}

/// Wait for any termination signal (Ctrl+C, stdin "quit", or OS-specific signals).
async fn wait_for_termination(proxy: EventLoopProxy<TrayEvent>) {
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);

    // Ctrl+C
    let tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(()).await;
    });

    #[cfg(windows)]
    {
        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut signal) = tokio::signal::windows::ctrl_close() {
                signal.recv().await;
                let _ = tx.send(()).await;
            }
        });

        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut signal) = tokio::signal::windows::ctrl_break() {
                signal.recv().await;
                let _ = tx.send(()).await;
            }
        });
    }

    #[cfg(unix)]
    {
        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sigterm) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sigterm.recv().await;
                let _ = tx.send(()).await;
            }
        });
    }

    // Stdin "quit" command
    let tx = shutdown_tx.clone();
    tokio::task::spawn_blocking(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while let Ok(bytes) = stdin.read_line(&mut line) {
            if bytes == 0 {
                break;
            }
            if line.trim().eq_ignore_ascii_case("quit") {
                let _ = tx.blocking_send(());
                break;
            }
            line.clear();
        }
    });

    let _ = shutdown_rx.recv().await;
    let _ = proxy.send_event(TrayEvent::ShutdownRequested);
}

/// Run the tray application event loop (blocks the main thread).
pub fn run() {
    let event_loop = EventLoopBuilder::<TrayEvent>::with_user_event().build();

    let (command_tx, command_rx) = tokio::sync::mpsc::channel::<AppCommand>(32);

    let proxy_for_bg = event_loop.create_proxy();

    crate::background::spawn_background_engine(proxy_for_bg, command_rx);

    let proxy_for_term = event_loop.create_proxy();
    std::thread::spawn(|| {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(
                    "Fatal error: Failed to build Tokio runtime for termination listener: {}",
                    e
                );
                std::process::exit(1);
            }
        };

        rt.block_on(async {
            wait_for_termination(proxy_for_term).await;
        });
    });

    let _ = command_tx.try_send(AppCommand::StartBroadcasting);

    let mut tray_manager = match TrayManager::new() {
        Ok(t) => t,
        Err(e) => {
            display_error_dialog(format!("Failed to initialize tray icon: {e}"));
            std::process::exit(1);
        }
    };

    // Path to a downloaded update installer (set by UpdateReady event).
    let mut pending_installer: Option<PathBuf> = None;
    let proxy_for_events = event_loop.create_proxy();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(tray_event) => {
                handle_tray_event(
                    tray_event,
                    &mut tray_manager,
                    &command_tx,
                    &proxy_for_events,
                    control_flow,
                    &mut pending_installer,
                );
            }
            Event::MainEventsCleared => {
                if let Ok(menu_event) = MenuEvent::receiver().try_recv() {
                    handle_menu_event(
                        menu_event.id(),
                        &mut tray_manager,
                        &command_tx,
                        control_flow,
                        &mut pending_installer,
                    );
                }
            }
            Event::LoopDestroyed => {
                let _ = command_tx.try_send(AppCommand::StopAllStreams);
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            _ => {}
        }
    });
}

/// Process a [`TrayEvent`] from the background engine.
fn handle_tray_event(
    event: TrayEvent,
    tray: &mut TrayManager,
    command_tx: &tokio::sync::mpsc::Sender<AppCommand>,
    proxy: &EventLoopProxy<TrayEvent>,
    control_flow: &mut ControlFlow,
    pending_installer: &mut Option<PathBuf>,
) {
    match event {
        TrayEvent::ConnectionApproval {
            request_id,
            name,
            addr,
            key_fingerprint,
            pairing_code,
            replaces_existing_identity,
            response_tx,
        } => {
            let title = if replaces_existing_identity {
                "Gemacast 设备身份已变更"
            } else {
                "Gemacast 连接配对请求"
            };
            let identity_warning = if replaces_existing_identity {
                "\n\n该设备保存的密钥发生变化，通常发生于手机重装系统或重置应用后。点击允许将替换旧的信任密钥。"
            } else {
                ""
            };
            let description = format!(
                "允许设备 {name} ({}) 接收并控制此电脑的音频？{identity_warning}\n\n请确认手机屏幕上展示了相同的 6 位验证码：\n\n{pairing_code}\n\n设备公钥指纹: {}\n请求 ID: {request_id}",
                addr.ip(),
                &key_fingerprint[..key_fingerprint.len().min(16)]
            );
            let proxy = proxy.clone();
            std::thread::spawn(move || {
                let approved = rfd::MessageDialog::new()
                    .set_title(title)
                    .set_description(description)
                    .set_level(rfd::MessageLevel::Info)
                    .set_buttons(rfd::MessageButtons::YesNo)
                    .show()
                    == rfd::MessageDialogResult::Yes;
                let _ = proxy.send_event(TrayEvent::ConnectionApprovalResult {
                    response_tx,
                    approved,
                });
            });
        }
        TrayEvent::ConnectionApprovalResult {
            response_tx,
            approved,
        } => {
            let _ = response_tx.send(approved);
        }
        TrayEvent::UpdateReady {
            version,
            installer_path,
        } => {
            tracing::info!(
                "Update v{} downloaded to {}",
                version,
                installer_path.display()
            );
            tray.show_update_ready(&version);
            *pending_installer = Some(installer_path);
        }
        TrayEvent::UpdateFailed(msg) => {
            tracing::warn!("Update failed: {}", msg);
            tray.show_update_failed();

            let proxy_str = crate::config::load_config().update_proxy;
            let proxy_info = if proxy_str.trim().is_empty() {
                "直连 (未启用代理)".to_string()
            } else {
                proxy_str
            };
            let err_detail = msg.clone();
            std::thread::spawn(move || {
                crate::dialog::MessageDialog::new()
                    .set_title("Gemacast 检查更新失败")
                    .set_description(format!(
                        "连接更新服务器失败！\n\n当前使用的代理：{proxy_info}\n\n详细错误：\n{err_detail}\n\n排查建议：\n1. 若使用代理软件 (如 FLClash/Clash)，请确认代理端口 (默认 7890) 是否正确且代理服务处于运行状态；\n2. 可在托盘菜单的“更新代理”中切换为本地 HTTP 或 SOCKS5 代理再次重试。"
                    ))
                    .set_level(crate::dialog::MessageLevel::Warning)
                    .show();
            });
        }
        TrayEvent::UpdateChecking => {
            tray.show_update_checking();
        }
        TrayEvent::UpdateUpToDate => {
            tray.show_update_up_to_date();
            let current_v = env!("CARGO_PKG_VERSION");
            std::thread::spawn(move || {
                crate::dialog::MessageDialog::new()
                    .set_title("Gemacast 检查更新")
                    .set_description(format!("当前已是最新版本 (v{current_v})，无需更新。"))
                    .set_level(crate::dialog::MessageLevel::Info)
                    .show();
            });
            // Auto-remove the "up to date" item after 5 seconds so it
            // doesn't linger in the menu forever.
            let proxy = proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let _ = proxy.send_event(TrayEvent::ClearUpdateStatus);
            });
        }
        TrayEvent::ClearUpdateStatus => {
            tray.remove_update_up_to_date_item();
            tray.remove_update_checking_item();
        }
        TrayEvent::DiscoveredDevice {
            device_id,
            name,
            addr,
            transport,
        } => {
            tray.add_device(device_id.clone(), &name, addr, transport);
            tray.set_device_connected(&device_id, true);
        }
        TrayEvent::DeviceLost { device_id, .. } => {
            tray.set_device_connected(&device_id, false);
            tray.remove_device(&device_id);
        }
        TrayEvent::FatalError(message) => {
            display_error_dialog(message);
        }
        TrayEvent::FirewallWarning(message) => {
            // Its own thread, like the approval dialog above: a modal shown from
            // here would freeze the tray until the user dismisses it.
            std::thread::spawn(move || {
                crate::dialog::MessageDialog::new()
                    .set_title("Gemacast 防火墙提示")
                    .set_description(message)
                    .set_level(crate::dialog::MessageLevel::Warning)
                    .set_buttons(crate::dialog::MessageButtons::Ok)
                    .show();
            });
        }
        TrayEvent::ShutdownRequested => {
            tracing::info!("Shutdown requested. Tearing down gracefully...");
            let _ = command_tx.try_send(AppCommand::ExitApp);
        }
        TrayEvent::ShutdownComplete => {
            tracing::info!("Shutdown complete. Exiting.");
            #[cfg(target_os = "windows")]
            crate::ui::shutdown();
            *control_flow = ControlFlow::Exit;
        }
        TrayEvent::StateSnapshot(state) => {
            #[cfg(target_os = "windows")]
            crate::ui::apply_state(&state);
            #[cfg(not(target_os = "windows"))]
            let _ = state;
        }
        TrayEvent::VirtualOutputWarning(message) => {
            std::thread::spawn(move || {
                crate::dialog::MessageDialog::new()
                    .set_title("Gemacast 音频路由提示")
                    .set_description(message)
                    .set_level(crate::dialog::MessageLevel::Warning)
                    .show();
            });
        }
    }
}

/// Process a menu click from the system tray.
fn handle_menu_event(
    menu_event: &tray_icon::menu::MenuId,
    tray: &mut TrayManager,
    command_tx: &tokio::sync::mpsc::Sender<AppCommand>,
    _control_flow: &mut ControlFlow,
    pending_installer: &mut Option<PathBuf>,
) {
    // --- Update install click ---
    if let Some(ref update_item) = tray.update_menu_item
        && *menu_event == update_item.id()
    {
        if let Some(installer_path) = pending_installer.as_ref() {
            let confirmed = rfd::MessageDialog::new()
                .set_title("Gemacast 软件更新")
                .set_description(
                    "新版本 Gemacast 已下载完成。\n\n\
                     点击“确定”立即退出并安装更新。",
                )
                .set_level(rfd::MessageLevel::Info)
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();

            if confirmed == rfd::MessageDialogResult::Ok {
                match crate::updater::install_update(installer_path) {
                    Ok(must_exit_now) => {
                        if must_exit_now {
                            // Linux: new binary already spawned, exit immediately.
                            std::process::exit(0);
                        }
                        // Windows/macOS: MSI/DMG launched asynchronously.
                        // Small delay so the installer has time to start before
                        // we exit, avoiding a race where the installer hasn't
                        // launched yet.
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        std::process::exit(0);
                    }
                    Err(e) => {
                        rfd::MessageDialog::new()
                            .set_title("更新失败")
                            .set_description(format!("启动安装程序失败: {e}"))
                            .set_level(rfd::MessageLevel::Error)
                            .show();
                    }
                }
            } else {
                // User cancelled — clean up the downloaded file.
                crate::updater::cleanup_update(installer_path);
                *pending_installer = None;
                tray.remove_update_item();
            }
        }
        return;
    }

    // --- "Update failed — click to retry" click ---
    if let Some(ref failed_item) = tray.update_failed_menu_item
        && *menu_event == failed_item.id()
    {
        tray.remove_update_failed_item();
        let _ = command_tx.try_send(AppCommand::CheckForUpdates);
        return;
    }

    // --- "Status & Settings" click ---
    if *menu_event == tray.settings_menu_item.id() {
        #[cfg(target_os = "windows")]
        crate::ui::show(command_tx.clone());
        return;
    }

    // --- "Check for Updates" click ---
    if *menu_event == tray.check_update_menu_item.id() {
        let _ = command_tx.try_send(AppCommand::CheckForUpdates);
        return;
    }

    // --- Update proxy settings ---
    if *menu_event == tray.proxy_direct_item.id() {
        let mut cfg = crate::config::load_config();
        cfg.update_proxy.clear();
        if let Err(e) = crate::config::save_config(&cfg) {
            tracing::warn!("Failed to save config: {}", e);
        }
        tray.update_proxy_status("");
        std::thread::spawn(|| {
            crate::dialog::MessageDialog::new()
                .set_title("更新代理设置")
                .set_description("已切换为直连 (不使用代理)。")
                .set_level(crate::dialog::MessageLevel::Info)
                .show();
        });
        return;
    }

    if *menu_event == tray.proxy_clash_item.id() {
        let mut cfg = crate::config::load_config();
        cfg.update_proxy = "http://127.0.0.1:7890".to_string();
        if let Err(e) = crate::config::save_config(&cfg) {
            tracing::warn!("Failed to save config: {}", e);
        }
        tray.update_proxy_status(&cfg.update_proxy);
        std::thread::spawn(|| {
            crate::dialog::MessageDialog::new()
                .set_title("更新代理设置")
                .set_description("已设置为本地 HTTP 代理: http://127.0.0.1:7890\n仅在检查更新和下载时生效。")
                .set_level(crate::dialog::MessageLevel::Info)
                .show();
        });
        return;
    }

    if *menu_event == tray.proxy_socks5_item.id() {
        let mut cfg = crate::config::load_config();
        cfg.update_proxy = "socks5://127.0.0.1:7890".to_string();
        if let Err(e) = crate::config::save_config(&cfg) {
            tracing::warn!("Failed to save config: {}", e);
        }
        tray.update_proxy_status(&cfg.update_proxy);
        std::thread::spawn(|| {
            crate::dialog::MessageDialog::new()
                .set_title("更新代理设置")
                .set_description("已设置为本地 SOCKS5 代理: socks5://127.0.0.1:7890\n仅在检查更新和下载时生效。")
                .set_level(crate::dialog::MessageLevel::Info)
                .show();
        });
        return;
    }

    if *menu_event == tray.proxy_custom_item.id() {
        let current_val = crate::config::load_config().update_proxy;
        if let Some(new_proxy) = prompt_custom_proxy(&current_val) {
            let trimmed = new_proxy.trim().to_string();
            let mut cfg = crate::config::load_config();
            cfg.update_proxy = trimmed;
            if let Err(e) = crate::config::save_config(&cfg) {
                tracing::warn!("Failed to save config: {}", e);
            }
            tray.update_proxy_status(&cfg.update_proxy);
            let msg = if cfg.update_proxy.is_empty() {
                "已切换为直连 (不使用代理)。".to_string()
            } else {
                format!("更新代理已设置为: {}\n仅在检查更新和下载时生效。", cfg.update_proxy)
            };
            std::thread::spawn(move || {
                crate::dialog::MessageDialog::new()
                    .set_title("更新代理设置")
                    .set_description(msg)
                    .set_level(crate::dialog::MessageLevel::Info)
                    .show();
            });
        }
        return;
    }

    // --- Device click (to kick it) ---
    if let Some(device_id) = tray.find_device_by_menu_id(menu_event) {
        if let Err(e) = command_tx.try_send(AppCommand::KickDevice(device_id.clone())) {
            display_error_dialog(e.to_string());
        }
        // Update tray immediately for responsive UI
        tray.set_device_connected(&device_id, false);
        tray.remove_device(&device_id);
        return;
    }

    // --- Broadcast toggle ---
    if *menu_event == tray.broadcast_toggle_item.id() {
        let text = tray.broadcast_toggle_item.text();
        let currently_broadcasting = text.contains("Stop") || text.contains("停止");

        let command = if currently_broadcasting {
            AppCommand::StopBroadcasting
        } else {
            AppCommand::StartBroadcasting
        };

        if let Err(e) = command_tx.try_send(command) {
            display_error_dialog(format!("切换推流状态失败: {e}"));
        } else if currently_broadcasting {
            tray.broadcast_toggle_item.set_text("启动串流");
        } else {
            tray.broadcast_toggle_item.set_text("停止串流");
        }
        return;
    }

    // --- Launch on Startup toggle ---
    if *menu_event == tray.launch_on_startup_item.id() {
        // CheckMenuItem auto-toggles on click, so is_checked() already
        // reflects the user's desired state — no need to invert or set_checked.
        let new_state = tray.launch_on_startup_item.is_checked();

        if let Err(e) = crate::autostart::set_autostart(new_state) {
            tracing::warn!("Failed to update autostart: {}", e);
        }

        let mut cfg = crate::config::load_config();
        cfg.launch_on_startup = new_state;
        if let Err(e) = crate::config::save_config(&cfg) {
            tracing::warn!("Failed to save config: {}", e);
        }
        return;
    }

    // --- Quit ---
    if *menu_event == tray.quit_menu_item.id() {
        let _ = command_tx.try_send(AppCommand::ExitApp);
    }
}

/// Prompt the user for a custom proxy string using a lightweight input dialog on Windows.
fn prompt_custom_proxy(current: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let script = format!(
            r#"[void][System.Reflection.Assembly]::LoadWithPartialName('Microsoft.VisualBasic'); [Microsoft.VisualBasic.Interaction]::InputBox('请输入更新代理地址 (例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:10808)，留空表示直连:', 'Gemacast 更新代理设置', '{}')"#,
            current.replace('\'', "''")
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if output.status.success() {
            let res = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Some(res)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = current;
        None
    }
}
