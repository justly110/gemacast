//! Native Win32 status and settings window for the PC tray application.
//!
//! Uses the existing `tao` main-thread message loop (no second message pump)
//! and the `windows-sys` crate already linked by `gemacast-pc`. The window
//! displays live state pushed by the background engine and edits the PC-side
//! `UserConfig` through `AppCommand`s.

#![cfg(target_os = "windows")]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HBRUSH};
use windows_sys::Win32::UI::Controls::{
    BM_GETCHECK, BM_SETCHECK, BST_CHECKED, BST_UNCHECKED, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, TCM_GETCURSEL, TCM_INSERTITEMW, TCIF_TEXT, TCITEMW, WC_EDITW,
    WC_TABCONTROLW, WC_BUTTONW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CW_USEDEFAULT, CreateWindowExW,
    DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, ES_MULTILINE, ES_READONLY, ES_WANTRETURN,
    GetClientRect, GetModuleHandleW, HIWORD, IDC_ARROW, LoadCursorW, LOWORD,
    NMHDR, RegisterClassW, SendMessageW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_SHOW,
    TCN_SELCHANGE, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_GETTEXT,
    WM_GETTEXTLENGTH, WM_NOTIFY, WM_SETTEXT, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
};

use crate::events::{AppCommand, PcUiState, TrayEvent};

const CLASS_NAME: &[u16] = utf16!("GemacastSettingsWindow");
const WINDOW_TITLE: &[u16] = utf16!("Gemacast 状态与设置");

// Control identifiers
const IDC_TAB: isize = 1;
const IDC_STATUS_TEXT: isize = 10;
const IDC_ROUTING_TEXT: isize = 11;
const IDC_TOGGLE_BROADCAST: isize = 12;
const IDC_IDENTITY_TEXT: isize = 13;
const IDC_PORTS_TEXT: isize = 14;
const IDC_DEVICES_TEXT: isize = 20;
const IDC_TRUSTED_TEXT: isize = 21;
const IDC_DEVICE_ID_EDIT: isize = 22;
const IDC_DISCONNECT_DEVICE: isize = 23;
const IDC_FORGET_TRUSTED: isize = 24;
const IDC_AUTOSTART: isize = 30;
const IDC_ISOLATE_OUTPUT: isize = 31;
const IDC_WARN_VIRTUAL: isize = 32;
const IDC_PROXY_EDIT: isize = 33;
const IDC_SAVE_SETTINGS: isize = 34;
const IDC_OPEN_CONFIG_DIR: isize = 35;
const IDC_CLOSE: isize = 40;

const CONTROL_COUNT: usize = 19;
static CONTROL_HWNDS: [AtomicIsize; CONTROL_COUNT] = [const { AtomicIsize::new(0) }; CONTROL_COUNT];
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static BACKGROUND_BRUSH: AtomicIsize = AtomicIsize::new(0);
static COMMAND_TX: OnceLock<mpsc::Sender<AppCommand>> = OnceLock::new();
static WINDOW_REGISTERED: AtomicBool = AtomicBool::new(false);

fn control_id_index(id: isize) -> Option<usize> {
    let index = match id {
        IDC_TAB => 0,
        IDC_STATUS_TEXT => 1,
        IDC_ROUTING_TEXT => 2,
        IDC_TOGGLE_BROADCAST => 3,
        IDC_IDENTITY_TEXT => 4,
        IDC_PORTS_TEXT => 5,
        IDC_DEVICES_TEXT => 6,
        IDC_TRUSTED_TEXT => 7,
        IDC_DEVICE_ID_EDIT => 8,
        IDC_DISCONNECT_DEVICE => 9,
        IDC_FORGET_TRUSTED => 10,
        IDC_AUTOSTART => 11,
        IDC_ISOLATE_OUTPUT => 12,
        IDC_WARN_VIRTUAL => 13,
        IDC_PROXY_EDIT => 14,
        IDC_SAVE_SETTINGS => 15,
        IDC_OPEN_CONFIG_DIR => 16,
        IDC_CLOSE => 17,
        _ => return None,
    };
    Some(index)
}

fn control_hwnd(id: isize) -> HWND {
    control_id_index(id)
        .map(|i| CONTROL_HWNDS[i].load(Ordering::Acquire) as HWND)
        .unwrap_or(std::ptr::null_mut())
}

fn set_control(id: isize, hwnd: HWND) {
    if let Some(i) = control_id_index(id) {
        CONTROL_HWNDS[i].store(hwnd as isize, Ordering::Release);
    }
}

fn to_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_text(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide = to_utf16(text);
    unsafe {
        SendMessageW(hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize);
    }
}

fn get_text(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let len = SendMessageW(hwnd, WM_GETTEXTLENGTH, 0, 0) as usize;
        if len == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len + 1];
        let copied = SendMessageW(hwnd, WM_GETTEXT, (len + 1) as usize, buf.as_mut_ptr() as isize) as usize;
        buf.truncate(copied);
        String::from_utf16_lossy(&buf)
    }
}

fn set_checkbox(id: isize, checked: bool) {
    let hwnd = control_hwnd(id);
    if !hwnd.is_null() {
        unsafe {
            SendMessageW(
                hwnd,
                BM_SETCHECK,
                if checked { BST_CHECKED } else { BST_UNCHECKED } as usize,
                0,
            );
        }
    }
}

fn checkbox_checked(id: isize) -> bool {
    let hwnd = control_hwnd(id);
    if hwnd.is_null() {
        return false;
    }
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as isize }
}

fn send_command(command: AppCommand) {
    if let Some(tx) = COMMAND_TX.get() {
        let _ = tx.try_send(command);
    }
}

fn add_control(
    parent: HWND,
    class: &[u16],
    text: &str,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: isize,
) -> HWND {
    let wide_text = to_utf16(text);
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr() as *const u16,
            wide_text.as_ptr(),
            (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | style) as i32,
            x,
            y,
            w,
            h,
            parent,
            id as HWND,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        set_control(id, hwnd);
        hwnd
    }
}

fn add_tab_item(tab: HWND, index: usize, text: &str) {
    let mut wide = to_utf16(text);
    let mut item = TCITEMW {
        mask: TCIF_TEXT,
        dwState: 0,
        dwStateMask: 0,
        pszText: wide.as_mut_ptr(),
        cchTextMax: 0,
        iImage: -1,
        lParam: 0,
    };
    unsafe {
        SendMessageW(tab, TCM_INSERTITEMW, index, &mut item as *mut _ as isize);
    }
}

fn show_tab(tab_index: isize) {
    let status_ids: &[isize] = &[
        IDC_STATUS_TEXT,
        IDC_ROUTING_TEXT,
        IDC_TOGGLE_BROADCAST,
        IDC_IDENTITY_TEXT,
        IDC_PORTS_TEXT,
    ];
    let device_ids: &[isize] = &[
        IDC_DEVICES_TEXT,
        IDC_TRUSTED_TEXT,
        IDC_DEVICE_ID_EDIT,
        IDC_DISCONNECT_DEVICE,
        IDC_FORGET_TRUSTED,
    ];
    let settings_ids: &[isize] = &[
        IDC_AUTOSTART,
        IDC_ISOLATE_OUTPUT,
        IDC_WARN_VIRTUAL,
        IDC_PROXY_EDIT,
        IDC_SAVE_SETTINGS,
        IDC_OPEN_CONFIG_DIR,
    ];
    let groups = [status_ids, device_ids, settings_ids];
    for (index, ids) in groups.iter().enumerate() {
        let visible = index as isize == tab_index;
        for &id in *ids {
            let hwnd = control_hwnd(id);
            if !hwnd.is_null() {
                unsafe {
                    ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
                }
            }
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_CREATE => {
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let tab = CreateWindowExW(
                    0,
                    WC_TABCONTROLW,
                    std::ptr::null(),
                    (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS) as i32,
                    10,
                    10,
                    760,
                    450,
                    hwnd,
                    IDC_TAB as HWND,
                    instance,
                    std::ptr::null(),
                );
                set_control(IDC_TAB, tab);
                add_tab_item(tab, 0, "状态");
                add_tab_item(tab, 1, "设备");
                add_tab_item(tab, 2, "设置");

                // Status tab
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_MULTILINE | ES_READONLY | ES_WANTRETURN | WS_VSCROLL,
                    24,
                    52,
                    730,
                    160,
                    IDC_STATUS_TEXT,
                );
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_MULTILINE | ES_READONLY | ES_WANTRETURN | WS_VSCROLL,
                    24,
                    222,
                    730,
                    70,
                    IDC_ROUTING_TEXT,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "启动/停止串流",
                    BS_PUSHBUTTON,
                    24,
                    304,
                    150,
                    30,
                    IDC_TOGGLE_BROADCAST,
                );
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_MULTILINE | ES_READONLY | ES_WANTRETURN | WS_VSCROLL,
                    24,
                    342,
                    730,
                    105,
                    IDC_IDENTITY_TEXT,
                );

                // Devices tab
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_MULTILINE | ES_READONLY | ES_WANTRETURN | WS_VSCROLL,
                    24,
                    52,
                    730,
                    200,
                    IDC_DEVICES_TEXT,
                );
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_MULTILINE | ES_READONLY | ES_WANTRETURN | WS_VSCROLL,
                    24,
                    260,
                    730,
                    105,
                    IDC_TRUSTED_TEXT,
                );
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_AUTOHSCROLL,
                    24,
                    378,
                    300,
                    26,
                    IDC_DEVICE_ID_EDIT,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "断开设备",
                    BS_PUSHBUTTON,
                    336,
                    378,
                    120,
                    26,
                    IDC_DISCONNECT_DEVICE,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "移除信任",
                    BS_PUSHBUTTON,
                    466,
                    378,
                    120,
                    26,
                    IDC_FORGET_TRUSTED,
                );

                // Settings tab
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "开机自启动",
                    BS_AUTOCHECKBOX,
                    24,
                    56,
                    300,
                    26,
                    IDC_AUTOSTART,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "麦克风开启时临时隔离虚拟默认输出",
                    BS_AUTOCHECKBOX,
                    24,
                    92,
                    480,
                    26,
                    IDC_ISOLATE_OUTPUT,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "默认输出指向虚拟线缆时显示告警",
                    BS_AUTOCHECKBOX,
                    24,
                    128,
                    480,
                    26,
                    IDC_WARN_VIRTUAL,
                );
                add_control(
                    hwnd,
                    WC_EDITW,
                    "",
                    ES_AUTOHSCROLL,
                    24,
                    178,
                    460,
                    26,
                    IDC_PROXY_EDIT,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "保存设置",
                    BS_PUSHBUTTON,
                    24,
                    220,
                    130,
                    32,
                    IDC_SAVE_SETTINGS,
                );
                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "打开配置目录",
                    BS_PUSHBUTTON,
                    168,
                    220,
                    150,
                    32,
                    IDC_OPEN_CONFIG_DIR,
                );

                add_control(
                    hwnd,
                    WC_BUTTONW,
                    "关闭",
                    BS_PUSHBUTTON,
                    680,
                    472,
                    90,
                    30,
                    IDC_CLOSE,
                );
                show_tab(0);
            }
            0
        }
        WM_ERASEBKGND => {
            unsafe {
                let brush = BACKGROUND_BRUSH.load(Ordering::Acquire) as HBRUSH;
                if !brush.is_null() {
                    let mut rect = std::mem::zeroed();
                    windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect);
                    FillRect(wparam as HWND, &rect, brush);
                }
            }
            1
        }
        WM_COMMAND => {
            let id = LOWORD(wparam) as isize;
            let notification = HIWORD(wparam);
            if notification == BN_CLICKED {
                match id {
                    IDC_CLOSE => {
                        unsafe { ShowWindow(hwnd, SW_HIDE) };
                    }
                    IDC_TOGGLE_BROADCAST => {
                        if CURRENT_BROADCASTING.load(Ordering::Acquire) {
                            send_command(AppCommand::StopBroadcasting);
                        } else {
                            send_command(AppCommand::StartBroadcasting);
                        }
                    }
                    IDC_DISCONNECT_DEVICE => {
                        let id = get_text(control_hwnd(IDC_DEVICE_ID_EDIT)).trim().to_string();
                        if !id.is_empty() {
                            send_command(AppCommand::KickDevice(
                                gemacast_core::domain::types::DeviceId(id),
                            ));
                        }
                    }
                    IDC_FORGET_TRUSTED => {
                        let id = get_text(control_hwnd(IDC_DEVICE_ID_EDIT)).trim().to_string();
                        if !id.is_empty() {
                            send_command(AppCommand::ForgetTrustedDevice(
                                gemacast_core::domain::types::DeviceId(id),
                            ));
                        }
                    }
                    IDC_SAVE_SETTINGS => {
                        send_command(AppCommand::SetLaunchOnStartup(checkbox_checked(IDC_AUTOSTART)));
                        send_command(AppCommand::SetIsolateMicrophoneOutput(checkbox_checked(
                            IDC_ISOLATE_OUTPUT,
                        )));
                        send_command(AppCommand::SetWarnVirtualDefaultOutput(checkbox_checked(
                            IDC_WARN_VIRTUAL,
                        )));
                        send_command(AppCommand::SetUpdateProxy(
                            get_text(control_hwnd(IDC_PROXY_EDIT)).trim().to_string(),
                        ));
                    }
                    IDC_OPEN_CONFIG_DIR => {
                        if let Some(path) = crate::config::config_path().parent() {
                            let _ = open::that(path);
                        }
                    }
                    _ => {}
                }
            }
            0
        }
        WM_NOTIFY => {
            let header = unsafe { (lparam as *const NMHDR).as_ref() };
            if let Some(header) = header
                && header.code == TCN_SELCHANGE
                && header.hwndFrom == control_hwnd(IDC_TAB)
            {
                let selected = unsafe {
                    SendMessageW(control_hwnd(IDC_TAB), TCM_GETCURSEL, 0, 0)
                };
                show_tab(selected);
            }
            0
        }
        WM_CLOSE => {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            0
        }
        WM_DESTROY => {
            MAIN_HWND.store(0, Ordering::Release);
            let brush = BACKGROUND_BRUSH.swap(0, Ordering::AcqRel) as HBRUSH;
            if !brush.is_null() {
                unsafe { DeleteObject(brush as _) };
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

static CURRENT_BROADCASTING: AtomicBool = AtomicBool::new(true);

/// Show (or create) the status/settings window on the main tao thread.
pub fn show(command_tx: mpsc::Sender<AppCommand>) {
    let _ = COMMAND_TX.set(command_tx);
    let hwnd = MAIN_HWND.load(Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
        send_command(AppCommand::RequestStateSnapshot);
        return;
    }

    unsafe {
        let init = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_TAB_CLASSES,
        };
        InitCommonControlsEx(&init);

        if !WINDOW_REGISTERED.swap(true, Ordering::AcqRel) {
            let instance = GetModuleHandleW(std::ptr::null());
            let brush = CreateSolidBrush(0xF4F6F9);
            BACKGROUND_BRUSH.store(brush as isize, Ordering::Release);
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc as WNDPROC),
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: CLASS_NAME.as_ptr(),
            };
            if RegisterClassW(&class) == 0 {
                WINDOW_REGISTERED.store(false, Ordering::Release);
                DeleteObject(brush as _);
                BACKGROUND_BRUSH.store(0, Ordering::Release);
                tracing::error!("[UI] Failed to register settings window class");
                return;
            }
        }

        let hwnd = CreateWindowExW(
            0,
            CLASS_NAME.as_ptr(),
            WINDOW_TITLE.as_ptr(),
            WS_OVERLAPPEDWINDOW as i32,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            800,
            540,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            tracing::error!("[UI] Failed to create settings window");
            return;
        }
        MAIN_HWND.store(hwnd as isize, Ordering::Release);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
    send_command(AppCommand::RequestStateSnapshot);
}

/// Destroy the window during application shutdown.
pub fn shutdown() {
    let hwnd = MAIN_HWND.swap(0, Ordering::AcqRel) as HWND;
    if !hwnd.is_null() {
        unsafe { DestroyWindow(hwnd) };
    }
}

/// Update all displayed state from a background snapshot.
pub fn apply_state(state: &PcUiState) {
    CURRENT_BROADCASTING.store(state.is_broadcasting, Ordering::Release);
    if MAIN_HWND.load(Ordering::Acquire) == 0 {
        return;
    }
    let volume = state
        .pc_output_volume
        .map(|level| format!("{:.0}%", level * 100.0))
        .unwrap_or_else(|| "不可用".to_string());
    let status = format!(
        "Gemacast v{}\r\n\
         串流服务：{}\r\n\
         本机 IP：{}\r\n\
         PC 输出音量：{}\r\n\
         系统默认输出：{}\r\n\
         已连接设备：{} 台\r\n\
         受信任手机：{} 台",
        state.version,
        if state.is_broadcasting { "运行中" } else { "已停止" },
        state.local_ip.as_deref().unwrap_or("未检测到"),
        volume,
        state.default_output_name.as_deref().unwrap_or("不可用"),
        state.devices.len(),
        state.trusted_devices.len(),
    );
    set_text(control_hwnd(IDC_STATUS_TEXT), &status);

    let routing = state.virtual_output_warning.as_deref().unwrap_or(
        "音频路由正常：系统默认输出不是虚拟线缆。\r\n\
         麦克风使用时会自动暂停该手机的电脑声音下行流；会议/录音软件请选择 VB-CABLE 的 CABLE Output 作为麦克风输入。",
    );
    set_text(control_hwnd(IDC_ROUTING_TEXT), routing);

    let identity = format!(
        "PC 设备 ID：{}\r\n\
         TLS 证书指纹：{}\r\n\
         控制端口：TCP 23559 (HTTPS/WSS)\r\n\
         发现端口：UDP 23555    下行音频：UDP 23556\r\n\
         上行麦克风：UDP 23560 / ADB TCP 23561",
        state.pc_device_id, state.pc_certificate_fingerprint,
    );
    set_text(control_hwnd(IDC_IDENTITY_TEXT), &identity);

    let devices = if state.devices.is_empty() {
        "暂无已连接设备".to_string()
    } else {
        state
            .devices
            .iter()
            .map(|d| {
                format!(
                    "{} [{}]\r\n  ID: {}  地址: {}  播放: {}  麦克风: {}  WS: {}",
                    d.name,
                    d.transport,
                    d.device_id,
                    d.addr,
                    if d.playback_active { "是" } else { "否" },
                    if d.microphone_active { "是" } else { "否" },
                    if d.ws_connected { "已连接" } else { "未连接" },
                )
            })
            .collect::<Vec<_>>()
            .join("\r\n")
    };
    set_text(control_hwnd(IDC_DEVICES_TEXT), &devices);

    let trusted = if state.trusted_devices.is_empty() {
        "暂无受信任设备".to_string()
    } else {
        state
            .trusted_devices
            .iter()
            .map(|d| format!("{} [{}]  公钥指纹: {}", d.name, d.device_id, d.key_fingerprint))
            .collect::<Vec<_>>()
            .join("\r\n")
    };
    set_text(control_hwnd(IDC_TRUSTED_TEXT), &trusted);

    let cfg = crate::config::load_config();
    set_checkbox(IDC_AUTOSTART, crate::autostart::is_autostart_enabled());
    set_checkbox(IDC_ISOLATE_OUTPUT, cfg.isolate_microphone_output);
    set_checkbox(IDC_WARN_VIRTUAL, cfg.warn_virtual_default_output);
    let proxy_hwnd = control_hwnd(IDC_PROXY_EDIT);
    if !proxy_hwnd.is_null() && get_text(proxy_hwnd).trim() != cfg.update_proxy.trim() {
        set_text(proxy_hwnd, &cfg.update_proxy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_indices_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for id in 0..64 {
            if let Some(index) = control_id_index(id) {
                assert!(seen.insert(index), "duplicate control index for {id}");
            }
        }
        assert_eq!(seen.len(), CONTROL_COUNT - 1);
    }

    #[test]
    fn utf16_strings_are_null_terminated() {
        assert_eq!(to_utf16("状态"), vec![0x72b6, 0x6001, 0]);
    }
}
