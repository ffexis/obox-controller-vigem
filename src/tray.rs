//! Windows system tray icon, popup menu, balloon/toast notifications, LED controls,
//! and PrintScreen Snipping-Tool registry toggle.
//!
//! Architecture (Windows):
//! - **Main tray thread (`run_tray`)**: owns a plain Win32 message window (`OBOXTrayWindow`)
//!   that manages the single `Shell_NotifyIconW` icon (loaded from our embedded joystick `.ico`),
//!   handles `TaskbarCreated` explorer restarts, updates the hover tooltip on state diffs, and
//!   dispatches `NIF_INFO` notifications directly on that same tray icon (using `NIIF_USER |
//!   NIIF_LARGE_ICON` + `hBalloonIcon`) — so notifications never spawn a temporary second tray
//!   icon, always show the app's joystick icon, and fire immediately even while the popup menu
//!   is open.
//! - **Dedicated menu thread (`start_menu_thread`)**: owns `muda::Menu`, the visible activatable
//!   host window (`OBOXMenuHost`), and `TrackPopupMenu`, so the tray icon thread is never blocked
//!   by the modal menu loop and notifications can still be delivered while the menu is open.
//! - **Menu watcher thread (`start_menu_watcher`)**: refreshes open menu items on state changes
//!   and posts `WM_CANCELMODE` when foreground switches away (clicking outside the menu).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::driver::REPORT_ID_OUTPUT;

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionStatus {
    Disconnected,
    Connected,
    Connecting,
}

pub type OutputDevice = Arc<Mutex<hidapi::HidDevice>>;

pub struct TrayState {
    pub output_device: Arc<Mutex<Option<OutputDevice>>>,
    pub connection_status: Arc<Mutex<ConnectionStatus>>,
    pub mac_address: Arc<Mutex<String>>,
    pub deadzone_enabled: Arc<AtomicBool>,
}

#[cfg(windows)]
mod win_tray {
    use super::*;
    use muda::{
        CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
    };
    use std::collections::VecDeque;
    use std::mem::size_of;
    use std::sync::atomic::AtomicIsize;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, RedrawWindow, HRGN, RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_VALUE_TYPE,
    };
    use windows::Win32::System::Threading::{
        AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
    };
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_LARGE_ICON, NIIF_USER,
        NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
        DispatchMessageW, EndMenu, FindWindowExW, GetCursorPos, GetForegroundWindow, GetMessageW,
        GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, KillTimer,
        LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TrackPopupMenu, TranslateMessage,
        HICON, HMENU, IDI_APPLICATION, LR_DEFAULTCOLOR, MSG, SM_CXICON, SM_CXSMICON, SM_CYICON,
        SM_CYSMICON, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CANCELMODE, WM_DESTROY, WM_ENTERMENULOOP,
        WM_EXITMENULOOP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_NCLBUTTONDOWN, WM_NCMBUTTONDOWN,
        WM_NCRBUTTONDOWN, WM_NULL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER, WM_XBUTTONDOWN,
        WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    const APP_ICON_BYTES: &[u8] = include_bytes!("boxicons-joystick-filled.ico");

    const TRAY_ICON_UID: u32 = 1;
    const TRAY_POLL_TIMER_ID: usize = 1;

    /// Custom messages on the menu host window (`OBOXMenuHost`).
    const WM_OBOX_SHOW_MENU: u32 = WM_APP + 1;
    const WM_OBOX_REFRESH_MENU: u32 = WM_APP + 2;

    /// Custom messages on the tray icon window (`OBOXTrayWindow`).
    const WM_OBOX_TRAY_CALLBACK: u32 = WM_APP + 10;
    const WM_OBOX_SEND_TOAST: u32 = WM_APP + 11;
    const WM_OBOX_QUIT: u32 = WM_APP + 12;

    static MENU_OPENED: AtomicBool = AtomicBool::new(false);
    static MENU_HOST_HWND: AtomicIsize = AtomicIsize::new(0);
    static MENU_LOOP_ENTERED: AtomicBool = AtomicBool::new(false);
    static MENU_FOREGROUND_OK: AtomicBool = AtomicBool::new(false);

    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

    static TOAST_QUEUE: OnceLock<Mutex<VecDeque<(String, String)>>> = OnceLock::new();
    fn toast_queue() -> &'static Mutex<VecDeque<(String, String)>> {
        TOAST_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
    }

    /// Load an `HICON` at the requested `(width, height)` from our embedded `.ico` bytes.
    /// Falls back to `IDI_APPLICATION` only if decoding fails.
    pub(super) fn load_app_hicon(width: i32, height: i32) -> (HICON, bool) {
        if let Some(slice) = pick_ico_entry_bytes(APP_ICON_BYTES, width, height) {
            unsafe {
                if let Ok(hicon) = CreateIconFromResourceEx(
                    slice,
                    true,
                    0x0003_0000,
                    width,
                    height,
                    LR_DEFAULTCOLOR,
                ) {
                    if !hicon.is_invalid() {
                        return (hicon, true);
                    }
                }
            }
        }
        let fallback = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };
        (fallback, false)
    }

    /// Select the best matching image entry payload from a standard `.ico` file byte slice.
    pub(super) fn pick_ico_entry_bytes(ico: &[u8], target_w: i32, target_h: i32) -> Option<&[u8]> {
        if ico.len() < 6 {
            return None;
        }
        let reserved = u16::from_le_bytes([ico[0], ico[1]]);
        let img_type = u16::from_le_bytes([ico[2], ico[3]]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        if reserved != 0 || img_type != 1 || count == 0 {
            return None;
        }

        let mut best: Option<(i32, &[u8])> = None;
        for i in 0..count {
            let entry_off = 6 + i * 16;
            if entry_off + 16 > ico.len() {
                break;
            }
            let w = if ico[entry_off] == 0 {
                256
            } else {
                ico[entry_off] as i32
            };
            let h = if ico[entry_off + 1] == 0 {
                256
            } else {
                ico[entry_off + 1] as i32
            };
            let size = u32::from_le_bytes([
                ico[entry_off + 8],
                ico[entry_off + 9],
                ico[entry_off + 10],
                ico[entry_off + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                ico[entry_off + 12],
                ico[entry_off + 13],
                ico[entry_off + 14],
                ico[entry_off + 15],
            ]) as usize;
            if size == 0 || offset.saturating_add(size) > ico.len() {
                continue;
            }
            let score = (w - target_w).abs() + (h - target_h).abs();
            let slice = &ico[offset..offset + size];
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, slice));
            }
        }
        best.map(|(_, s)| s)
    }

    fn copy_wide_trunc(dst: &mut [u16], text: &str) {
        dst.fill(0);
        if dst.is_empty() {
            return;
        }
        let max_chars = dst.len() - 1;
        for (i, ch) in text.encode_utf16().take(max_chars).enumerate() {
            dst[i] = ch;
        }
    }

    /// Enqueue a notification and wake the tray icon window to display it immediately on the
    /// main tray icon (even while the popup menu is open). Never blocks the caller.
    pub fn send_toast(title: &str, message: &str) {
        if let Ok(mut q) = toast_queue().lock() {
            // Cap queue length to avoid unbounded growth if called before tray init.
            while q.len() >= 16 {
                q.pop_front();
            }
            q.push_back((title.to_string(), message.to_string()));
        }
        let hwnd = TRAY_HWND.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(HWND(hwnd), WM_OBOX_SEND_TOAST, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Per-thread state owned exclusively by the main tray thread (`OBOXTrayWindow`).
    struct TrayWindowRuntime {
        hwnd: HWND,
        small_icon: HICON,
        small_icon_owned: bool,
        large_icon: HICON,
        large_icon_owned: bool,
        taskbar_created_msg: u32,
        status: Arc<Mutex<ConnectionStatus>>,
        mac: Arc<Mutex<String>>,
        printscreen: Arc<AtomicBool>,
        last_printscreen_check: Instant,
        last_tooltip_status: Option<ConnectionStatus>,
        last_tooltip_mac: String,
        current_tooltip: String,
    }

    impl TrayWindowRuntime {
        fn add_icon(&self) {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            nid.uCallbackMessage = WM_OBOX_TRAY_CALLBACK;
            nid.hIcon = self.small_icon;
            copy_wide_trunc(&mut nid.szTip, &self.current_tooltip);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
        }

        fn remove_icon(&self) {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }

        fn update_tooltip(&mut self, text: &str) {
            self.current_tooltip = text.to_string();
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            nid.uFlags = NIF_TIP;
            copy_wide_trunc(&mut nid.szTip, &self.current_tooltip);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }

        fn show_balloon(&self, title: &str, message: &str) {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_UID;
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
            nid.hBalloonIcon = self.large_icon;
            nid.Anonymous.uTimeout = 5000;
            copy_wide_trunc(&mut nid.szInfoTitle, title);
            copy_wide_trunc(&mut nid.szInfo, message);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }

        fn flush_toasts(&self) {
            let pending: Vec<(String, String)> = match toast_queue().lock() {
                Ok(mut q) => q.drain(..).collect(),
                Err(_) => Vec::new(),
            };
            for (title, msg) in pending {
                self.show_balloon(&title, &msg);
            }
        }

        fn poll_state(&mut self) {
            // Sync PrintScreen registry toggle at ~1s cadence so external Settings changes reflect in menu.
            if self.last_printscreen_check.elapsed() >= Duration::from_secs(1) {
                self.last_printscreen_check = Instant::now();
                self.printscreen
                    .store(print_screen_blocked(), Ordering::SeqCst);
            }

            let status = self
                .status
                .try_lock()
                .map(|s| s.clone())
                .unwrap_or_else(|_| {
                    self.last_tooltip_status
                        .clone()
                        .unwrap_or(ConnectionStatus::Disconnected)
                });
            let mac = self
                .mac
                .try_lock()
                .map(|m| m.clone())
                .unwrap_or_else(|_| self.last_tooltip_mac.clone());

            if self.last_tooltip_status.as_ref() != Some(&status) || self.last_tooltip_mac != mac {
                let tooltip = match status {
                    ConnectionStatus::Connected if !mac.is_empty() => {
                        format!("OBOX Controller — Connected ({})", mac)
                    }
                    ConnectionStatus::Connected => "OBOX Controller — Connected".to_string(),
                    _ => "OBOX Controller — Waiting for controller...".to_string(),
                };
                self.update_tooltip(&tooltip);
                self.last_tooltip_status = Some(status);
                self.last_tooltip_mac = mac;
            }
        }
    }

    impl Drop for TrayWindowRuntime {
        fn drop(&mut self) {
            self.remove_icon();
            unsafe {
                if self.small_icon_owned && !self.small_icon.is_invalid() {
                    let _ = DestroyIcon(self.small_icon);
                }
                if self.large_icon_owned && !self.large_icon.is_invalid() {
                    let _ = DestroyIcon(self.large_icon);
                }
            }
        }
    }

    thread_local! {
        static TRAY_RT: std::cell::RefCell<Option<TrayWindowRuntime>> =
            const { std::cell::RefCell::new(None) };
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_OBOX_TRAY_CALLBACK {
            if (lparam.0 as u32) == WM_RBUTTONUP {
                let host = MENU_HOST_HWND.load(Ordering::SeqCst);
                if host != 0 {
                    unsafe {
                        let _ =
                            PostMessageW(HWND(host), WM_OBOX_SHOW_MENU, WPARAM(0), LPARAM(0));
                    }
                }
            }
            return LRESULT(0);
        }

        if msg == WM_OBOX_SEND_TOAST {
            TRAY_RT.with(|cell| {
                if let Some(rt) = cell.borrow().as_ref() {
                    rt.flush_toasts();
                }
            });
            return LRESULT(0);
        }

        if msg == WM_TIMER && wparam.0 == TRAY_POLL_TIMER_ID {
            TRAY_RT.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut() {
                    rt.poll_state();
                }
            });
            return LRESULT(0);
        }

        if msg == WM_OBOX_QUIT {
            unsafe {
                let _ = KillTimer(hwnd, TRAY_POLL_TIMER_ID);
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }

        if msg == WM_DESTROY {
            TRAY_HWND.store(0, Ordering::SeqCst);
            TRAY_RT.with(|cell| {
                *cell.borrow_mut() = None;
            });
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }

        // Handle Explorer restart (`TaskbarCreated`) so the tray icon reappears automatically.
        let is_taskbar_created = TRAY_RT.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|rt| rt.taskbar_created_msg != 0 && msg == rt.taskbar_created_msg)
        });
        if is_taskbar_created {
            TRAY_RT.with(|cell| {
                if let Some(rt) = cell.borrow().as_ref() {
                    rt.add_icon();
                }
            });
            return LRESULT(0);
        }

        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    // =========================================================================
    // Dedicated popup-menu thread (`OBOXMenuHost`)
    // =========================================================================

    unsafe extern "system" fn menu_host_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if msg == WM_OBOX_REFRESH_MENU {
                if sync_menu_items() {
                    repaint_menus();
                }
                return LRESULT(0);
            }

            if MENU_LOOP_ENTERED.load(Ordering::SeqCst)
                && matches!(
                    msg,
                    WM_LBUTTONDOWN
                        | WM_RBUTTONDOWN
                        | WM_MBUTTONDOWN
                        | WM_XBUTTONDOWN
                        | WM_NCLBUTTONDOWN
                        | WM_NCRBUTTONDOWN
                        | WM_NCMBUTTONDOWN
                )
            {
                let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let mut pt = POINT { x, y };
                if !matches!(msg, WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN) {
                    let _ = ClientToScreen(hwnd, &mut pt);
                }
                if !point_in_any_menu(pt) {
                    let _ = EndMenu();
                    return LRESULT(0);
                }
            }

            match msg {
                WM_ENTERMENULOOP => {
                    MENU_LOOP_ENTERED.store(true, Ordering::SeqCst);
                    return LRESULT(0);
                }
                WM_EXITMENULOOP => {
                    MENU_LOOP_ENTERED.store(false, Ordering::SeqCst);
                }
                _ => {}
            }

            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    struct MenuContext {
        status: Arc<Mutex<ConnectionStatus>>,
        mac: Arc<Mutex<String>>,
        deadzone: Arc<AtomicBool>,
        printscreen: Arc<AtomicBool>,
    }

    struct MenuItems {
        status_item: MenuItem,
        mac_item: MenuItem,
        deadzone_item: MenuItem,
        printscreen_item: CheckMenuItem,
        led_submenu: Submenu,
        last_status: Option<ConnectionStatus>,
        last_mac: String,
        last_deadzone: bool,
        last_printscreen: bool,
        last_led_enabled: Option<bool>,
    }

    impl MenuItems {
        fn sync(&mut self, ctx: &MenuContext) {
            let status = match ctx.status.try_lock() {
                Ok(s) => s.clone(),
                Err(_) => self
                    .last_status
                    .clone()
                    .unwrap_or(ConnectionStatus::Disconnected),
            };
            let mac = match ctx.mac.try_lock() {
                Ok(m) => m.clone(),
                Err(_) => self.last_mac.clone(),
            };
            let deadzone = ctx.deadzone.load(Ordering::SeqCst);
            let printscreen = ctx.printscreen.load(Ordering::SeqCst);

            if self.last_status.as_ref() != Some(&status) {
                self.status_item.set_text(match status {
                    ConnectionStatus::Disconnected => "Status: Disconnected",
                    ConnectionStatus::Connected => "Status: Connected",
                    ConnectionStatus::Connecting => "Status: Waiting for connection",
                });
                let connected = status == ConnectionStatus::Connected;
                if self.last_led_enabled != Some(connected) {
                    self.led_submenu.set_enabled(connected);
                    self.last_led_enabled = Some(connected);
                }
                self.last_status = Some(status);
            }
            if self.last_mac != mac {
                self.mac_item.set_text(&format!(
                    "MAC: {}",
                    if mac.is_empty() { "N/A" } else { &mac }
                ));
                self.last_mac = mac;
            }
            if self.last_deadzone != deadzone {
                self.deadzone_item.set_text(if deadzone {
                    "Deadzone: ON"
                } else {
                    "Deadzone: OFF"
                });
                self.last_deadzone = deadzone;
            }
            if self.last_printscreen != printscreen {
                self.printscreen_item.set_checked(printscreen);
                self.last_printscreen = printscreen;
            }
        }
    }

    struct MenuRuntime {
        items: MenuItems,
        ctx: MenuContext,
    }

    thread_local! {
        static MENU_RT: std::cell::RefCell<Option<MenuRuntime>> =
            const { std::cell::RefCell::new(None) };
    }

    fn start_menu_thread(ctx: MenuContext) {
        std::thread::spawn(move || {
            let menu = Menu::new();

            let status_item = MenuItem::new("Status: Disconnected", true, None);
            let mac_item = MenuItem::new("MAC: N/A", true, None);
            let deadzone_item = MenuItem::with_id(
                MenuId::new("toggle_deadzone"),
                if ctx.deadzone.load(Ordering::SeqCst) {
                    "Deadzone: ON"
                } else {
                    "Deadzone: OFF"
                },
                true,
                None,
            );
            let printscreen_item = CheckMenuItem::with_id(
                MenuId::new("toggle_printscreen"),
                "Block PrintScreen Key",
                true,
                ctx.printscreen.load(Ordering::SeqCst),
                None,
            );

            let red_on = MenuItem::with_id(MenuId::new("red_on"), "Red ON", true, None);
            let red_off = MenuItem::with_id(MenuId::new("red_off"), "Red OFF", true, None);
            let green_on = MenuItem::with_id(MenuId::new("green_on"), "Green ON", true, None);
            let green_off = MenuItem::with_id(MenuId::new("green_off"), "Green OFF", true, None);
            let blue_on = MenuItem::with_id(MenuId::new("blue_on"), "Blue ON", true, None);
            let blue_off = MenuItem::with_id(MenuId::new("blue_off"), "Blue OFF", true, None);

            let rgb_submenu = Submenu::new("RGB Status LED", true);
            rgb_submenu.append(&red_on).ok();
            rgb_submenu.append(&red_off).ok();
            rgb_submenu.append(&green_on).ok();
            rgb_submenu.append(&green_off).ok();
            rgb_submenu.append(&blue_on).ok();
            rgb_submenu.append(&blue_off).ok();

            let consumer_on =
                MenuItem::with_id(MenuId::new("consumer_on"), "Consumer Area ON", true, None);
            let consumer_off =
                MenuItem::with_id(MenuId::new("consumer_off"), "Consumer Area OFF", true, None);
            let home_on = MenuItem::with_id(MenuId::new("home_on"), "HOME Button ON", true, None);
            let home_off =
                MenuItem::with_id(MenuId::new("home_off"), "HOME Button OFF", true, None);

            let led_submenu = Submenu::new("LED Control", false);
            led_submenu.append(&rgb_submenu).ok();
            led_submenu.append(&consumer_on).ok();
            led_submenu.append(&consumer_off).ok();
            led_submenu.append(&home_on).ok();
            led_submenu.append(&home_off).ok();

            let separator1 = PredefinedMenuItem::separator();
            let separator2 = PredefinedMenuItem::separator();
            let separator3 = PredefinedMenuItem::separator();
            let exit_item = MenuItem::with_id(MenuId::new("exit"), "Exit", true, None);

            menu.append(&status_item).ok();
            menu.append(&mac_item).ok();
            menu.append(&separator1).ok();
            menu.append(&deadzone_item).ok();
            menu.append(&printscreen_item).ok();
            menu.append(&separator2).ok();
            menu.append(&led_submenu).ok();
            menu.append(&separator3).ok();
            menu.append(&exit_item).ok();

            let items = MenuItems {
                last_status: None,
                last_mac: String::new(),
                last_deadzone: ctx.deadzone.load(Ordering::SeqCst),
                last_printscreen: ctx.printscreen.load(Ordering::SeqCst),
                last_led_enabled: None,
                status_item,
                mac_item,
                deadzone_item,
                printscreen_item,
                led_submenu,
            };

            MENU_RT.with(|cell| {
                *cell.borrow_mut() = Some(MenuRuntime { items, ctx });
            });

            let hwnd = create_menu_host(&menu);
            if hwnd.0 == 0 {
                return;
            }
            MENU_HOST_HWND.store(hwnd.0, Ordering::SeqCst);

            unsafe {
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    if msg.message == WM_OBOX_SHOW_MENU {
                        sync_menu_items();
                        show_menu(hwnd, &menu);
                    } else {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        });
    }

    fn sync_menu_items() -> bool {
        MENU_RT.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(MenuRuntime { items, ctx }) = borrow.as_mut() else {
                return false;
            };
            let before = (
                items.last_status.clone(),
                items.last_mac.clone(),
                items.last_deadzone,
                items.last_printscreen,
            );
            items.sync(ctx);
            before
                != (
                    items.last_status.clone(),
                    items.last_mac.clone(),
                    items.last_deadzone,
                    items.last_printscreen,
                )
        })
    }

    fn repaint_menus() {
        for h in menu_windows() {
            unsafe {
                let _ = RedrawWindow(
                    h,
                    None,
                    HRGN::default(),
                    RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                );
            }
        }
    }

    fn show_menu(hwnd: HWND, menu: &Menu) {
        unsafe {
            if MENU_OPENED.swap(true, Ordering::SeqCst) {
                return;
            }

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);

            let _ = SetWindowPos(
                hwnd,
                HWND(0),
                pt.x,
                pt.y,
                1,
                1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );

            let mut fg_ok = SetForegroundWindow(hwnd).as_bool();
            if !fg_ok {
                let fg = GetForegroundWindow();
                let self_tid = GetCurrentThreadId();
                let fg_tid = if fg.0 != 0 {
                    GetWindowThreadProcessId(fg, None)
                } else {
                    0
                };
                if fg_tid != 0
                    && fg_tid != self_tid
                    && AttachThreadInput(fg_tid, self_tid, true).as_bool()
                {
                    fg_ok = SetForegroundWindow(hwnd).as_bool();
                    let _ = AttachThreadInput(fg_tid, self_tid, false);
                }
            }
            MENU_FOREGROUND_OK.store(fg_ok && GetForegroundWindow() == hwnd, Ordering::SeqCst);
            MENU_LOOP_ENTERED.store(true, Ordering::SeqCst);

            let _ = TrackPopupMenu(
                HMENU(menu.hpopupmenu() as isize),
                TPM_BOTTOMALIGN | TPM_LEFTALIGN,
                pt.x,
                pt.y,
                0,
                hwnd,
                None,
            );

            MENU_LOOP_ENTERED.store(false, Ordering::SeqCst);
            MENU_FOREGROUND_OK.store(false, Ordering::SeqCst);
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            MENU_OPENED.store(false, Ordering::SeqCst);
        }
    }

    fn menu_windows() -> Vec<HWND> {
        let mut out = Vec::new();
        unsafe {
            let self_pid = GetCurrentProcessId();
            let mut after = HWND(0);
            loop {
                let hwnd = FindWindowExW(HWND(0), after, w!("#32768"), PCWSTR::null());
                if hwnd.0 == 0 {
                    break;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == self_pid && IsWindowVisible(hwnd).as_bool() {
                    out.push(hwnd);
                }
                after = hwnd;
            }
        }
        out
    }

    fn point_in_any_menu(pt: POINT) -> bool {
        menu_windows().into_iter().any(|h| unsafe {
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).is_ok()
                && pt.x >= r.left
                && pt.x < r.right
                && pt.y >= r.top
                && pt.y < r.bottom
        })
    }

    fn create_menu_host(menu: &Menu) -> HWND {
        unsafe {
            let hinstance = HINSTANCE(GetModuleHandleW(None).map(|h| h.0).unwrap_or(0));
            let wc = WNDCLASSW {
                lpfnWndProc: Some(menu_host_proc),
                hInstance: hinstance,
                lpszClassName: w!("OBOXMenuHost"),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("OBOXMenuHost"),
                w!("OBOX Menu Host"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            );
            if hwnd.0 == 0 {
                return hwnd;
            }

            menu.attach_menu_subclass_for_hwnd(hwnd.0);
            hwnd
        }
    }

    fn start_menu_watcher(ctx: MenuContext) {
        std::thread::spawn(move || {
            let mut opened_at: Option<Instant> = None;
            let mut last_post: Option<Instant> = None;
            let mut last_status = ctx.status.try_lock().ok().map(|s| s.clone());
            let mut last_mac = ctx.mac.try_lock().ok().map(|m| m.clone());
            let mut last_deadzone = ctx.deadzone.load(Ordering::SeqCst);
            let mut last_printscreen = ctx.printscreen.load(Ordering::SeqCst);

            loop {
                std::thread::sleep(Duration::from_millis(100));

                let status = ctx.status.try_lock().ok().map(|s| s.clone());
                let mac = ctx.mac.try_lock().ok().map(|m| m.clone());
                let deadzone = ctx.deadzone.load(Ordering::SeqCst);
                let printscreen = ctx.printscreen.load(Ordering::SeqCst);

                let mut changed = false;
                if let Some(value) = status {
                    if last_status.as_ref() != Some(&value) {
                        last_status = Some(value);
                        changed = true;
                    }
                }
                if let Some(value) = mac {
                    if last_mac.as_ref() != Some(&value) {
                        last_mac = Some(value);
                        changed = true;
                    }
                }
                if deadzone != last_deadzone {
                    last_deadzone = deadzone;
                    changed = true;
                }
                if printscreen != last_printscreen {
                    last_printscreen = printscreen;
                    changed = true;
                }

                let in_menu = MENU_LOOP_ENTERED.load(Ordering::SeqCst);
                let host = MENU_HOST_HWND.load(Ordering::SeqCst);
                if changed && in_menu && host != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            HWND(host),
                            WM_OBOX_REFRESH_MENU,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }

                if !in_menu {
                    opened_at = None;
                    last_post = None;
                    continue;
                }
                let started = *opened_at.get_or_insert_with(Instant::now);
                if host == 0
                    || started.elapsed() < Duration::from_millis(400)
                    || !MENU_FOREGROUND_OK.load(Ordering::SeqCst)
                {
                    continue;
                }
                if last_post.is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
                    continue;
                }

                let fg = unsafe { GetForegroundWindow() };
                if fg.0 == host {
                    continue;
                }
                last_post = Some(Instant::now());
                unsafe {
                    let _ = PostMessageW(HWND(host), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                }
            }
        });
    }

    /// Read `HKCU\Control Panel\Keyboard\PrintScreenKeyForSnippingEnabled`.
    fn print_screen_blocked() -> bool {
        use windows::Win32::Foundation::ERROR_SUCCESS;
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w!("Control Panel\\Keyboard"),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                return false;
            }

            let mut data: u32 = 1;
            let mut size = size_of::<u32>() as u32;
            let mut ty = REG_VALUE_TYPE::default();
            let status = RegQueryValueExW(
                hkey,
                w!("PrintScreenKeyForSnippingEnabled"),
                None,
                Some(&mut ty),
                Some(&mut data as *mut u32 as *mut u8),
                Some(&mut size),
            );
            let _ = RegCloseKey(hkey);

            status == ERROR_SUCCESS && ty == REG_DWORD && data == 0
        }
    }

    fn set_print_screen_blocked(blocked: bool) -> bool {
        use windows::Win32::Foundation::ERROR_SUCCESS;
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w!("Control Panel\\Keyboard"),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            ) != ERROR_SUCCESS
            {
                return false;
            }

            let bytes = (if blocked { 0u32 } else { 1u32 }).to_le_bytes();
            let status = RegSetValueExW(
                hkey,
                w!("PrintScreenKeyForSnippingEnabled"),
                0,
                REG_DWORD,
                Some(&bytes),
            );
            let _ = RegCloseKey(hkey);
            status == ERROR_SUCCESS
        }
    }

    enum LedType {
        Red,
        Green,
        Blue,
        Consumer,
        Home,
    }

    fn send_led_command(output: &Arc<Mutex<hidapi::HidDevice>>, led_type: LedType, on: bool) {
        let mut cmd = [0u8; 13];
        cmd[0] = REPORT_ID_OUTPUT;
        cmd[1] = 0x01;

        let (offset, brightness) = match led_type {
            LedType::Red => (2, if on { 0xFF } else { 0x00 }),
            LedType::Green => (4, if on { 0xFF } else { 0x00 }),
            LedType::Blue => (6, if on { 0xFF } else { 0x00 }),
            LedType::Consumer => (10, if on { 0xFF } else { 0x00 }),
            LedType::Home => (8, if on { 0xFF } else { 0x00 }),
        };

        cmd[offset] = if on { 0x01 } else { 0x02 };
        cmd[offset + 1] = brightness;

        if let Ok(dev) = output.lock() {
            let _ = dev.write(&cmd);
        }
    }

    fn handle_menu_event(
        event: &MenuEvent,
        output: &Arc<Mutex<Option<OutputDevice>>>,
        deadzone_enabled: &Arc<AtomicBool>,
        printscreen_blocked: &Arc<AtomicBool>,
    ) {
        if event.id == MenuId::new("exit") {
            let hwnd = TRAY_HWND.load(Ordering::SeqCst);
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(hwnd), WM_OBOX_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            return;
        }

        if event.id == MenuId::new("toggle_deadzone") {
            let prev = deadzone_enabled.load(Ordering::SeqCst);
            deadzone_enabled.store(!prev, Ordering::SeqCst);
            return;
        }

        if event.id == MenuId::new("toggle_printscreen") {
            let target = !print_screen_blocked();
            if set_print_screen_blocked(target) {
                printscreen_blocked.store(target, Ordering::SeqCst);
            }
            return;
        }

        if let Ok(dev) = output.lock() {
            if let Some(d) = &*dev {
                match event.id.as_ref() {
                    "red_on" => send_led_command(d, LedType::Red, true),
                    "red_off" => send_led_command(d, LedType::Red, false),
                    "green_on" => send_led_command(d, LedType::Green, true),
                    "green_off" => send_led_command(d, LedType::Green, false),
                    "blue_on" => send_led_command(d, LedType::Blue, true),
                    "blue_off" => send_led_command(d, LedType::Blue, false),
                    "consumer_on" => send_led_command(d, LedType::Consumer, true),
                    "consumer_off" => send_led_command(d, LedType::Consumer, false),
                    "home_on" => send_led_command(d, LedType::Home, true),
                    "home_off" => send_led_command(d, LedType::Home, false),
                    _ => {}
                }
            }
        }
    }

    pub fn run_tray(state: TrayState) -> Result<(), ()> {
        let printscreen_blocked = Arc::new(AtomicBool::new(print_screen_blocked()));

        let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None).map(|h| h.0).unwrap_or(0)) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: w!("OBOXTrayWindow"),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        // Hidden top-level window (NOT HWND_MESSAGE) so it receives broadcast `TaskbarCreated`
        // messages when explorer.exe restarts.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0),
                w!("OBOXTrayWindow"),
                w!("OBOX Controller Driver"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )
        };
        if hwnd.0 == 0 {
            return Err(());
        }

        let (small_w, small_h) = unsafe {
            (
                GetSystemMetrics(SM_CXSMICON).max(16),
                GetSystemMetrics(SM_CYSMICON).max(16),
            )
        };
        let (large_w, large_h) = unsafe {
            (
                GetSystemMetrics(SM_CXICON).max(32),
                GetSystemMetrics(SM_CYICON).max(32),
            )
        };
        let (small_icon, small_icon_owned) = load_app_hicon(small_w, small_h);
        let (large_icon, large_icon_owned) = load_app_hicon(large_w, large_h);
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        let rt = TrayWindowRuntime {
            hwnd,
            small_icon,
            small_icon_owned,
            large_icon,
            large_icon_owned,
            taskbar_created_msg,
            status: state.connection_status.clone(),
            mac: state.mac_address.clone(),
            printscreen: printscreen_blocked.clone(),
            last_printscreen_check: Instant::now(),
            last_tooltip_status: None,
            last_tooltip_mac: String::new(),
            current_tooltip: "OBOX Controller — Waiting for controller...".to_string(),
        };
        rt.add_icon();

        TRAY_RT.with(|cell| {
            *cell.borrow_mut() = Some(rt);
        });
        TRAY_HWND.store(hwnd.0, Ordering::SeqCst);

        // Flush any toasts queued by the driver thread during startup before the tray icon existed.
        unsafe {
            let _ = PostMessageW(hwnd, WM_OBOX_SEND_TOAST, WPARAM(0), LPARAM(0));
            let _ = SetTimer(hwnd, TRAY_POLL_TIMER_ID, 250, None);
        }

        start_menu_thread(MenuContext {
            status: state.connection_status.clone(),
            mac: state.mac_address.clone(),
            deadzone: state.deadzone_enabled.clone(),
            printscreen: printscreen_blocked.clone(),
        });
        start_menu_watcher(MenuContext {
            status: state.connection_status.clone(),
            mac: state.mac_address.clone(),
            deadzone: state.deadzone_enabled.clone(),
            printscreen: printscreen_blocked.clone(),
        });

        let output_clone = state.output_device.clone();
        let deadzone_clone = state.deadzone_enabled.clone();
        let printscreen_clone = printscreen_blocked.clone();
        std::thread::spawn(move || {
            let receiver = MenuEvent::receiver();
            loop {
                if let Ok(event) = receiver.recv() {
                    handle_menu_event(&event, &output_clone, &deadzone_clone, &printscreen_clone);
                }
            }
        });

        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        Ok(())
    }
}

#[cfg(windows)]
pub fn send_toast(title: &str, message: &str) {
    win_tray::send_toast(title, message);
}

#[cfg(not(windows))]
pub fn send_toast(title: &str, message: &str) {
    eprintln!("[Notification] {}: {}", title, message);
}

#[cfg(windows)]
pub fn run_tray(state: TrayState) -> Result<(), ()> {
    win_tray::run_tray(state)
}

#[cfg(not(windows))]
pub fn run_tray(_state: TrayState) -> Result<(), ()> {
    Err(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::win_tray::*;
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

    #[test]
    fn test_load_app_hicon_succeeds() {
        let (small, small_owned) = load_app_hicon(16, 16);
        assert!(small_owned, "Expected embedded joystick icon to decode");
        assert!(!small.is_invalid());

        let (large, large_owned) = load_app_hicon(32, 32);
        assert!(large_owned, "Expected large embedded joystick icon to decode");
        assert!(!large.is_invalid());

        unsafe {
            let _ = DestroyIcon(small);
            let _ = DestroyIcon(large);
        }
    }
}
