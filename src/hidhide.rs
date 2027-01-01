//! Direct Win32 IOCTL integration with the HidHide kernel filter driver (`\\.\HidHide`).
//!
//! Replaces spawning `HidHideCLI.exe`:
//! - No Administrator privileges required to talk to `\\.\HidHide`
//! - Zero child processes, zero console flashes, ~1 ms round-trip
//! - Opens `\\.\HidHide`, executes IOCTLs, and closes the handle immediately (RAII)
//!   so we never lock out `HidHideClient.exe` or `mi-vigem.exe`
//! - Enumerates present OBOX HID device instance paths directly via CfgMgr32 (`CM_Get_Device_ID_ListW`)
//! - Hides Col01/Col02/Col03 (Gamepad/Mouse/Consumer) while leaving Col04 (Keyboard) untouched
//! - Attempts a SetupAPI `DIF_PROPERTYCHANGE` soft-restart on newly hidden devices (gracefully
//!   falls back when non-elevated)
//!
//! Conservative changes principle:
//! - Check before mutating whitelist / blacklist / active state (idempotent)
//! - On enable, turn global cloak ON only if currently OFF
//! - Never flip the global `inverse` switch automatically; warn loudly if `inverse` is ON
//! - On disable, only remove OBOX device entries from the blacklist; never touch global cloak

use std::fmt;
use std::path::Path;
use std::thread;
use std::time::Duration;

/// HidHide control device path.
#[cfg(windows)]
const HIDHIDE_DEVICE_PATH: &str = r"\\.\HidHide";

/// GUID_DEVCLASS_HIDCLASS string for `CM_Get_Device_ID_ListW`.
#[cfg(windows)]
const HIDCLASS_GUID_STR: &str = "{745A17A0-74D3-11D0-B6FE-00A0C90F57DA}";

/// GUID_DEVINTERFACE_HID (`{4D1E55B2-F16F-11CF-88CB-001111000030}`).
#[cfg(windows)]
pub const GUID_DEVINTERFACE_HID: windows::core::GUID =
    windows::core::GUID::from_u128(0x4D1E55B2_F16F_11CF_88CB_001111000030);

/// HidHide IOCTL device type (custom range 32768..65535).
#[cfg(windows)]
const IO_CONTROL_DEVICE_TYPE: u32 = 32769;
#[cfg(windows)]
const METHOD_BUFFERED: u32 = 0;
#[cfg(windows)]
const FILE_READ_DATA: u32 = 1;

#[cfg(windows)]
const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

#[cfg(windows)]
const IOCTL_GET_WHITELIST: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2048, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_SET_WHITELIST: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2049, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_GET_BLACKLIST: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2050, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_SET_BLACKLIST: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2051, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_GET_ACTIVE: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2052, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_SET_ACTIVE: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2053, METHOD_BUFFERED, FILE_READ_DATA);
#[cfg(windows)]
const IOCTL_GET_WLINVERSE: u32 = ctl_code(IO_CONTROL_DEVICE_TYPE, 2054, METHOD_BUFFERED, FILE_READ_DATA);

/// Retries when opening `\\.\HidHide` encounters `ERROR_ACCESS_DENIED` (exclusive handle lock).
#[cfg(windows)]
const OPEN_RETRY_DELAYS_MS: [u64; 4] = [40, 80, 150, 250];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidHideError {
    /// HidHide kernel driver is not installed (`ERROR_FILE_NOT_FOUND`).
    NotInstalled,
    /// `\\.\HidHide` is currently held exclusively by another process (e.g., `mi-vigem.exe`
    /// or `HidHideClient.exe`) or access was denied (`ERROR_ACCESS_DENIED`).
    BusyOrAccessDenied,
    /// Any other Win32 / platform error.
    Other(String),
}

impl fmt::Display for HidHideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HidHideError::NotInstalled => {
                write!(f, "HidHide driver not installed (\\\\.\\HidHide not found)")
            }
            HidHideError::BusyOrAccessDenied => write!(
                f,
                "HidHide control device is busy/access denied (close HidHide Client or mi-vigem if running)"
            ),
            HidHideError::Other(msg) => write!(f, "HidHide error: {}", msg),
        }
    }
}

impl std::error::Error for HidHideError {}

/// Outcome of configuring HidHide (`ensure_configured`).
#[derive(Debug, Clone)]
pub struct ConfigureOutcome {
    /// Current executable's NT device path (`\Device\HarddiskVolumeX\...`).
    pub app_nt_path: String,
    /// Whether this app was newly added to the whitelist (or removed in inverse mode).
    pub app_updated: bool,
    /// Whether global cloak was turned ON by this call (false if it was already ON).
    pub cloak_turned_on: bool,
    /// Whether HidHide's Inverse Application Cloak mode is ON (unsafe for normal hiding).
    pub inverse_mode: bool,
    /// All currently present OBOX HID device instance paths (Col01/Col02/Col03).
    pub present_devices: Vec<String>,
    /// Subset of `present_devices` that were newly added to HidHide's blacklist by this call.
    pub newly_hidden: Vec<String>,
    /// Number of `present_devices` that were already in the blacklist.
    pub already_hidden: usize,
    /// For `newly_hidden` devices, whether soft-restart (`DIF_PROPERTYCHANGE`) succeeded for all.
    /// `None` if `newly_hidden` is empty.
    pub reenabled_ok: Option<bool>,
}

/// Snapshot of HidHide configuration for status inspection.
#[derive(Debug, Clone)]
pub struct HidHideStatus {
    pub active: bool,
    pub inverse: bool,
    pub app_nt_path: String,
    pub app_in_list: bool,
    pub total_apps: usize,
    pub present_obox_devices: Vec<(String, bool)>,
    pub stale_hidden_obox_devices: Vec<String>,
}

/// Outcome of unhiding OBOX devices (`disable`).
#[derive(Debug, Clone)]
pub struct DisableOutcome {
    pub removed_devices: Vec<String>,
}

/// Determine whether a Windows PnP `deviceInstancePath` belongs to an OBOX controller's
/// non-keyboard HID collection (Col01 Gamepad, Col02 Mouse, Col03 Consumer).
///
/// Col04 (Keyboard, PrintScreen) is intentionally excluded to match HidHide GUI behavior
/// and avoid interfering with Windows keyboard handling (PrintScreen is handled via registry).
pub fn is_obox_hid_instance(instance_path: &str) -> bool {
    let lower = instance_path.to_ascii_lowercase();
    if !lower.starts_with(r"hid\") {
        return false;
    }

    let has_vid = lower.contains("vid&00020a5c")
        || lower.contains("vid&0a5c")
        || lower.contains("vid_0a5c");
    let has_pid = lower.contains("pid&4502") || lower.contains("pid_4502");

    if !(has_vid && has_pid) {
        return false;
    }

    // Never hide the Col04 keyboard collection.
    if lower.contains("&col04\\") {
        return false;
    }

    // Match Col01/Col02/Col03, or a single-collection path without &ColXX.
    lower.contains("&col01\\")
        || lower.contains("&col02\\")
        || lower.contains("&col03\\")
        || !lower.contains("&col")
}

/// Decode a UTF-16 `MULTI_SZ` buffer into non-empty strings.
pub fn decode_multi_sz(words: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &w) in words.iter().enumerate() {
        if w == 0 {
            if i > start {
                out.push(String::from_utf16_lossy(&words[start..i]));
            }
            start = i + 1;
        }
    }
    if start < words.len() {
        let tail = String::from_utf16_lossy(&words[start..]);
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    out
}

/// Encode strings into a UTF-16 `MULTI_SZ` buffer (NUL-separated, double-NUL terminated).
pub fn encode_multi_sz(items: &[String]) -> Vec<u16> {
    let mut buf = Vec::new();
    for item in items {
        if item.is_empty() {
            continue;
        }
        buf.extend(item.encode_utf16());
        buf.push(0);
    }
    if buf.is_empty() {
        buf.push(0);
    }
    buf.push(0);
    buf
}

fn contains_ci(list: &[String], target: &str) -> bool {
    list.iter().any(|s| s.eq_ignore_ascii_case(target))
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, SetupDiCallClassInstaller,
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
        SetupDiSetClassInstallParamsW, CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT,
        CR_SUCCESS, DICS_DISABLE, DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE,
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA,
        SP_PROPCHANGE_PARAMS,
    };
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, QueryDosDeviceW,
        FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    /// RAII wrapper around `\\.\HidHide` so the exclusive handle is always closed promptly.
    pub struct HidHideHandle(HANDLE);

    impl Drop for HidHideHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    impl HidHideHandle {
        /// Open `\\.\HidHide` with brief backoff retries if another tool momentarily holds it.
        pub fn open() -> Result<Self, HidHideError> {
            let path_w = to_wide_nul(HIDHIDE_DEVICE_PATH);

            for attempt in 0..=OPEN_RETRY_DELAYS_MS.len() {
                let res = unsafe {
                    CreateFileW(
                        PCWSTR(path_w.as_ptr()),
                        FILE_GENERIC_READ.0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                };

                match res {
                    Ok(handle) => return Ok(Self(handle)),
                    Err(e) => {
                        let code = unsafe { GetLastError() };
                        if code == ERROR_FILE_NOT_FOUND {
                            return Err(HidHideError::NotInstalled);
                        }
                        if code == ERROR_ACCESS_DENIED {
                            if attempt < OPEN_RETRY_DELAYS_MS.len() {
                                thread::sleep(Duration::from_millis(OPEN_RETRY_DELAYS_MS[attempt]));
                                continue;
                            }
                            return Err(HidHideError::BusyOrAccessDenied);
                        }
                        return Err(HidHideError::Other(format!(
                            "CreateFileW(\\\\.\\HidHide) failed: {} (Win32 error {})",
                            e, code.0
                        )));
                    }
                }
            }

            Err(HidHideError::BusyOrAccessDenied)
        }

        pub fn get_active(&self) -> Result<bool, HidHideError> {
            self.get_bool_ioctl(IOCTL_GET_ACTIVE, "IOCTL_GET_ACTIVE")
        }

        pub fn set_active(&self, active: bool) -> Result<(), HidHideError> {
            self.set_bool_ioctl(IOCTL_SET_ACTIVE, active, "IOCTL_SET_ACTIVE")
        }

        pub fn get_inverse(&self) -> Result<bool, HidHideError> {
            self.get_bool_ioctl(IOCTL_GET_WLINVERSE, "IOCTL_GET_WLINVERSE")
        }

        pub fn get_whitelist(&self) -> Result<Vec<String>, HidHideError> {
            self.get_multi_sz_ioctl(IOCTL_GET_WHITELIST, "IOCTL_GET_WHITELIST")
        }

        pub fn set_whitelist(&self, items: &[String]) -> Result<(), HidHideError> {
            self.set_multi_sz_ioctl(IOCTL_SET_WHITELIST, items, "IOCTL_SET_WHITELIST")
        }

        pub fn get_blacklist(&self) -> Result<Vec<String>, HidHideError> {
            self.get_multi_sz_ioctl(IOCTL_GET_BLACKLIST, "IOCTL_GET_BLACKLIST")
        }

        pub fn set_blacklist(&self, items: &[String]) -> Result<(), HidHideError> {
            self.set_multi_sz_ioctl(IOCTL_SET_BLACKLIST, items, "IOCTL_SET_BLACKLIST")
        }

        fn get_bool_ioctl(&self, ioctl: u32, name: &str) -> Result<bool, HidHideError> {
            let mut val: u8 = 0;
            let mut returned: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.0,
                    ioctl,
                    None,
                    0,
                    Some(&mut val as *mut u8 as *mut c_void),
                    size_of::<u8>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| HidHideError::Other(format!("{} failed: {}", name, e)))?;
            Ok(val != 0)
        }

        fn set_bool_ioctl(&self, ioctl: u32, value: bool, name: &str) -> Result<(), HidHideError> {
            let val: u8 = if value { 1 } else { 0 };
            let mut returned: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.0,
                    ioctl,
                    Some(&val as *const u8 as *const c_void),
                    size_of::<u8>() as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| HidHideError::Other(format!("{} failed: {}", name, e)))?;
            Ok(())
        }

        fn get_multi_sz_ioctl(&self, ioctl: u32, name: &str) -> Result<Vec<String>, HidHideError> {
            let mut bytes_needed: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.0,
                    ioctl,
                    None,
                    0,
                    None,
                    0,
                    Some(&mut bytes_needed),
                    None,
                )
            }
            .map_err(|e| HidHideError::Other(format!("{} (size) failed: {}", name, e)))?;

            if bytes_needed == 0 {
                return Ok(Vec::new());
            }

            let word_len = (bytes_needed as usize).div_ceil(size_of::<u16>());
            let mut buf = vec![0u16; word_len];
            let mut bytes_returned: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.0,
                    ioctl,
                    None,
                    0,
                    Some(buf.as_mut_ptr() as *mut c_void),
                    (word_len * size_of::<u16>()) as u32,
                    Some(&mut bytes_returned),
                    None,
                )
            }
            .map_err(|e| HidHideError::Other(format!("{} (read) failed: {}", name, e)))?;

            let valid_words = (bytes_returned as usize) / size_of::<u16>();
            Ok(decode_multi_sz(&buf[..valid_words]))
        }

        fn set_multi_sz_ioctl(
            &self,
            ioctl: u32,
            items: &[String],
            name: &str,
        ) -> Result<(), HidHideError> {
            let buf = encode_multi_sz(items);
            let mut returned: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.0,
                    ioctl,
                    Some(buf.as_ptr() as *const c_void),
                    (buf.len() * size_of::<u16>()) as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| HidHideError::Other(format!("{} failed: {}", name, e)))?;
            Ok(())
        }
    }

    /// Convert a DOS file path (`F:\foo\bar.exe`) to an NT device path
    /// (`\Device\HarddiskVolume8\foo\bar.exe`), matching HidHide's whitelist format.
    pub fn dos_path_to_nt_path(path: &Path) -> Result<String, HidHideError> {
        let raw = path.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let clean_w = to_wide_nul(clean);

        let mut mount_point = vec![0u16; 1024];
        unsafe { GetVolumePathNameW(PCWSTR(clean_w.as_ptr()), &mut mount_point) }.map_err(|e| {
            HidHideError::Other(format!("GetVolumePathNameW({}) failed: {}", clean, e))
        })?;
        let mount_len = mount_point
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(mount_point.len());
        let mount_str = String::from_utf16_lossy(&mount_point[..mount_len]);

        let mut volume_guid = vec![0u16; 1024];
        unsafe {
            GetVolumeNameForVolumeMountPointW(PCWSTR(mount_point.as_ptr()), &mut volume_guid)
        }
        .map_err(|e| {
            HidHideError::Other(format!(
                "GetVolumeNameForVolumeMountPointW({}) failed: {}",
                mount_str, e
            ))
        })?;
        let vol_len = volume_guid
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(volume_guid.len());
        let vol_str = String::from_utf16_lossy(&volume_guid[..vol_len]);

        // Strip leading `\\?\` and trailing `\` to obtain `Volume{...}` for QueryDosDeviceW.
        let stripped = vol_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&vol_str)
            .trim_end_matches('\\');
        let stripped_w = to_wide_nul(stripped);

        let mut dos_dev = vec![0u16; 1024];
        let written = unsafe { QueryDosDeviceW(PCWSTR(stripped_w.as_ptr()), Some(&mut dos_dev)) };
        if written == 0 {
            let err = unsafe { GetLastError() };
            return Err(HidHideError::Other(format!(
                "QueryDosDeviceW({}) failed (Win32 error {})",
                stripped, err.0
            )));
        }
        let dev_len = dos_dev
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(dos_dev.len());
        let nt_device = String::from_utf16_lossy(&dos_dev[..dev_len]);

        let rel = clean
            .get(mount_str.len()..)
            .unwrap_or("")
            .trim_start_matches('\\');

        Ok(format!(r"{}\{}", nt_device, rel))
    }

    /// Enumerate all currently present OBOX HID device instance paths (Col01/Col02/Col03)
    /// via CfgMgr32 (`CM_Get_Device_ID_ListW`).
    pub fn enumerate_present_obox_instances() -> Result<Vec<String>, HidHideError> {
        let filter_w = to_wide_nul(HIDCLASS_GUID_STR);
        let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;

        let mut list_len: u32 = 0;
        let cr = unsafe { CM_Get_Device_ID_List_SizeW(&mut list_len, PCWSTR(filter_w.as_ptr()), flags) };
        if cr != CR_SUCCESS {
            return Err(HidHideError::Other(format!(
                "CM_Get_Device_ID_List_SizeW failed (CR={})",
                cr.0
            )));
        }
        if list_len == 0 {
            return Ok(Vec::new());
        }

        let mut buf = vec![0u16; list_len as usize];
        let cr = unsafe {
            CM_Get_Device_ID_ListW(PCWSTR(filter_w.as_ptr()), &mut buf, flags)
        };
        if cr != CR_SUCCESS {
            return Err(HidHideError::Other(format!(
                "CM_Get_Device_ID_ListW failed (CR={})",
                cr.0
            )));
        }

        let mut matches: Vec<String> = decode_multi_sz(&buf)
            .into_iter()
            .filter(|id| is_obox_hid_instance(id))
            .collect();
        matches.sort_by_key(|s| s.to_ascii_lowercase());
        Ok(matches)
    }

    /// Attempt to soft-restart (disable -> enable) a single HID device node via SetupAPI
    /// `DIF_PROPERTYCHANGE` so a newly added HidHide rule takes effect immediately even for
    /// already-running applications.
    ///
    /// Note: Windows requires Administrator privileges for `DIF_PROPERTYCHANGE`. When running
    /// non-elevated this returns `false` cleanly without error dialogs.
    pub fn try_reenable_device(instance_path: &str) -> bool {
        let inst_w = to_wide_nul(instance_path);
        let dev_info = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVINTERFACE_HID),
                PCWSTR(inst_w.as_ptr()),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        let Ok(dev_info) = dev_info else {
            return false;
        };

        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };

        let ok = unsafe {
            if SetupDiEnumDeviceInfo(dev_info, 0, &mut dev_data).is_err() {
                false
            } else {
                let mut params = SP_PROPCHANGE_PARAMS {
                    ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                        cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                        InstallFunction: DIF_PROPERTYCHANGE,
                    },
                    StateChange: DICS_DISABLE,
                    Scope: DICS_FLAG_GLOBAL,
                    HwProfile: 0,
                };

                let disabled = SetupDiSetClassInstallParamsW(
                    dev_info,
                    Some(&dev_data),
                    Some(&params.ClassInstallHeader),
                    size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                )
                .is_ok()
                    && SetupDiCallClassInstaller(
                        DIF_PROPERTYCHANGE,
                        dev_info,
                        Some(&mut dev_data),
                    )
                    .is_ok();

                if disabled {
                    params.StateChange = DICS_ENABLE;
                    SetupDiSetClassInstallParamsW(
                        dev_info,
                        Some(&dev_data),
                        Some(&params.ClassInstallHeader),
                        size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                    )
                    .is_ok()
                        && SetupDiCallClassInstaller(
                            DIF_PROPERTYCHANGE,
                            dev_info,
                            Some(&mut dev_data),
                        )
                        .is_ok()
                } else {
                    false
                }
            }
        };

        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(dev_info);
        }
        ok
    }
}

/// Ensure HidHide is configured for the current executable and all currently present OBOX
/// HID collections (Col01/Col02/Col03).
///
/// - Idempotent: only writes whitelist/blacklist/active when changes are needed.
/// - Safe to call both at startup and dynamically whenever a controller arrives.
/// - Panic-free (performs no stdout/stderr writes).
/// - If `attempt_reenable` is true and new device paths were added to the blacklist, tries a
///   SetupAPI soft-restart on those newly hidden devices.
#[cfg(windows)]
pub fn ensure_configured(attempt_reenable: bool) -> Result<ConfigureOutcome, HidHideError> {
    let exe = std::env::current_exe()
        .map_err(|e| HidHideError::Other(format!("Failed to get current_exe: {}", e)))?;
    let app_nt_path = win::dos_path_to_nt_path(&exe)?;
    let present_devices = win::enumerate_present_obox_instances()?;

    let (app_updated, cloak_turned_on, inverse_mode, newly_hidden, already_hidden) = {
        let hh = win::HidHideHandle::open()?;

        let inverse = hh.get_inverse()?;
        let mut whitelist = hh.get_whitelist()?;
        let in_list = contains_ci(&whitelist, &app_nt_path);

        let app_updated = if !inverse && !in_list {
            whitelist.push(app_nt_path.clone());
            hh.set_whitelist(&whitelist)?;
            true
        } else if inverse && in_list {
            // In inverse mode, listed apps are *blocked* from seeing hidden devices.
            // Remove ourselves so HidHide doesn't block us, and report inverse_mode=true.
            whitelist.retain(|p| !p.eq_ignore_ascii_case(&app_nt_path));
            hh.set_whitelist(&whitelist)?;
            true
        } else {
            false
        };

        let mut blacklist = hh.get_blacklist()?;
        let mut newly_hidden = Vec::new();
        let mut already_hidden = 0usize;
        for inst in &present_devices {
            if contains_ci(&blacklist, inst) {
                already_hidden += 1;
            } else {
                blacklist.push(inst.clone());
                newly_hidden.push(inst.clone());
            }
        }
        if !newly_hidden.is_empty() {
            hh.set_blacklist(&blacklist)?;
        }

        let active = hh.get_active()?;
        let cloak_turned_on = if !active {
            hh.set_active(true)?;
            true
        } else {
            false
        };

        // `hh` drops here -> CloseHandle immediately before any SetupAPI restart!
        (
            app_updated,
            cloak_turned_on,
            inverse,
            newly_hidden,
            already_hidden,
        )
    };

    let reenabled_ok = if attempt_reenable && !newly_hidden.is_empty() {
        let mut all_ok = true;
        for inst in &newly_hidden {
            if !win::try_reenable_device(inst) {
                all_ok = false;
            }
        }
        Some(all_ok)
    } else {
        None
    };

    Ok(ConfigureOutcome {
        app_nt_path,
        app_updated,
        cloak_turned_on,
        inverse_mode,
        present_devices,
        newly_hidden,
        already_hidden,
        reenabled_ok,
    })
}

#[cfg(not(windows))]
pub fn ensure_configured(_attempt_reenable: bool) -> Result<ConfigureOutcome, HidHideError> {
    Err(HidHideError::Other(
        "HidHide is only supported on Windows".into(),
    ))
}

/// Read the current HidHide status without mutating anything.
#[cfg(windows)]
pub fn query_status() -> Result<HidHideStatus, HidHideError> {
    let exe = std::env::current_exe()
        .map_err(|e| HidHideError::Other(format!("Failed to get current_exe: {}", e)))?;
    let app_nt_path = win::dos_path_to_nt_path(&exe)?;
    let present_devices = win::enumerate_present_obox_instances()?;

    let hh = win::HidHideHandle::open()?;
    let active = hh.get_active()?;
    let inverse = hh.get_inverse()?;
    let whitelist = hh.get_whitelist()?;
    let blacklist = hh.get_blacklist()?;

    let app_in_list = contains_ci(&whitelist, &app_nt_path);
    let present_obox_devices: Vec<(String, bool)> = present_devices
        .iter()
        .map(|inst| (inst.clone(), contains_ci(&blacklist, inst)))
        .collect();

    let stale_hidden_obox_devices: Vec<String> = blacklist
        .iter()
        .filter(|entry| is_obox_hid_instance(entry) && !contains_ci(&present_devices, entry))
        .cloned()
        .collect();

    Ok(HidHideStatus {
        active,
        inverse,
        app_nt_path,
        app_in_list,
        total_apps: whitelist.len(),
        present_obox_devices,
        stale_hidden_obox_devices,
    })
}

#[cfg(not(windows))]
pub fn query_status() -> Result<HidHideStatus, HidHideError> {
    Err(HidHideError::Other(
        "HidHide is only supported on Windows".into(),
    ))
}

/// Remove all OBOX controller entries (both currently connected and previously paired)
/// from HidHide's device blacklist. Leaves global cloak state unchanged.
#[cfg(windows)]
pub fn disable() -> Result<DisableOutcome, HidHideError> {
    let hh = win::HidHideHandle::open()?;
    let blacklist = hh.get_blacklist()?;

    let mut kept = Vec::with_capacity(blacklist.len());
    let mut removed = Vec::new();
    for entry in blacklist {
        if is_obox_hid_instance(&entry) {
            removed.push(entry);
        } else {
            kept.push(entry);
        }
    }

    if !removed.is_empty() {
        hh.set_blacklist(&kept)?;
    }

    Ok(DisableOutcome {
        removed_devices: removed,
    })
}

#[cfg(not(windows))]
pub fn disable() -> Result<DisableOutcome, HidHideError> {
    Err(HidHideError::Other(
        "HidHide is only supported on Windows".into(),
    ))
}

/// Format a human-readable status report (for CLI `--hidhide-status`).
pub fn format_status(status: &HidHideStatus) -> String {
    let mut out = String::new();
    out.push_str("=== HidHide Status (Direct IOCTL) ===\n");
    out.push_str(&format!(
        "Cloak: {}\n",
        if status.active {
            "ON (ACTIVE — hidden devices are hidden from other apps)"
        } else {
            "OFF (INACTIVE — hidden devices are NOT actually hidden)"
        }
    ));
    out.push_str(&format!(
        "Inverse application cloak: {}\n",
        if status.inverse {
            "ON (WARNING — listed apps are BLOCKED instead of whitelisted!)"
        } else {
            "OFF (normal whitelist mode)"
        }
    ));
    out.push_str(&format!(
        "This app in list: {}\n",
        if status.app_in_list { "YES" } else { "NO" }
    ));
    out.push_str(&format!("  (NT path: {})\n", status.app_nt_path));
    out.push_str(&format!("Total apps in list: {}\n", status.total_apps));

    if status.present_obox_devices.is_empty() {
        out.push_str("Connected OBOX HID interfaces: NONE (controller disconnected?)\n");
    } else {
        out.push_str(&format!(
            "Connected OBOX HID interfaces ({}):\n",
            status.present_obox_devices.len()
        ));
        for (inst, hidden) in &status.present_obox_devices {
            out.push_str(&format!(
                "  [{}] {}\n",
                if *hidden { "HIDDEN" } else { "VISIBLE" },
                inst
            ));
        }
    }

    if !status.stale_hidden_obox_devices.is_empty() {
        out.push_str(&format!(
            "Hidden OBOX interfaces (currently disconnected, {}):\n",
            status.stale_hidden_obox_devices.len()
        ));
        for inst in &status.stale_hidden_obox_devices {
            out.push_str(&format!("  [HIDDEN] {}\n", inst));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_obox_hid_instance_bluetooth_collections() {
        assert!(is_obox_hid_instance(
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502&Col01\c&c7f3abb&4&0000"
        ));
        assert!(is_obox_hid_instance(
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502&Col02\c&c7f3abb&4&0001"
        ));
        assert!(is_obox_hid_instance(
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502&Col03\c&c7f3abb&4&0002"
        ));
        // Col04 is the keyboard collection — must NOT be matched
        assert!(!is_obox_hid_instance(
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502&Col04\c&c7f3abb&4&0003"
        ));
    }

    #[test]
    fn test_is_obox_hid_instance_standard_and_underscore_variants() {
        assert!(is_obox_hid_instance(
            r"HID\VID_0A5C&PID_4502&Col01\c&1234&4&0000"
        ));
        assert!(is_obox_hid_instance(
            r"HID\VID&0A5C&PID&4502&Col01\c&1234&4&0000"
        ));
        assert!(is_obox_hid_instance(
            r"HID\VID&00020A5C_PID&4502\c&1234&4&0000"
        ));
    }

    #[test]
    fn test_is_obox_hid_instance_rejects_other_devices() {
        assert!(!is_obox_hid_instance(
            r"HID\VID_045E&PID_028E\7&1234&0&0000"
        ));
        assert!(!is_obox_hid_instance(
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00022717_PID&3144\c&1df8abe9&0&0000"
        ));
        assert!(!is_obox_hid_instance(
            r"BTHENUM\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502\c&c7f3abb&0"
        ));
    }

    #[test]
    fn test_multi_sz_roundtrip() {
        let items = vec![
            r"\Device\HarddiskVolume3\Foo\Bar.exe".to_string(),
            r"HID\{00001124-0000-1000-8000-00805f9b34fb}_VID&00020a5c_PID&4502&Col01\c&c7f3abb&4&0000".to_string(),
        ];
        let encoded = encode_multi_sz(&items);
        // Must end with double NUL
        assert!(encoded.len() >= 2);
        assert_eq!(encoded[encoded.len() - 1], 0);
        assert_eq!(encoded[encoded.len() - 2], 0);

        let decoded = decode_multi_sz(&encoded);
        assert_eq!(decoded, items);
    }

    #[test]
    fn test_multi_sz_empty() {
        let encoded = encode_multi_sz(&[]);
        assert_eq!(encoded, vec![0, 0]);
        assert!(decode_multi_sz(&encoded).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn test_dos_path_to_nt_path_current_exe() {
        let exe = std::env::current_exe().unwrap();
        let nt = win::dos_path_to_nt_path(&exe).unwrap();
        assert!(
            nt.starts_with(r"\Device\"),
            "Expected NT device path starting with \\Device\\, got: {}",
            nt
        );
        assert!(
            nt.to_ascii_lowercase().ends_with(".exe"),
            "Expected .exe suffix, got: {}",
            nt
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_ctl_codes_match_hidhide_spec() {
        assert_eq!(IOCTL_GET_WHITELIST, 0x8001_6000);
        assert_eq!(IOCTL_SET_WHITELIST, 0x8001_6004);
        assert_eq!(IOCTL_GET_BLACKLIST, 0x8001_6008);
        assert_eq!(IOCTL_SET_BLACKLIST, 0x8001_600C);
        assert_eq!(IOCTL_GET_ACTIVE, 0x8001_6010);
        assert_eq!(IOCTL_SET_ACTIVE, 0x8001_6014);
        assert_eq!(IOCTL_GET_WLINVERSE, 0x8001_6018);
    }
}
