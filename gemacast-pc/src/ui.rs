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
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontIndirectW, CreateSolidBrush, DeleteObject, FillRect, HBRUSH, HDC, HFONT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
    NMHDR, TCM_GETCURSEL, TCM_INSERTITEMW, TCIF_TEXT, TCITEMW, TCN_SELCHANGE, WC_BUTTONW,
    WC_EDITW, WC_TABCONTROLW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CW_USEDEFAULT, CreateWindowExW,
    DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, ES_MULTILINE, ES_READONLY, ES_WANTRETURN,
    GetClientRect, HWND_BOTTOM, IDC_ARROW, LoadCursorW, MINMAXINFO, NONCLIENTMETRICSW,
    RegisterClassW, SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SW_HIDE, SW_SHOW,
    SendMessageW, SetForegroundWindow, SetWindowPos, ShowWindow, SystemParametersInfoW,
    WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_GETTEXT,
    WM_GETTEXTLENGTH, WM_NOTIFY, WM_SETFONT, WM_SETTEXT, WM_SIZE, WNDCLASSW, WS_CHILD,
    WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
};

use crate::events::{AppCommand, PcUiState};

const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const EM_GETFIRSTVISIBLELINE: u32 = 0x00CE;
const EM_LINESCROLL: u32 = 0x00B6;
const WINDOW_STYLE: u32 = (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS) as u32;

// Control identifiers
const IDC_TAB: isize = 1;
const IDC_STATUS_TEXT: isize = 10;
const IDC_ROUTING_TEXT: isize = 11;
const IDC_TOGGLE_BROADCAST: isize = 12;
const IDC_IDENTITY_TEXT: isize = 13;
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

const CONTROL_COUNT: usize = 18;
static CONTROL_HWNDS: [AtomicIsize; CONTROL_COUNT] = [const { AtomicIsize::new(0) }; CONTROL_COUNT];
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static BACKGROUND_BRUSH: AtomicIsize = AtomicIsize::new(0);
static UI_FONT: AtomicIsize = AtomicIsize::new(0);
static COMMAND_TX: OnceLock<mpsc::Sender<AppCommand>> = OnceLock::new();
static WINDOW_REGISTERED: AtomicBool = AtomicBool::new(false);
static CURRENT_BROADCASTING: AtomicBool = AtomicBool::new(true);

fn control_id_index(id: isize) -> Option<usize> {
    let index = match id {
        IDC_TAB => 0,
        IDC_STATUS_TEXT => 1,
        IDC_ROUTING_TEXT => 2,
        IDC_TOGGLE_BROADCAST => 3,
        IDC_IDENTITY_TEXT => 4,
        IDC_DEVICES_TEXT => 5,
        IDC_TRUSTED_TEXT => 6,
        IDC_DEVICE_ID_EDIT => 7,
        IDC_DISCONNECT_DEVICE => 8,
        IDC_FORGET_TRUSTED => 9,
        IDC_AUTOSTART => 10,
        IDC_ISOLATE_OUTPUT => 11,
        IDC_WARN_VIRTUAL => 12,
        IDC_PROXY_EDIT => 13,
        IDC_SAVE_SETTINGS => 14,
        IDC_OPEN_CONFIG_DIR => 15,
        IDC_CLOSE => 16,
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
    if hwnd.is_null() || get_text(hwnd) == text {
        return;
    }
    // WM_SETTEXT resets a multiline edit's scroll offset to the top. The state
    // snapshot refreshes every second, so restore the first visible line after
    // replacing the text.
    let first_line = unsafe { SendMessageW(hwnd, EM_GETFIRSTVISIBLELINE, 0, 0) };
    let wide = to_utf16(text);
    unsafe {
        SendMessageW(hwnd, WM_SETTEXT, 0, wide.as_ptr() as LPARAM);
        if first_line > 0 {
            SendMessageW(hwnd, EM_LINESCROLL, 0, first_line);
        }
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
        let copied =
            SendMessageW(hwnd, WM_GETTEXT, (len + 1) as WPARAM, buf.as_mut_ptr() as LPARAM)
                as usize;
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
                if checked { BST_CHECKED } else { BST_UNCHECKED } as WPARAM,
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
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT }
}

/// Load the checkbox and proxy field values from disk. Only called when the
/// window is created or shown, never from the one-second state refresh, so a
/// click that has not been saved yet is not overwritten.
fn refresh_settings_controls() {
    let cfg = crate::config::load_config();
    set_checkbox(IDC_AUTOSTART, crate::autostart::is_autostart_enabled());
    set_checkbox(IDC_ISOLATE_OUTPUT, cfg.isolate_microphone_output);
    set_checkbox(IDC_WARN_VIRTUAL, cfg.warn_virtual_default_output);
    let proxy_hwnd = control_hwnd(IDC_PROXY_EDIT);
    if !proxy_hwnd.is_null() {
        set_text(proxy_hwnd, &cfg.update_proxy);
    }
}

fn create_ui_font() -> HFONT {
    unsafe {
        let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
        metrics.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            &mut metrics as *mut _ as *mut std::ffi::c_void,
            0,
        ) != 0
        {
            CreateFontIndirectW(&metrics.lfMessageFont)
        } else {
            std::ptr::null_mut()
        }
    }
}

fn apply_font() {
    let font = UI_FONT.load(Ordering::Acquire) as HFONT;
    if font.is_null() {
        return;
    }
    for index in 0..CONTROL_COUNT {
        let hwnd = CONTROL_HWNDS[index].load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 1);
            }
        }
    }
}

fn move_control(id: isize, x: i32, y: i32, w: i32, h: i32) {
    let hwnd = control_hwnd(id);
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Reflow every page for the current client size so resizing the window
/// actually resizes the controls instead of leaving them at their creation
/// coordinates.
fn layout_controls(hwnd: HWND) {
    unsafe {
        let mut rect = std::mem::zeroed::<RECT>();
        if GetClientRect(hwnd, &mut rect) == 0 {
            return;
        }
        let cw = (rect.right - rect.left).max(1);
        let ch = (rect.bottom - rect.top).max(1);

        let margin = 10;
        let close_w = 90;
        let close_h = 30;
        let tab_x = margin;
        let tab_y = margin;
        let tab_w = (cw - margin * 2).max(320);
        let tab_h = (ch - tab_y - margin - close_h - margin).max(240);

        let tab = control_hwnd(IDC_TAB);
        if !tab.is_null() {
            SetWindowPos(
                tab,
                HWND_BOTTOM,
                tab_x,
                tab_y,
                tab_w,
                tab_h,
                SWP_NOACTIVATE,
            );
        }
        move_control(
            IDC_CLOSE,
            cw - margin - close_w,
            ch - margin - close_h,
            close_w,
            close_h,
        );

        let left = tab_x + 14;
        let content_w = (tab_w - 28).max(200);
        let top = tab_y + 42;
        let bottom = (tab_y + tab_h - 13).max(top + 120);
        let gap = 10;

        // Status page
        let routing_h = 70;
        let toggle_h = 30;
        let avail = (bottom - top).max(200);
        let flexible = (avail - routing_h - toggle_h - gap * 3).max(150);
        let status_h = (flexible * 60 / 100).max(80);
        let mut y = top;
        move_control(IDC_STATUS_TEXT, left, y, content_w, status_h);
        y += status_h + gap;
        move_control(IDC_ROUTING_TEXT, left, y, content_w, routing_h);
        y += routing_h + gap;
        move_control(IDC_TOGGLE_BROADCAST, left, y, 150, toggle_h);
        y += toggle_h + gap;
        move_control(IDC_IDENTITY_TEXT, left, y, content_w, (bottom - y).max(40));

        // Devices page
        let row_h = 26;
        let btn_w = 120;
        let row_y = bottom - row_h;
        let trusted_h = (avail * 28 / 100).max(70);
        let devices_h = (row_y - gap - trusted_h - top - gap).max(80);
        move_control(IDC_DEVICES_TEXT, left, top, content_w, devices_h);
        let trusted_y = top + devices_h + gap;
        move_control(
            IDC_TRUSTED_TEXT,
            left,
            trusted_y,
            content_w,
            (row_y - gap - trusted_y).max(60),
        );
        let edit_w = (content_w - btn_w * 2 - gap * 2).max(120);
        move_control(IDC_DEVICE_ID_EDIT, left, row_y, edit_w, row_h);
        move_control(IDC_DISCONNECT_DEVICE, left + edit_w + gap, row_y, btn_w, row_h);
        move_control(
            IDC_FORGET_TRUSTED,
            left + edit_w + gap * 2 + btn_w,
            row_y,
            btn_w,
            row_h,
        );

        // Settings page
        move_control(IDC_AUTOSTART, left, top + 4, content_w, 26);
        move_control(IDC_ISOLATE_OUTPUT, left, top + 40, content_w, 26);
        move_control(IDC_WARN_VIRTUAL, left, top + 76, content_w, 26);
        move_control(IDC_PROXY_EDIT, left, top + 126, content_w, 26);
        move_control(IDC_SAVE_SETTINGS, left, top + 168, 130, 32);
        move_control(IDC_OPEN_CONFIG_DIR, left + 144, top + 168, 150, 32);
    }
}

fn send_command(command: AppCommand) {
    if let Some(tx) = COMMAND_TX.get() {
        let _ = tx.try_send(command);
    }
}

fn add_control(
    parent: HWND,
    class: windows_sys::core::PCWSTR,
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
            class,
            wide_text.as_ptr(),
            WINDOW_STYLE | style,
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
        SendMessageW(tab, TCM_INSERTITEMW, index, &mut item as *mut _ as LPARAM);
    }
}

fn show_tab(tab_index: LRESULT) {
    let status_ids: &[isize] = &[
        IDC_STATUS_TEXT,
        IDC_ROUTING_TEXT,
        IDC_TOGGLE_BROADCAST,
        IDC_IDENTITY_TEXT,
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
        let visible = index as LRESULT == tab_index;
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

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let tab = CreateWindowExW(
                    0,
                    WC_TABCONTROLW,
                    std::ptr::null(),
                    WINDOW_STYLE,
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

                let edit_style = ((ES_MULTILINE | ES_READONLY | ES_WANTRETURN) as u32)
                    | (WS_VSCROLL as u32);
                let btn_style = BS_PUSHBUTTON as u32;
                let check_style = BS_AUTOCHECKBOX as u32;

                add_control(hwnd, WC_EDITW, "", edit_style, 24, 52, 730, 160, IDC_STATUS_TEXT);
                add_control(hwnd, WC_EDITW, "", edit_style, 24, 222, 730, 70, IDC_ROUTING_TEXT);
                add_control(hwnd, WC_BUTTONW, "启动/停止串流", btn_style, 24, 304, 150, 30, IDC_TOGGLE_BROADCAST);
                add_control(hwnd, WC_EDITW, "", edit_style, 24, 342, 730, 105, IDC_IDENTITY_TEXT);

                add_control(hwnd, WC_EDITW, "", edit_style, 24, 52, 730, 200, IDC_DEVICES_TEXT);
                add_control(hwnd, WC_EDITW, "", edit_style, 24, 260, 730, 105, IDC_TRUSTED_TEXT);
                add_control(hwnd, WC_EDITW, "", ES_AUTOHSCROLL as u32, 24, 378, 300, 26, IDC_DEVICE_ID_EDIT);
                add_control(hwnd, WC_BUTTONW, "断开设备", btn_style, 336, 378, 120, 26, IDC_DISCONNECT_DEVICE);
                add_control(hwnd, WC_BUTTONW, "移除信任", btn_style, 466, 378, 120, 26, IDC_FORGET_TRUSTED);

                add_control(hwnd, WC_BUTTONW, "开机自启动", check_style, 24, 56, 300, 26, IDC_AUTOSTART);
                add_control(hwnd, WC_BUTTONW, "麦克风开启时临时隔离虚拟默认输出", check_style, 24, 92, 480, 26, IDC_ISOLATE_OUTPUT);
                add_control(hwnd, WC_BUTTONW, "默认输出指向虚拟线缆时显示告警", check_style, 24, 128, 480, 26, IDC_WARN_VIRTUAL);
                add_control(hwnd, WC_EDITW, "", ES_AUTOHSCROLL as u32, 24, 178, 460, 26, IDC_PROXY_EDIT);
                add_control(hwnd, WC_BUTTONW, "保存设置", btn_style, 24, 220, 130, 32, IDC_SAVE_SETTINGS);
                add_control(hwnd, WC_BUTTONW, "打开配置目录", btn_style, 168, 220, 150, 32, IDC_OPEN_CONFIG_DIR);

                add_control(hwnd, WC_BUTTONW, "关闭", btn_style, 680, 472, 90, 30, IDC_CLOSE);
                // SysTabControl32 会置于兄弟控件 Z 序顶端，其背景会遮住所有页面控件；
                // 显式置底，使各页内容正常显示。
                SetWindowPos(
                    tab,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let font = create_ui_font();
                UI_FONT.store(font as isize, Ordering::Release);
                apply_font();
                refresh_settings_controls();
                layout_controls(hwnd);
                show_tab(0);
            }
            0
        }
        WM_SIZE => {
            layout_controls(hwnd);
            0
        }
        WM_GETMINMAXINFO => {
            let info = lparam as *mut MINMAXINFO;
            if !info.is_null() {
                unsafe {
                    (*info).ptMinTrackSize = POINT { x: 640, y: 480 };
                }
            }
            0
        }
        WM_ERASEBKGND => {
            unsafe {
                let brush = BACKGROUND_BRUSH.load(Ordering::Acquire) as HBRUSH;
                if !brush.is_null() {
                    let mut rect = std::mem::zeroed();
                    GetClientRect(hwnd, &mut rect);
                    FillRect(wparam as HDC, &rect, brush);
                }
            }
            1
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as isize;
            let notification = (wparam >> 16) as u32;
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
                let selected = unsafe { SendMessageW(control_hwnd(IDC_TAB), TCM_GETCURSEL, 0, 0) };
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
            let font = UI_FONT.swap(0, Ordering::AcqRel) as HFONT;
            if !font.is_null() {
                unsafe { DeleteObject(font as _) };
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Show (or create) the status/settings window on the main tao thread.
pub fn show(command_tx: mpsc::Sender<AppCommand>) {
    let _ = COMMAND_TX.set(command_tx);
    let hwnd = MAIN_HWND.load(Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        refresh_settings_controls();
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

        let class_name = to_utf16("GemacastSettingsWindow");
        let window_title = to_utf16("Gemacast 状态与设置");
        if !WINDOW_REGISTERED.swap(true, Ordering::AcqRel) {
            let instance = GetModuleHandleW(std::ptr::null());
            let brush = CreateSolidBrush(0xF4F6F9);
            BACKGROUND_BRUSH.store(brush as isize, Ordering::Release);
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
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
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_OVERLAPPEDWINDOW as u32,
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
