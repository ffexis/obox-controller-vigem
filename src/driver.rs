//! Core OBOX Bluetooth controller -> ViGEmBus Xbox 360 forwarding engine.
//!
//! Shared by both the GUI tray binary (`obox-controller-driver`) and the console
//! CLI binary (`obox-controller-cli`).

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::ffi::CString;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use vigem_client::{Client, TargetId, XGamepad, Xbox360Wired, XNotification};

use crate::hidhide::{self, ConfigureOutcome, HidHideError};
use crate::tray::ConnectionStatus;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const VENDOR_ID: u16 = 0x0A5C;
pub const PRODUCT_ID: u16 = 0x4502;

const STICK_CENTER: i32 = 32768;
const STICK_DEADZONE: i32 = 2000;
const JITTER_TOLERANCE: i32 = 64;
const TRIGGER_THRESHOLD: u16 = 100;

const REPORT_ID_GAMEPAD: u8 = 0x07;
const REPORT_ID_CONSUMER: u8 = 0x0A;
pub const REPORT_ID_OUTPUT: u8 = 0xB3;

const USAGE_BACK: u16 = 0x224;
const USAGE_MENU: u16 = 0x040;
const USAGE_HOME: u16 = 0x223;

const XBUTTON_UP: u16 = 0x0001;
const XBUTTON_DOWN: u16 = 0x0002;
const XBUTTON_LEFT: u16 = 0x0004;
const XBUTTON_RIGHT: u16 = 0x0008;
const XBUTTON_START: u16 = 0x0010;
const XBUTTON_BACK: u16 = 0x0020;
const XBUTTON_L3: u16 = 0x0040;
const XBUTTON_R3: u16 = 0x0080;
const XBUTTON_LB: u16 = 0x0100;
const XBUTTON_RB: u16 = 0x0200;
const XBUTTON_GUIDE: u16 = 0x0400;
const XBUTTON_A: u16 = 0x1000;
const XBUTTON_B: u16 = 0x2000;
const XBUTTON_X: u16 = 0x4000;
const XBUTTON_Y: u16 = 0x8000;

/// Link watchdog interval (ms).
const LINK_PROBE_INTERVAL_MS: u64 = 500;

pub const VIGEM_DOWNLOAD_URL: &str = "https://github.com/nefarius/ViGEmBus/releases";

pub type OutputDevice = Arc<Mutex<hidapi::HidDevice>>;

/// Panic-free stderr logging (safe even in `#![windows_subsystem = "windows"]` builds).
macro_rules! log_e {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stderr(), $($arg)*);
    }};
}

/// Optional shared state + notification hooks for a session.
pub struct SessionHooks {
    pub output_device: Option<Arc<Mutex<Option<OutputDevice>>>>,
    pub connection_status: Option<Arc<Mutex<ConnectionStatus>>>,
    pub mac_address: Option<Arc<Mutex<String>>>,
    pub on_connected: Option<Box<dyn Fn(&str) + Send + Sync>>,
    pub on_disconnected: Option<Box<dyn Fn(&str) + Send + Sync>>,
}

impl Default for SessionHooks {
    fn default() -> Self {
        Self {
            output_device: None,
            connection_status: None,
            mac_address: None,
            on_connected: None,
            on_disconnected: None,
        }
    }
}

/// Actionable text shown when the ViGEmBus driver is missing.
pub fn vigem_missing_message() -> String {
    format!(
        "ViGEmBus driver not found.\n\n\
         This program needs the ViGEmBus virtual gamepad driver to present\n\
         the OBOX controller to Windows as an Xbox 360 gamepad.\n\n\
         Please install ViGEmBus, then start the program again:\n\
         {}\n\n\
         Note: a restart may be required after installing.",
        VIGEM_DOWNLOAD_URL
    )
}

/// Acquire the global named mutex shared by both tray and CLI driver instances.
/// Returns `true` if this process is the sole active driver instance.
#[cfg(windows)]
pub fn check_single_instance() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    unsafe {
        let name = HSTRING::from("OBOXControllerDriverMutex");
        match CreateMutexW(None, false, &name) {
            Ok(_) => {
                let err = GetLastError();
                err != ERROR_ALREADY_EXISTS
            }
            Err(_) => false,
        }
    }
}

#[cfg(not(windows))]
pub fn check_single_instance() -> bool {
    true
}

#[cfg(windows)]
pub fn show_error_dialog(message: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};

    let text = HSTRING::from(message);
    let title = HSTRING::from("OBOX Controller Driver");
    unsafe {
        let _ = MessageBoxW(None, &text, &title, MB_ICONERROR);
    }
}

#[cfg(not(windows))]
pub fn show_error_dialog(message: &str) {
    log_e!("[Error] {}", message);
}

/// Event-driven HID arrival notifier backed by a dedicated message-only Win32 window
/// listening to `WM_DEVICECHANGE` for `GUID_DEVINTERFACE_HID`.
///
/// Running on its own thread keeps `WM_DEVICECHANGE` completely separate from both
/// winit and the tray menu thread, while waking the reconnect loop in milliseconds
/// when a Bluetooth controller pairs or reconnects (instead of waiting up to 3 s).
pub struct DeviceArrivalNotifier {
    state: Arc<(Mutex<u64>, Condvar)>,
}

impl DeviceArrivalNotifier {
    pub fn start() -> Self {
        let state = Arc::new((Mutex::new(0u64), Condvar::new()));
        #[cfg(windows)]
        {
            let state_clone = state.clone();
            let _ = thread::Builder::new()
                .name("hid-arrival-watcher".into())
                .spawn(move || run_device_watcher(state_clone));
        }
        Self { state }
    }

    pub fn generation(&self) -> u64 {
        *self.state.0.lock().unwrap()
    }

    /// Block until a HID arrival event bumps the generation past `seen_gen`,
    /// `should_exit` becomes true, or `timeout` elapses.
    /// Returns the latest generation number.
    pub fn wait_since(
        &self,
        seen_gen: u64,
        timeout: Duration,
        should_exit: Option<&AtomicBool>,
    ) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.0.lock().unwrap();
        loop {
            if *guard != seen_gen {
                return *guard;
            }
            if should_exit.is_some_and(|f| f.load(Ordering::SeqCst)) {
                return *guard;
            }
            let now = Instant::now();
            if now >= deadline {
                return *guard;
            }
            // Wait in bounded slices so `should_exit` is noticed promptly.
            let slice = (deadline - now).min(Duration::from_millis(200));
            let (g, _) = self.state.1.wait_timeout(guard, slice).unwrap();
            guard = g;
        }
    }
}

#[cfg(windows)]
fn run_device_watcher(state: Arc<(Mutex<u64>, Condvar)>) {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::OnceLock;
    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW,
        RegisterClassW, RegisterDeviceNotificationW, TranslateMessage,
        UnregisterDeviceNotification, DBT_DEVICEARRIVAL, DBT_DEVNODES_CHANGED,
        DBT_DEVTYP_DEVICEINTERFACE, DEVICE_NOTIFY_WINDOW_HANDLE,
        DEV_BROADCAST_DEVICEINTERFACE_W, HMENU, HWND_MESSAGE, MSG,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_DEVICECHANGE, WNDCLASSW,
    };

    static WATCHER_STATE: OnceLock<Arc<(Mutex<u64>, Condvar)>> = OnceLock::new();
    let _ = WATCHER_STATE.set(state);

    unsafe extern "system" fn watcher_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DEVICECHANGE {
            let event = wparam.0 as u32;
            if event == DBT_DEVICEARRIVAL || event == DBT_DEVNODES_CHANGED {
                if let Some(st) = WATCHER_STATE.get() {
                    if let Ok(mut g) = st.0.lock() {
                        *g = g.wrapping_add(1);
                        st.1.notify_all();
                    }
                }
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None).map(|h| h.0).unwrap_or(0));
        let wc = WNDCLASSW {
            lpfnWndProc: Some(watcher_proc),
            hInstance: hinstance,
            lpszClassName: w!("OBOXDeviceWatcher"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("OBOXDeviceWatcher"),
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            HMENU::default(),
            hinstance,
            None,
        );
        if hwnd.0 == 0 {
            return;
        }

        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_reserved: 0,
            dbcc_classguid: hidhide::GUID_DEVINTERFACE_HID,
            dbcc_name: [0],
        };

        let notif = RegisterDeviceNotificationW(
            windows::Win32::Foundation::HANDLE(hwnd.0),
            &filter as *const _ as *const c_void,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Ok(h) = notif {
            let _ = UnregisterDeviceNotification(h);
        }
    }
}

/// Check whether any OBOX HID interface is currently visible via `hidapi`.
pub fn is_obox_present(hid: &hidapi::HidApi) -> bool {
    hid.device_list()
        .any(|d| d.vendor_id() == VENDOR_ID && d.product_id() == PRODUCT_ID)
}

/// Check whether both Col01 (Gamepad) and Col03 (Consumer) interfaces are ready.
pub fn is_obox_ready(hid: &hidapi::HidApi) -> bool {
    find_path(hid, 0x0001, 0x0005).is_some() && find_path(hid, 0x000C, 0x0001).is_some()
}

/// Ensure HidHide is configured for the currently connected OBOX controller(s) right before
/// opening them. If new device paths were added and soft-restarted via SetupAPI, waits briefly
/// for the restarted HID collections to reappear.
pub fn ensure_hidhide_before_session() -> Result<ConfigureOutcome, HidHideError> {
    let outcome = hidhide::ensure_configured(true)?;

    if !outcome.newly_hidden.is_empty() && outcome.reenabled_ok == Some(true) {
        // Soft-restart briefly removes & re-enumerates the HID interfaces; wait up to 1.5s
        // for both Col01 and Col03 to come back online.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if let Ok(hid) = hidapi::HidApi::new() {
                if is_obox_ready(&hid) {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    Ok(outcome)
}

struct ControllerState {
    gamepad_buttons: u16,
    consumer_buttons: u16,
    lt: u8,
    rt: u8,
    thumb_lx: i16,
    thumb_ly: i16,
    thumb_rx: i16,
    thumb_ry: i16,
    dirty: bool,
    deadzone_enabled: Arc<AtomicBool>,
}

impl ControllerState {
    fn new(deadzone_enabled: Arc<AtomicBool>) -> Self {
        Self {
            gamepad_buttons: 0,
            consumer_buttons: 0,
            lt: 0,
            rt: 0,
            thumb_lx: 0,
            thumb_ly: 0,
            thumb_rx: 0,
            thumb_ry: 0,
            dirty: true,
            deadzone_enabled,
        }
    }
}

pub fn run_session(
    client: &Client,
    hooks: &SessionHooks,
    deadzone_enabled: Arc<AtomicBool>,
    should_exit: Option<&AtomicBool>,
) -> Result<()> {
    let hid = hidapi::HidApi::new().context("Failed to initialize hidapi")?;

    let mac = get_mac_address(&hid);
    if let Some(mac_ptr) = &hooks.mac_address {
        let mut m = mac_ptr.lock().unwrap();
        *m = mac.clone();
    }

    let gamepad_path = find_path(&hid, 0x0001, 0x0005).ok_or_else(|| {
        anyhow::anyhow!("Controller not connected (Col01 gamepad interface not found)")
    })?;
    let consumer_path = find_path(&hid, 0x000C, 0x0001).ok_or_else(|| {
        anyhow::anyhow!("Controller not connected (Col03 consumer interface not found)")
    })?;

    let gp_cstr = CString::new(gamepad_path.as_bytes()).context("Invalid gamepad path")?;
    let cs_cstr = CString::new(consumer_path.as_bytes()).context("Invalid consumer path")?;

    let gamepad_device = hid
        .open_path(&gp_cstr)
        .context("Failed to open Col01 gamepad device")?;
    gamepad_device.set_blocking_mode(false).ok();

    let output_device_inner = hid
        .open_path(&gp_cstr)
        .context("Failed to open output handle")?;
    let output_device = Arc::new(Mutex::new(output_device_inner));

    if let Some(out_ptr) = &hooks.output_device {
        let mut ptr = out_ptr.lock().unwrap();
        *ptr = Some(output_device.clone());
    }

    let consumer_device = hid
        .open_path(&cs_cstr)
        .context("Failed to open Col03 consumer")?;
    consumer_device.set_blocking_mode(false).ok();

    let mut gamepad = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
    gamepad
        .plugin()
        .context("Failed to plug in virtual Xbox360")?;
    gamepad
        .wait_ready()
        .context("Virtual controller not ready")?;

    let state = Arc::new(Mutex::new(ControllerState::new(deadzone_enabled)));
    let running = Arc::new(AtomicBool::new(true));

    let rumble_state = Arc::new(Mutex::new(RumbleState::default()));
    let rumble_stop = Arc::new(AtomicBool::new(false));

    let rumble_state_cb = rumble_state.clone();
    let rumble_thread = gamepad
        .request_notification()
        .context("Failed to request ViGEmBus notification")?
        .spawn_thread(move |_, notif: XNotification| {
            let mut rs = rumble_state_cb.lock().unwrap();
            rs.large = notif.large_motor;
            rs.small = notif.small_motor;
            rs.active = notif.large_motor > 0 || notif.small_motor > 0;
        });

    let rumble_state_hb = rumble_state.clone();
    let rumble_stop_hb = rumble_stop.clone();
    let output_for_hb = output_device.clone();
    let heartbeat_handle = thread::Builder::new()
        .name("rumble-heartbeat".into())
        .spawn(move || {
            rumble_heartbeat_loop(&output_for_hb, &rumble_state_hb, &rumble_stop_hb);
        })
        .context("Failed to spawn rumble heartbeat thread")?;

    let state_for_consumer = state.clone();
    let running_for_consumer = running.clone();
    let consumer_handle = thread::Builder::new()
        .name("col03-consumer".into())
        .spawn(move || {
            consumer_thread(consumer_device, state_for_consumer, running_for_consumer);
        })
        .context("Failed to spawn Col03 consumer thread")?;

    // Link watchdog: probes the Bluetooth link with no-op LED reports so a
    // controller powered off without a graceful disconnect is detected in
    // ~1s instead of minutes.
    let watchdog_failed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let watchdog_stop = Arc::new(AtomicBool::new(false));
    let watchdog_handle = {
        let failed = watchdog_failed.clone();
        let stop = watchdog_stop.clone();
        let path = gamepad_path.clone();
        thread::Builder::new()
            .name("link-watchdog".into())
            .spawn(move || watchdog_thread(path, failed, stop))
            .context("Failed to spawn link watchdog thread")?
    };

    if let Some(status) = &hooks.connection_status {
        let mut s = status.lock().unwrap();
        *s = ConnectionStatus::Connected;
    }
    if let Some(cb) = &hooks.on_connected {
        cb(&mac);
    }

    let mut buf = [0u8; 64];
    let mut graceful_exit = false;
    let disconnect_reason: String;
    loop {
        if should_exit.is_some_and(|f| f.load(Ordering::SeqCst)) {
            graceful_exit = true;
            disconnect_reason = "Shutdown requested".into();
            break;
        }

        if !running.load(Ordering::SeqCst) {
            disconnect_reason = "Col03 (consumer) read error".into();
            break;
        }

        if let Some(reason) = watchdog_failed.lock().unwrap().clone() {
            disconnect_reason = reason;
            break;
        }

        match gamepad_device.read_timeout(&mut buf, 5) {
            Ok(n) if n >= 16 && buf[0] == REPORT_ID_GAMEPAD => {
                update_gamepad_state(&state, &buf);
            }
            Ok(_) => {}
            Err(e) => {
                disconnect_reason = format!("Col01 read error: {}", e);
                break;
            }
        }

        let report_opt = {
            let mut s = state.lock().unwrap();
            if s.dirty {
                s.dirty = false;
                Some(XGamepad {
                    buttons: (s.gamepad_buttons | s.consumer_buttons).into(),
                    left_trigger: s.lt,
                    right_trigger: s.rt,
                    thumb_lx: s.thumb_lx,
                    thumb_ly: s.thumb_ly,
                    thumb_rx: s.thumb_rx,
                    thumb_ry: s.thumb_ry,
                })
            } else {
                None
            }
        };
        if let Some(r) = report_opt {
            if let Err(e) = gamepad.update(&r) {
                log_e!("[ViGEm] update error: {:?}", e);
            }
        }
    }

    if !graceful_exit {
        if let Some(cb) = &hooks.on_disconnected {
            cb(&disconnect_reason);
        }
    }

    running.store(false, Ordering::SeqCst);
    rumble_stop.store(true, Ordering::SeqCst);
    watchdog_stop.store(true, Ordering::SeqCst);

    let _ = gamepad.update(&XGamepad::default());
    let _ = gamepad.unplug();

    if let Some(out_ptr) = &hooks.output_device {
        let mut ptr = out_ptr.lock().unwrap();
        *ptr = None;
    }
    if let Some(status) = &hooks.connection_status {
        let mut s = status.lock().unwrap();
        *s = ConnectionStatus::Disconnected;
    }

    drop(rumble_thread);
    // Bounded joins: final rumble-stop / watchdog-probe writes can block for
    // seconds on a dead link; teardown (and the reconnect loop) must not wait.
    join_with_timeout(heartbeat_handle, Duration::from_secs(2));
    join_with_timeout(consumer_handle, Duration::from_secs(2));
    join_with_timeout(watchdog_handle, Duration::from_secs(2));

    if graceful_exit {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "Controller disconnected: {}",
            disconnect_reason
        ))
    }
}

fn consumer_thread(
    device: hidapi::HidDevice,
    state: Arc<Mutex<ControllerState>>,
    running: Arc<AtomicBool>,
) {
    let mut prev_usages: HashSet<u16> = HashSet::new();
    let mut buf = [0u8; 64];
    while running.load(Ordering::SeqCst) {
        let result = device.read_timeout(&mut buf, 100);
        match result {
            Ok(n) if n >= 7 && buf[0] == REPORT_ID_CONSUMER => {
                let curr_usages: HashSet<u16> = [
                    u16::from_le_bytes([buf[1], buf[2]]),
                    u16::from_le_bytes([buf[3], buf[4]]),
                    u16::from_le_bytes([buf[5], buf[6]]),
                ]
                .into_iter()
                .filter(|&u| u != 0)
                .collect();

                let pressed = curr_usages.difference(&prev_usages);
                let released = prev_usages.difference(&curr_usages);

                {
                    let mut s = state.lock().unwrap();
                    for u in pressed {
                        if let Some(btn) = consumer_usage_to_xbox(*u) {
                            s.consumer_buttons |= btn;
                            s.dirty = true;
                        }
                    }
                    for u in released {
                        if let Some(btn) = consumer_usage_to_xbox(*u) {
                            s.consumer_buttons &= !btn;
                            s.dirty = true;
                        }
                    }
                }

                prev_usages = curr_usages;
            }
            Ok(_) => {}
            Err(e) => {
                log_e!("[Col03] read error: {}, signaling disconnect", e);
                running.store(false, Ordering::SeqCst);
                break;
            }
        }
    }
}

fn consumer_usage_to_xbox(usage: u16) -> Option<u16> {
    match usage {
        USAGE_BACK => Some(XBUTTON_BACK),
        USAGE_MENU => Some(XBUTTON_START),
        USAGE_HOME => Some(XBUTTON_GUIDE),
        _ => None,
    }
}

/// Apply 2D radial (vector) deadzone with rescaling.
/// x, y are centered stick values (Y already inverted for XInput).
/// deadzone=0 disables the deadzone (pass-through with clamping).
pub fn radial_deadzone(x: i32, y: i32, deadzone: i32) -> (i16, i16) {
    if deadzone <= 0 {
        return (
            x.clamp(-32768, 32767) as i16,
            y.clamp(-32768, 32767) as i16,
        );
    }

    let magnitude = ((x as f64).powi(2) + (y as f64).powi(2)).sqrt();
    if magnitude < deadzone as f64 {
        return (0, 0);
    }

    let outer = (STICK_CENTER - deadzone) as f64;
    let scale = if outer > 0.0 {
        ((magnitude - deadzone as f64) / outer).min(1.0)
    } else {
        0.0
    };
    let nx = x as f64 / magnitude * scale * 32767.0;
    let ny = y as f64 / magnitude * scale * 32767.0;

    let nx_i = (nx.abs() + 0.5) as i32;
    let ny_i = (ny.abs() + 0.5) as i32;
    (
        (if nx >= 0.0 { nx_i } else { -nx_i }).clamp(-32768, 32767) as i16,
        (if ny >= 0.0 { ny_i } else { -ny_i }).clamp(-32768, 32767) as i16,
    )
}

fn apply_trigger(val: u16) -> u8 {
    if val < TRIGGER_THRESHOLD {
        0
    } else {
        (val >> 8).min(255) as u8
    }
}

fn update_gamepad_state(state: &Arc<Mutex<ControllerState>>, buf: &[u8]) {
    let mut s = state.lock().unwrap();

    let buttons = u16::from_le_bytes([buf[1], buf[2]]);
    let hat = buf[3] & 0x0F;
    let dpad = match hat {
        0 => XBUTTON_UP,
        1 => XBUTTON_UP | XBUTTON_RIGHT,
        2 => XBUTTON_RIGHT,
        3 => XBUTTON_RIGHT | XBUTTON_DOWN,
        4 => XBUTTON_DOWN,
        5 => XBUTTON_DOWN | XBUTTON_LEFT,
        6 => XBUTTON_LEFT,
        7 => XBUTTON_LEFT | XBUTTON_UP,
        _ => 0,
    };

    let mut btns = dpad;

    if (buttons & (1 << 0)) != 0 { btns |= XBUTTON_A; }
    if (buttons & (1 << 1)) != 0 { btns |= XBUTTON_B; }
    if (buttons & (1 << 3)) != 0 { btns |= XBUTTON_X; }
    if (buttons & (1 << 4)) != 0 { btns |= XBUTTON_Y; }
    if (buttons & (1 << 6)) != 0 { btns |= XBUTTON_LB; }
    if (buttons & (1 << 7)) != 0 { btns |= XBUTTON_RB; }
    if (buttons & (1 << 13)) != 0 { btns |= XBUTTON_L3; }
    if (buttons & (1 << 14)) != 0 { btns |= XBUTTON_R3; }

    let lx_raw = u16::from_le_bytes([buf[4], buf[5]]) as i32;
    let ly_raw = u16::from_le_bytes([buf[6], buf[7]]) as i32;
    let rx_raw = u16::from_le_bytes([buf[8], buf[9]]) as i32;
    let ry_raw = u16::from_le_bytes([buf[10], buf[11]]) as i32;

    let lx = lx_raw - STICK_CENTER;
    let ly = -(ly_raw - STICK_CENTER);
    let rx = rx_raw - STICK_CENTER;
    let ry = -(ry_raw - STICK_CENTER);

    let deadzone = if s.deadzone_enabled.load(Ordering::Relaxed) {
        STICK_DEADZONE
    } else {
        0
    };
    let (new_lx, new_ly) = radial_deadzone(lx, ly, deadzone);
    let (new_rx, new_ry) = radial_deadzone(rx, ry, deadzone);

    let (final_lx, final_ly) =
        if ((new_lx as i32) - (s.thumb_lx as i32)).abs() <= JITTER_TOLERANCE
            && ((new_ly as i32) - (s.thumb_ly as i32)).abs() <= JITTER_TOLERANCE
        {
            (s.thumb_lx, s.thumb_ly)
        } else {
            (new_lx, new_ly)
        };
    let (final_rx, final_ry) =
        if ((new_rx as i32) - (s.thumb_rx as i32)).abs() <= JITTER_TOLERANCE
            && ((new_ry as i32) - (s.thumb_ry as i32)).abs() <= JITTER_TOLERANCE
        {
            (s.thumb_rx, s.thumb_ry)
        } else {
            (new_rx, new_ry)
        };

    let lt = apply_trigger(u16::from_le_bytes([buf[12], buf[13]]));
    let rt = apply_trigger(u16::from_le_bytes([buf[14], buf[15]]));

    if s.gamepad_buttons != btns
        || s.lt != lt
        || s.rt != rt
        || s.thumb_lx != final_lx
        || s.thumb_ly != final_ly
        || s.thumb_rx != final_rx
        || s.thumb_ry != final_ry
    {
        s.gamepad_buttons = btns;
        s.lt = lt;
        s.rt = rt;
        s.thumb_lx = final_lx;
        s.thumb_ly = final_ly;
        s.thumb_rx = final_rx;
        s.thumb_ry = final_ry;
        s.dirty = true;
    }
}

#[derive(Default)]
struct RumbleState {
    large: u8,
    small: u8,
    active: bool,
}

fn rumble_heartbeat_loop(
    output: &Arc<Mutex<hidapi::HidDevice>>,
    state: &Arc<Mutex<RumbleState>>,
    stop: &AtomicBool,
) {
    let mut last_was_active = false;

    while !stop.load(Ordering::SeqCst) {
        let (large, small, active) = {
            let rs = state.lock().unwrap();
            (rs.large, rs.small, rs.active)
        };

        if active {
            let mut cmd = [0u8; 13];
            cmd[0] = REPORT_ID_OUTPUT;
            cmd[1] = 0x02;
            let mut enable: u8 = 0;
            if large > 0 { enable |= 0x01; }
            if small > 0 { enable |= 0x04; }
            cmd[2] = enable;
            cmd[3] = large;
            cmd[4] = 0;
            cmd[5] = small;
            cmd[6] = 0;
            if let Ok(dev) = output.lock() {
                let _ = dev.write(&cmd);
            }
            last_was_active = true;
            thread::sleep(Duration::from_millis(30));
        } else {
            if last_was_active {
                let mut cmd = [0u8; 13];
                cmd[0] = REPORT_ID_OUTPUT;
                cmd[1] = 0x02;
                cmd[2] = 0x0A;
                if let Ok(dev) = output.lock() {
                    let _ = dev.write(&cmd);
                }
                last_was_active = false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    let mut cmd = [0u8; 13];
    cmd[0] = REPORT_ID_OUTPUT;
    cmd[1] = 0x02;
    cmd[2] = 0x0A;
    if let Ok(dev) = output.lock() {
        let _ = dev.write(&cmd);
    }
}

fn watchdog_thread(path: String, failed: Arc<Mutex<Option<String>>>, stop: Arc<AtomicBool>) {
    let cstr = match CString::new(path.as_bytes()) {
        Ok(c) => c,
        Err(_) => return,
    };
    let hid = match hidapi::HidApi::new() {
        Ok(h) => h,
        Err(_) => return,
    };
    let dev = match hid.open_path(&cstr) {
        Ok(d) => d,
        Err(_) => return,
    };

    let mut probe = [0u8; 13];
    probe[0] = REPORT_ID_OUTPUT;
    probe[1] = 0x01; // LED command, all zones 0x00 = no-op

    loop {
        for _ in 0..(LINK_PROBE_INTERVAL_MS / 10) {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if let Err(e) = dev.write(&probe) {
            let mut f = failed.lock().unwrap();
            *f = Some(format!("Link watchdog: write error: {}", e));
            return;
        }
    }
}

fn join_with_timeout(handle: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn find_path(hid: &hidapi::HidApi, usage_page: u16, usage: u16) -> Option<String> {
    for device in hid.device_list() {
        if device.vendor_id() == VENDOR_ID && device.product_id() == PRODUCT_ID {
            let up = device.usage_page();
            let us = device.usage();
            if up == usage_page && us == usage {
                let path = device.path();
                return Some(path.to_string_lossy().to_string());
            }
        }
    }
    None
}

pub fn get_mac_address(hid: &hidapi::HidApi) -> String {
    for device in hid.device_list() {
        if device.vendor_id() == VENDOR_ID && device.product_id() == PRODUCT_ID {
            if let Some(serial) = device.serial_number() {
                if serial.len() >= 12 {
                    let mac_chars: Vec<char> = serial.chars().collect();
                    let mut mac = String::new();
                    for i in 0..6 {
                        if i > 0 {
                            mac.push(':');
                        }
                        mac.push(mac_chars[i * 2]);
                        mac.push(mac_chars[i * 2 + 1]);
                    }
                    return mac.to_uppercase();
                }
            }
        }
    }
    String::new()
}

pub fn debug_keys() -> Result<()> {
    let hid = hidapi::HidApi::new().context("Failed to initialize hidapi")?;

    let gamepad_path =
        find_path(&hid, 0x0001, 0x0005).context("Gamepad interface (Col01) not found")?;
    let consumer_path =
        find_path(&hid, 0x000C, 0x0001).context("Consumer interface (Col03) not found")?;

    let gp_cstr = CString::new(gamepad_path.as_bytes()).unwrap();
    let cs_cstr = CString::new(consumer_path.as_bytes()).unwrap();

    let gamepad_device = hid.open_path(&gp_cstr).context("Failed to open Col01")?;
    gamepad_device.set_blocking_mode(false).ok();

    let consumer_device = hid.open_path(&cs_cstr).context("Failed to open Col03")?;
    consumer_device.set_blocking_mode(false).ok();

    let mut prev_gamepad_btns: u16 = 0;
    let mut prev_consumer_usages: HashSet<u16> = HashSet::new();

    println!("Debug mode: Press any button on controller...");
    println!("Press Ctrl+C to exit.\n");

    loop {
        let mut buf = [0u8; 64];

        let n = gamepad_device.read_timeout(&mut buf, 5).unwrap_or(0);
        if n >= 16 && buf[0] == REPORT_ID_GAMEPAD {
            let buttons = u16::from_le_bytes([buf[1], buf[2]]);
            let hat = buf[3] & 0x0F;
            let dpad_str = match hat {
                0 => "UP",
                1 => "UP+RIGHT",
                2 => "RIGHT",
                3 => "RIGHT+DOWN",
                4 => "DOWN",
                5 => "DOWN+LEFT",
                6 => "LEFT",
                7 => "LEFT+UP",
                _ => "?",
            };

            let mut btns: u16 = 0;
            if (buttons & (1 << 0)) != 0 { btns |= XBUTTON_A; }
            if (buttons & (1 << 1)) != 0 { btns |= XBUTTON_B; }
            if (buttons & (1 << 3)) != 0 { btns |= XBUTTON_X; }
            if (buttons & (1 << 4)) != 0 { btns |= XBUTTON_Y; }
            if (buttons & (1 << 6)) != 0 { btns |= XBUTTON_LB; }
            if (buttons & (1 << 7)) != 0 { btns |= XBUTTON_RB; }
            if (buttons & (1 << 13)) != 0 { btns |= XBUTTON_L3; }
            if (buttons & (1 << 14)) != 0 { btns |= XBUTTON_R3; }

            let lx = i32::from_le_bytes([buf[4], buf[5], 0, 0]);
            let ly = i32::from_le_bytes([buf[6], buf[7], 0, 0]);
            let rx = i32::from_le_bytes([buf[8], buf[9], 0, 0]);
            let ry = i32::from_le_bytes([buf[10], buf[11], 0, 0]);
            let lt = u16::from_le_bytes([buf[12], buf[13]]);
            let rt = u16::from_le_bytes([buf[14], buf[15]]);

            if btns != prev_gamepad_btns || hat != 8 {
                prev_gamepad_btns = btns;

                let btn_names: Vec<&str> = vec![
                    ("A", XBUTTON_A),
                    ("B", XBUTTON_B),
                    ("X", XBUTTON_X),
                    ("Y", XBUTTON_Y),
                    ("LB", XBUTTON_LB),
                    ("RB", XBUTTON_RB),
                    ("L3", XBUTTON_L3),
                    ("R3", XBUTTON_R3),
                ]
                .into_iter()
                .filter(|(_, bit)| (btns & bit) != 0)
                .map(|(name, _)| name)
                .collect();

                let btn_str = if btn_names.is_empty() {
                    "none".to_string()
                } else {
                    btn_names.join(" ")
                };

                println!(
                    "[Col01] btns=0x{:04X} ({}), hat={} ({}), LX={} LY={} RX={} RY={} LT={} RT={}",
                    btns, btn_str, hat, dpad_str, lx, ly, rx, ry, lt, rt
                );
            }
        }

        let n = consumer_device.read_timeout(&mut buf, 5).unwrap_or(0);
        if n >= 7 && buf[0] == REPORT_ID_CONSUMER {
            let curr_usages: HashSet<u16> = [
                u16::from_le_bytes([buf[1], buf[2]]),
                u16::from_le_bytes([buf[3], buf[4]]),
                u16::from_le_bytes([buf[5], buf[6]]),
            ]
            .into_iter()
            .filter(|&u| u != 0)
            .collect();

            if curr_usages != prev_consumer_usages {
                prev_consumer_usages = curr_usages.clone();

                let usage_names: Vec<String> = curr_usages
                    .into_iter()
                    .map(|u| match u {
                        USAGE_BACK => "0x0224(BACK)".to_string(),
                        USAGE_MENU => "0x0040(MENU/START)".to_string(),
                        USAGE_HOME => "0x0223(HOME/GUIDE)".to_string(),
                        _ => format!("0x{:04X}(unknown)", u),
                    })
                    .collect();

                let usage_str = if usage_names.is_empty() {
                    "none".to_string()
                } else {
                    usage_names.join(", ")
                };

                println!("[Col03] usages: {}", usage_str);
            }
        }
    }
}

pub fn debug_output() -> Result<()> {
    let hid = hidapi::HidApi::new().context("Failed to initialize hidapi")?;

    let gamepad_path =
        find_path(&hid, 0x0001, 0x0005).context("Gamepad interface (Col01) not found")?;

    let gp_cstr = CString::new(gamepad_path.as_bytes()).unwrap();
    let device = hid.open_path(&gp_cstr).context("Failed to open Col01")?;

    println!("Debug mode: Output command tester");
    println!("Press Ctrl+C to exit.\n");

    loop {
        println!("--- Vibration (Rumble, cmd=0x02) ---");
        println!("  1  Left motor (large) pulse, full intensity");
        println!("  2  Right motor (small) pulse, full intensity");
        println!("  3  Both motors pulse, full intensity");
        println!("  4  Stop all motors");
        println!("  5  Left motor timed 1s");
        println!("  6  Right motor timed 1s");
        println!("  7  Both motors timed 1s");
        println!("--- LED (cmd=0x01) ---");
        println!("  r  Red LED on");
        println!("  g  Green LED on");
        println!("  b  Blue LED on");
        println!("  w  White (R+G+B)");
        println!("  h  HOME LED on");
        println!("  c  Consumer area LED on");
        println!("  o  All LED off");
        print!("Select command: ");
        let _ = io::stdout().flush();

        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            break;
        }

        let cmd_char = input.trim().chars().next().unwrap_or('\0');

        let cmd = match cmd_char {
            '1' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x01; c[3] = 0xFF; c[4] = 0x00;
                Some(c)
            }
            '2' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x04; c[5] = 0xFF; c[6] = 0x00;
                Some(c)
            }
            '3' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x05; c[3] = 0xFF; c[4] = 0x00; c[5] = 0xFF; c[6] = 0x00;
                Some(c)
            }
            '4' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x0A;
                Some(c)
            }
            '5' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x01; c[3] = 0xFF; c[4] = 0x04;
                Some(c)
            }
            '6' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x04; c[5] = 0xFF; c[6] = 0x04;
                Some(c)
            }
            '7' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x02; c[2] = 0x05; c[3] = 0xFF; c[4] = 0x04; c[5] = 0xFF; c[6] = 0x04;
                Some(c)
            }
            'r' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01; c[2] = 0x01; c[3] = 0xFF;
                Some(c)
            }
            'g' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01; c[4] = 0x01; c[5] = 0xFF;
                Some(c)
            }
            'b' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01; c[6] = 0x01; c[7] = 0xFF;
                Some(c)
            }
            'w' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01;
                c[2] = 0x01; c[3] = 0xFF; c[4] = 0x01; c[5] = 0xFF; c[6] = 0x01; c[7] = 0xFF;
                Some(c)
            }
            'h' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01; c[8] = 0x01; c[9] = 0xFF;
                Some(c)
            }
            'c' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01; c[10] = 0x01; c[11] = 0xFF;
                Some(c)
            }
            'o' => {
                let mut c = [0u8; 13];
                c[0] = REPORT_ID_OUTPUT; c[1] = 0x01;
                c[2] = 0x02; c[3] = 0x00; c[4] = 0x02; c[5] = 0x00; c[6] = 0x02; c[7] = 0x00;
                c[8] = 0x02; c[9] = 0x00; c[10] = 0x02; c[11] = 0x00;
                Some(c)
            }
            _ => {
                println!("Unknown command");
                None
            }
        };

        if let Some(c) = cmd {
            print!("Sending: ");
            for (i, &b) in c.iter().enumerate() {
                if i > 0 {
                    print!(" ");
                }
                print!("{:02X}", b);
            }
            println!();

            let _ = device.write(&c);
        }

        println!();
    }

    Ok(())
}
