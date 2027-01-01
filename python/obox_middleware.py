r"""
OBOX Bluetooth Controller -> ViGEmBus Xbox360 Middleware (Python v2.0.1)
========================================================================
Reads HID input from OBOX Bluetooth controller (VID=0x0A5C PID=0x4502),
forwards as Xbox 360 virtual gamepad via ViGEmBus.

Aligned with the Rust v2.0.0 implementation:
  - Direct Win32 `\\.\HidHide` IOCTL integration via ctypes (no HidHideCLI.exe,
    IOCTL config needs no elevation; SetupAPI soft-restart needs Administrator,
    immediate CloseHandle, inverse-mode check)
  - Event-driven HID arrival detection via `WM_DEVICECHANGE` (`GUID_DEVINTERFACE_HID`)
  - Dynamic HidHide binding on controller arrival for Col01/Col02/Col03
    (excluding Col04 keyboard), with best-effort SetupAPI soft-restart

HID interfaces:
  Col01 Gamepad  (Report ID 0x07, 16B) — buttons/sticks/triggers/dpad
  Col03 Consumer (Report ID 0x0A,  7B) — Back/Menu(Start)/Home(Guide)
  Col04 Keyboard (Windows-exclusive)   — PrintScreen (untouched by HidHide)

Dependencies:
  pip install hidapi vgamepad

Usage:
  python obox_middleware.py                   Run in CLI mode (default)
  python obox_middleware.py --cli             Run in CLI mode (explicit)
  python obox_middleware.py --no-deadzone     Disable joystick deadzone (ADC jitter filter active)
  python obox_middleware.py --hidhide-status  Show HidHide configuration (direct IOCTL)
  python obox_middleware.py --hidhide-enable  Configure HidHide now and exit
  python obox_middleware.py --hidhide-disable Remove OBOX devices from HidHide blacklist
  python obox_middleware.py --debug-keys      Debug: real-time key input
  python obox_middleware.py --debug-output    Debug: vibration/LED test
  python obox_middleware.py -h, --help        Show help
  Press Ctrl+C to exit.
"""

import sys
import os
import gc
import time
import math
import struct
import ctypes
from ctypes import wintypes
import threading
import argparse
from dataclasses import dataclass, field
from datetime import datetime
from typing import Optional, Tuple, List

APP_VERSION = "2.0.1"

VIGEM_DOWNLOAD_URL = "https://github.com/nefarius/ViGEmBus/releases"

# ============================================================
# Constants (matching Rust v2.0.0 implementation)
# ============================================================
VENDOR_ID  = 0x0A5C
PRODUCT_ID = 0x4502

STICK_CENTER       = 32768
STICK_DEADZONE     = 2000
JITTER_TOLERANCE   = 64
TRIGGER_THRESHOLD  = 100

REPORT_ID_GAMEPAD  = 0x07
REPORT_ID_CONSUMER = 0x0A
REPORT_ID_OUTPUT   = 0xB3

USAGE_BACK = 0x224
USAGE_MENU = 0x040
USAGE_HOME = 0x223

XBUTTON_A     = 0x0001
XBUTTON_B     = 0x0002
XBUTTON_X     = 0x0004
XBUTTON_Y     = 0x0008
XBUTTON_LB    = 0x0010
XBUTTON_RB    = 0x0020
XBUTTON_L3    = 0x0040
XBUTTON_R3    = 0x0080
XBUTTON_BACK  = 0x0100
XBUTTON_START = 0x0200
XBUTTON_GUIDE = 0x0400
XBUTTON_UP    = 0x1000
XBUTTON_DOWN  = 0x2000
XBUTTON_LEFT  = 0x4000
XBUTTON_RIGHT = 0x8000

XBOX_BUTTON_NAMES = [
    (XBUTTON_A,     "A"),
    (XBUTTON_B,     "B"),
    (XBUTTON_X,     "X"),
    (XBUTTON_Y,     "Y"),
    (XBUTTON_LB,    "LB"),
    (XBUTTON_RB,    "RB"),
    (XBUTTON_L3,    "L3"),
    (XBUTTON_R3,    "R3"),
    (XBUTTON_BACK,  "Back"),
    (XBUTTON_START, "Start"),
    (XBUTTON_GUIDE, "Guide"),
    (XBUTTON_UP,    "Up"),
    (XBUTTON_DOWN,  "Down"),
    (XBUTTON_LEFT,  "Left"),
    (XBUTTON_RIGHT, "Right"),
]

CONSUMER_USAGE_NAMES = {
    USAGE_BACK: "BACK",
    USAGE_MENU: "MENU/START",
    USAGE_HOME: "HOME/GUIDE",
}

# Lazy-imported third-party modules so --help and --hidhide-* work even if
# hidapi or ViGEmBus is not installed.
hid = None
vg = None


def _require_hid():
    global hid
    if hid is not None:
        return hid
    try:
        import hid as _hid
        hid = _hid
        return hid
    except ImportError:
        print("[ERROR] Missing hidapi: pip install hidapi", file=sys.stderr)
        sys.exit(1)


def _require_vgamepad():
    """Import vgamepad (which connects to ViGEmBus at import time)."""
    global vg
    if vg is not None:
        return vg
    try:
        import vgamepad as _vg
        vg = _vg
        return vg
    except ImportError:
        print(
            "[ERROR] Missing vgamepad: pip install --no-build-isolation vgamepad",
            file=sys.stderr,
        )
        sys.exit(1)
    except Exception as e:
        print("[ViGEm] ViGEmBus driver not found.", file=sys.stderr)
        print(
            "        This program needs the ViGEmBus virtual gamepad driver to",
            file=sys.stderr,
        )
        print(
            "        present the OBOX controller to Windows as an Xbox 360 gamepad.",
            file=sys.stderr,
        )
        print(
            f"        Please install ViGEmBus, then start the program again:\n"
            f"        {VIGEM_DOWNLOAD_URL}",
            file=sys.stderr,
        )
        if str(e):
            print(f"        (detail: {e})", file=sys.stderr)
        sys.exit(1)


# ============================================================
# Windows Single Instance Check
# ============================================================
_SINGLE_INSTANCE_MUTEX = None


def check_single_instance() -> bool:
    """Ensure only one driver instance (Rust tray/CLI or Python) is running."""
    global _SINGLE_INSTANCE_MUTEX
    if sys.platform != "win32":
        return True
    try:
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [wintypes.LPVOID, wintypes.BOOL, wintypes.LPCWSTR]
        kernel32.CreateMutexW.restype = wintypes.HANDLE
        mutex = kernel32.CreateMutexW(None, False, "OBOXControllerDriverMutex")
        err = ctypes.get_last_error()
        if err == 183:  # ERROR_ALREADY_EXISTS
            if mutex:
                kernel32.CloseHandle(mutex)
            return False
        _SINGLE_INSTANCE_MUTEX = mutex
        return True
    except Exception:
        return True


# ============================================================
# Direct Win32 HidHide IOCTL + CfgMgr32 / SetupAPI Integration
# (matching Rust src/hidhide.rs)
# ============================================================
HIDHIDE_DEVICE_PATH = r"\\.\HidHide"
HIDCLASS_GUID_STR = "{745A17A0-74D3-11D0-B6FE-00A0C90F57DA}"

IO_CONTROL_DEVICE_TYPE = 32769
METHOD_BUFFERED = 0
FILE_READ_DATA = 1


def _ctl_code(device_type: int, function: int, method: int, access: int) -> int:
    return (device_type << 16) | (access << 14) | (function << 2) | method


IOCTL_GET_WHITELIST = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2048, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_SET_WHITELIST = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2049, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_GET_BLACKLIST = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2050, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_SET_BLACKLIST = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2051, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_GET_ACTIVE    = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2052, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_SET_ACTIVE    = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2053, METHOD_BUFFERED, FILE_READ_DATA)
IOCTL_GET_WLINVERSE = _ctl_code(IO_CONTROL_DEVICE_TYPE, 2054, METHOD_BUFFERED, FILE_READ_DATA)

OPEN_RETRY_DELAYS_SEC = (0.04, 0.08, 0.15, 0.25)

ERROR_FILE_NOT_FOUND = 2
ERROR_ACCESS_DENIED = 5


class HidHideError(Exception):
    def __init__(self, kind: str, message: str):
        super().__init__(message)
        self.kind = kind  # "not_installed" | "busy" | "other"


@dataclass
class HidHideConfigureOutcome:
    app_nt_path: str
    app_updated: bool
    cloak_turned_on: bool
    inverse_mode: bool
    present_devices: List[str] = field(default_factory=list)
    newly_hidden: List[str] = field(default_factory=list)
    already_hidden: int = 0
    reenabled_ok: Optional[bool] = None


@dataclass
class HidHideStatus:
    active: bool
    inverse: bool
    app_nt_path: str
    app_in_list: bool
    total_apps: int
    present_obox_devices: List[Tuple[str, bool]] = field(default_factory=list)
    stale_hidden_obox_devices: List[str] = field(default_factory=list)


def is_obox_hid_instance(instance_path: str) -> bool:
    """Match OBOX Col01/Col02/Col03 HID instance paths, excluding Col04 keyboard."""
    lower = instance_path.lower()
    if not lower.startswith("hid\\"):
        return False
    has_vid = (
        "vid&00020a5c" in lower
        or "vid&0a5c" in lower
        or "vid_0a5c" in lower
    )
    has_pid = "pid&4502" in lower or "pid_4502" in lower
    if not (has_vid and has_pid):
        return False
    if "&col04\\" in lower:
        return False
    return (
        "&col01\\" in lower
        or "&col02\\" in lower
        or "&col03\\" in lower
        or "&col" not in lower
    )


def decode_multi_sz(raw_bytes: bytes) -> List[str]:
    """Decode UTF-16LE MULTI_SZ bytes into a list of non-empty strings."""
    if not raw_bytes:
        return []
    text = raw_bytes.decode("utf-16le", errors="replace")
    return [s for s in text.split("\x00") if s]


def encode_multi_sz(items: List[str]) -> bytes:
    """Encode strings into a double-NUL-terminated UTF-16LE MULTI_SZ byte buffer."""
    non_empty = [s for s in items if s]
    if not non_empty:
        return b"\x00\x00\x00\x00"
    joined = "\x00".join(non_empty) + "\x00\x00"
    return joined.encode("utf-16le")


def _contains_ci(items: List[str], target: str) -> bool:
    t = target.lower()
    return any(s.lower() == t for s in items)


if sys.platform == "win32":
    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _cfgmgr32 = ctypes.WinDLL("cfgmgr32", use_last_error=True)
    _setupapi = ctypes.WinDLL("setupapi", use_last_error=True)
    _user32   = ctypes.WinDLL("user32",   use_last_error=True)

    INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
    GENERIC_READ = 0x80000000
    FILE_SHARE_ALL = 0x00000001 | 0x00000002 | 0x00000004
    OPEN_EXISTING = 3
    FILE_ATTRIBUTE_NORMAL = 0x80

    _kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
        wintypes.LPVOID, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    _kernel32.CreateFileW.restype = wintypes.HANDLE

    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL

    _kernel32.DeviceIoControl.argtypes = [
        wintypes.HANDLE, wintypes.DWORD,
        wintypes.LPVOID, wintypes.DWORD,
        wintypes.LPVOID, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD), wintypes.LPVOID,
    ]
    _kernel32.DeviceIoControl.restype = wintypes.BOOL

    _kernel32.GetVolumePathNameW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    _kernel32.GetVolumePathNameW.restype = wintypes.BOOL

    _kernel32.GetVolumeNameForVolumeMountPointW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    _kernel32.GetVolumeNameForVolumeMountPointW.restype = wintypes.BOOL

    _kernel32.QueryDosDeviceW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    _kernel32.QueryDosDeviceW.restype = wintypes.DWORD

    _cfgmgr32.CM_Get_Device_ID_List_SizeW.argtypes = [
        ctypes.POINTER(wintypes.ULONG), wintypes.LPCWSTR, wintypes.ULONG,
    ]
    _cfgmgr32.CM_Get_Device_ID_List_SizeW.restype = wintypes.DWORD

    _cfgmgr32.CM_Get_Device_ID_ListW.argtypes = [
        wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.ULONG, wintypes.ULONG,
    ]
    _cfgmgr32.CM_Get_Device_ID_ListW.restype = wintypes.DWORD

    class _GUID(ctypes.Structure):
        _fields_ = [
            ("Data1", wintypes.DWORD),
            ("Data2", wintypes.WORD),
            ("Data3", wintypes.WORD),
            ("Data4", ctypes.c_ubyte * 8),
        ]

    GUID_DEVINTERFACE_HID = _GUID(
        0x4D1E55B2, 0xF16F, 0x11CF,
        (ctypes.c_ubyte * 8)(0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30),
    )

    class _SP_DEVINFO_DATA(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("ClassGuid", _GUID),
            ("DevInst", wintypes.DWORD),
            ("Reserved", ctypes.c_void_p),
        ]

    class _SP_CLASSINSTALL_HEADER(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("InstallFunction", wintypes.DWORD),
        ]

    class _SP_PROPCHANGE_PARAMS(ctypes.Structure):
        _fields_ = [
            ("ClassInstallHeader", _SP_CLASSINSTALL_HEADER),
            ("StateChange", wintypes.DWORD),
            ("Scope", wintypes.DWORD),
            ("HwProfile", wintypes.DWORD),
        ]

    _setupapi.SetupDiGetClassDevsW.argtypes = [
        ctypes.POINTER(_GUID), wintypes.LPCWSTR, wintypes.HWND, wintypes.DWORD,
    ]
    _setupapi.SetupDiGetClassDevsW.restype = wintypes.HANDLE

    _setupapi.SetupDiEnumDeviceInfo.argtypes = [
        wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(_SP_DEVINFO_DATA),
    ]
    _setupapi.SetupDiEnumDeviceInfo.restype = wintypes.BOOL

    _setupapi.SetupDiSetClassInstallParamsW.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(_SP_DEVINFO_DATA),
        ctypes.POINTER(_SP_CLASSINSTALL_HEADER),
        wintypes.DWORD,
    ]
    _setupapi.SetupDiSetClassInstallParamsW.restype = wintypes.BOOL

    _setupapi.SetupDiCallClassInstaller.argtypes = [
        wintypes.DWORD, wintypes.HANDLE, ctypes.POINTER(_SP_DEVINFO_DATA),
    ]
    _setupapi.SetupDiCallClassInstaller.restype = wintypes.BOOL

    _setupapi.SetupDiDestroyDeviceInfoList.argtypes = [wintypes.HANDLE]
    _setupapi.SetupDiDestroyDeviceInfoList.restype = wintypes.BOOL


class _HidHideHandle:
    r"""Context manager for `\\.\HidHide` — always closes handle promptly."""

    def __init__(self):
        self.handle = None

    def __enter__(self):
        if sys.platform != "win32":
            raise HidHideError("other", "HidHide is only supported on Windows")

        for attempt in range(len(OPEN_RETRY_DELAYS_SEC) + 1):
            h = _kernel32.CreateFileW(
                HIDHIDE_DEVICE_PATH,
                GENERIC_READ,
                FILE_SHARE_ALL,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            if h and h != INVALID_HANDLE_VALUE:
                self.handle = h
                return self

            err = ctypes.get_last_error()
            if err == ERROR_FILE_NOT_FOUND:
                raise HidHideError(
                    "not_installed",
                    "HidHide driver not installed (\\\\.\\HidHide not found)",
                )
            if err == ERROR_ACCESS_DENIED:
                if attempt < len(OPEN_RETRY_DELAYS_SEC):
                    time.sleep(OPEN_RETRY_DELAYS_SEC[attempt])
                    continue
                raise HidHideError(
                    "busy",
                    "HidHide control device is busy/access denied (close HidHide Client or mi-vigem if running)",
                )
            raise HidHideError("other", f"CreateFileW(\\\\.\\HidHide) failed (Win32 error {err})")

        raise HidHideError("busy", "HidHide control device is busy/access denied")

    def __exit__(self, exc_type, exc_val, exc_tb):
        if self.handle is not None:
            _kernel32.CloseHandle(self.handle)
            self.handle = None

    def _get_bool(self, ioctl: int, name: str) -> bool:
        out = ctypes.c_ubyte(0)
        ret = wintypes.DWORD(0)
        ok = _kernel32.DeviceIoControl(
            self.handle, ioctl, None, 0,
            ctypes.byref(out), 1, ctypes.byref(ret), None,
        )
        if not ok:
            raise HidHideError("other", f"{name} failed (Win32 error {ctypes.get_last_error()})")
        return out.value != 0

    def _set_bool(self, ioctl: int, val: bool, name: str) -> None:
        inp = ctypes.c_ubyte(1 if val else 0)
        ret = wintypes.DWORD(0)
        ok = _kernel32.DeviceIoControl(
            self.handle, ioctl,
            ctypes.byref(inp), 1, None, 0, ctypes.byref(ret), None,
        )
        if not ok:
            raise HidHideError("other", f"{name} failed (Win32 error {ctypes.get_last_error()})")

    def _get_multi_sz(self, ioctl: int, name: str) -> List[str]:
        needed = wintypes.DWORD(0)
        ok = _kernel32.DeviceIoControl(
            self.handle, ioctl, None, 0, None, 0, ctypes.byref(needed), None,
        )
        if not ok:
            raise HidHideError("other", f"{name} (size) failed (Win32 error {ctypes.get_last_error()})")
        if needed.value == 0:
            return []
        buf = (ctypes.c_ubyte * needed.value)()
        returned = wintypes.DWORD(0)
        ok = _kernel32.DeviceIoControl(
            self.handle, ioctl, None, 0,
            buf, needed.value, ctypes.byref(returned), None,
        )
        if not ok:
            raise HidHideError("other", f"{name} (read) failed (Win32 error {ctypes.get_last_error()})")
        return decode_multi_sz(bytes(buf[:returned.value]))

    def _set_multi_sz(self, ioctl: int, items: List[str], name: str) -> None:
        raw = encode_multi_sz(items)
        buf = (ctypes.c_ubyte * len(raw)).from_buffer_copy(raw)
        returned = wintypes.DWORD(0)
        ok = _kernel32.DeviceIoControl(
            self.handle, ioctl,
            buf, len(raw), None, 0, ctypes.byref(returned), None,
        )
        if not ok:
            raise HidHideError("other", f"{name} failed (Win32 error {ctypes.get_last_error()})")

    def get_active(self) -> bool:
        return self._get_bool(IOCTL_GET_ACTIVE, "IOCTL_GET_ACTIVE")

    def set_active(self, active: bool) -> None:
        self._set_bool(IOCTL_SET_ACTIVE, active, "IOCTL_SET_ACTIVE")

    def get_inverse(self) -> bool:
        return self._get_bool(IOCTL_GET_WLINVERSE, "IOCTL_GET_WLINVERSE")

    def get_whitelist(self) -> List[str]:
        return self._get_multi_sz(IOCTL_GET_WHITELIST, "IOCTL_GET_WHITELIST")

    def set_whitelist(self, items: List[str]) -> None:
        self._set_multi_sz(IOCTL_SET_WHITELIST, items, "IOCTL_SET_WHITELIST")

    def get_blacklist(self) -> List[str]:
        return self._get_multi_sz(IOCTL_GET_BLACKLIST, "IOCTL_GET_BLACKLIST")

    def set_blacklist(self, items: List[str]) -> None:
        self._set_multi_sz(IOCTL_SET_BLACKLIST, items, "IOCTL_SET_BLACKLIST")


def dos_path_to_nt_path(path_str: str) -> str:
    """Convert DOS path (`C:\\...`) to NT device path (`\\Device\\HarddiskVolumeX\\...`)."""
    if sys.platform != "win32":
        return path_str
    clean = path_str[4:] if path_str.startswith("\\\\?\\") else path_str

    mount_buf = ctypes.create_unicode_buffer(1024)
    if not _kernel32.GetVolumePathNameW(clean, mount_buf, len(mount_buf)):
        raise HidHideError("other", f"GetVolumePathNameW failed (Win32 error {ctypes.get_last_error()})")
    mount_str = mount_buf.value

    vol_buf = ctypes.create_unicode_buffer(1024)
    if not _kernel32.GetVolumeNameForVolumeMountPointW(mount_str, vol_buf, len(vol_buf)):
        raise HidHideError(
            "other",
            f"GetVolumeNameForVolumeMountPointW failed (Win32 error {ctypes.get_last_error()})",
        )
    vol_str = vol_buf.value
    stripped = vol_str[4:] if vol_str.startswith("\\\\?\\") else vol_str
    stripped = stripped.rstrip("\\")

    dos_buf = ctypes.create_unicode_buffer(1024)
    if _kernel32.QueryDosDeviceW(stripped, dos_buf, len(dos_buf)) == 0:
        raise HidHideError("other", f"QueryDosDeviceW failed (Win32 error {ctypes.get_last_error()})")
    nt_dev = dos_buf.value

    rel = clean[len(mount_str):].lstrip("\\")
    return f"{nt_dev}\\{rel}"


def enumerate_present_obox_instances() -> List[str]:
    """Enumerate all currently present OBOX HID instance paths (Col01/Col02/Col03)."""
    if sys.platform != "win32":
        return []
    CM_GETIDLIST_FILTER_CLASS = 0x00000200
    CM_GETIDLIST_FILTER_PRESENT = 0x00000100
    flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT

    list_len = wintypes.ULONG(0)
    cr = _cfgmgr32.CM_Get_Device_ID_List_SizeW(ctypes.byref(list_len), HIDCLASS_GUID_STR, flags)
    if cr != 0:
        raise HidHideError("other", f"CM_Get_Device_ID_List_SizeW failed (CR={cr})")
    if list_len.value == 0:
        return []

    buf = ctypes.create_unicode_buffer(list_len.value)
    cr = _cfgmgr32.CM_Get_Device_ID_ListW(HIDCLASS_GUID_STR, buf, list_len.value, flags)
    if cr != 0:
        raise HidHideError("other", f"CM_Get_Device_ID_ListW failed (CR={cr})")

    raw_bytes = ctypes.string_at(buf, list_len.value * 2)
    matches = [p for p in decode_multi_sz(raw_bytes) if is_obox_hid_instance(p)]
    matches.sort(key=str.lower)
    return matches


def try_reenable_device(instance_path: str) -> bool:
    """Best-effort SetupAPI DIF_PROPERTYCHANGE disable->enable on a HID devnode."""
    if sys.platform != "win32":
        return False
    DIGCF_PRESENT = 0x00000002
    DIGCF_DEVICEINTERFACE = 0x00000010
    DIF_PROPERTYCHANGE = 0x00000012
    DICS_ENABLE = 0x00000001
    DICS_DISABLE = 0x00000002
    DICS_FLAG_GLOBAL = 0x00000001

    dev_info = _setupapi.SetupDiGetClassDevsW(
        ctypes.byref(GUID_DEVINTERFACE_HID),
        instance_path,
        None,
        DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
    )
    if not dev_info or dev_info == INVALID_HANDLE_VALUE:
        return False

    try:
        dev_data = _SP_DEVINFO_DATA()
        dev_data.cbSize = ctypes.sizeof(_SP_DEVINFO_DATA)
        if not _setupapi.SetupDiEnumDeviceInfo(dev_info, 0, ctypes.byref(dev_data)):
            return False

        params = _SP_PROPCHANGE_PARAMS()
        params.ClassInstallHeader.cbSize = ctypes.sizeof(_SP_CLASSINSTALL_HEADER)
        params.ClassInstallHeader.InstallFunction = DIF_PROPERTYCHANGE
        params.Scope = DICS_FLAG_GLOBAL
        params.HwProfile = 0

        params.StateChange = DICS_DISABLE
        if not _setupapi.SetupDiSetClassInstallParamsW(
            dev_info,
            ctypes.byref(dev_data),
            ctypes.byref(params.ClassInstallHeader),
            ctypes.sizeof(_SP_PROPCHANGE_PARAMS),
        ):
            return False
        if not _setupapi.SetupDiCallClassInstaller(
            DIF_PROPERTYCHANGE, dev_info, ctypes.byref(dev_data)
        ):
            return False

        params.StateChange = DICS_ENABLE
        if not _setupapi.SetupDiSetClassInstallParamsW(
            dev_info,
            ctypes.byref(dev_data),
            ctypes.byref(params.ClassInstallHeader),
            ctypes.sizeof(_SP_PROPCHANGE_PARAMS),
        ):
            return False
        return bool(
            _setupapi.SetupDiCallClassInstaller(
                DIF_PROPERTYCHANGE, dev_info, ctypes.byref(dev_data)
            )
        )
    finally:
        _setupapi.SetupDiDestroyDeviceInfoList(dev_info)


def hidhide_ensure_configured(attempt_reenable: bool = True) -> HidHideConfigureOutcome:
    """Ensure sys.executable is whitelisted, present OBOX collections are hidden, and cloak is ON."""
    # HidHide matches the process executable (python.exe), not the .py script.
    app_nt_path = dos_path_to_nt_path(sys.executable)
    present_devices = enumerate_present_obox_instances()

    with _HidHideHandle() as hh:
        inverse = hh.get_inverse()
        whitelist = hh.get_whitelist()
        in_list = _contains_ci(whitelist, app_nt_path)

        app_updated = False
        if not inverse and not in_list:
            whitelist.append(app_nt_path)
            hh.set_whitelist(whitelist)
            app_updated = True
        elif inverse and in_list:
            whitelist = [p for p in whitelist if p.lower() != app_nt_path.lower()]
            hh.set_whitelist(whitelist)
            app_updated = True

        blacklist = hh.get_blacklist()
        newly_hidden: List[str] = []
        already_hidden = 0
        for inst in present_devices:
            if _contains_ci(blacklist, inst):
                already_hidden += 1
            else:
                blacklist.append(inst)
                newly_hidden.append(inst)
        if newly_hidden:
            hh.set_blacklist(blacklist)

        active = hh.get_active()
        cloak_turned_on = False
        if not active:
            hh.set_active(True)
            cloak_turned_on = True

    reenabled_ok: Optional[bool] = None
    if attempt_reenable and newly_hidden:
        reenabled_ok = all(try_reenable_device(inst) for inst in newly_hidden)
        if reenabled_ok:
            deadline = time.monotonic() + 1.5
            while time.monotonic() < deadline:
                if find_path(0x0001, 0x0005) and find_path(0x000C, 0x0001):
                    break
                time.sleep(0.05)

    return HidHideConfigureOutcome(
        app_nt_path=app_nt_path,
        app_updated=app_updated,
        cloak_turned_on=cloak_turned_on,
        inverse_mode=inverse,
        present_devices=present_devices,
        newly_hidden=newly_hidden,
        already_hidden=already_hidden,
        reenabled_ok=reenabled_ok,
    )


def hidhide_query_status() -> HidHideStatus:
    app_nt_path = dos_path_to_nt_path(sys.executable)
    present_devices = enumerate_present_obox_instances()
    with _HidHideHandle() as hh:
        active = hh.get_active()
        inverse = hh.get_inverse()
        whitelist = hh.get_whitelist()
        blacklist = hh.get_blacklist()

    present_obox = [(inst, _contains_ci(blacklist, inst)) for inst in present_devices]
    stale_hidden = [
        entry for entry in blacklist
        if is_obox_hid_instance(entry) and not _contains_ci(present_devices, entry)
    ]
    return HidHideStatus(
        active=active,
        inverse=inverse,
        app_nt_path=app_nt_path,
        app_in_list=_contains_ci(whitelist, app_nt_path),
        total_apps=len(whitelist),
        present_obox_devices=present_obox,
        stale_hidden_obox_devices=stale_hidden,
    )


def hidhide_disable() -> List[str]:
    """Remove all OBOX entries from HidHide blacklist (leaves global cloak untouched)."""
    with _HidHideHandle() as hh:
        blacklist = hh.get_blacklist()
        kept = []
        removed = []
        for entry in blacklist:
            if is_obox_hid_instance(entry):
                removed.append(entry)
            else:
                kept.append(entry)
        if removed:
            hh.set_blacklist(kept)
    return removed


def print_hidhide_outcome(outcome: HidHideConfigureOutcome) -> None:
    print(f"[HidHide] App NT path: {outcome.app_nt_path}")
    if outcome.app_updated:
        print("[HidHide] Whitelist updated for current Python executable.")
    if outcome.cloak_turned_on:
        print("[HidHide] Global cloak turned ON.")
    if outcome.inverse_mode:
        print(
            "[HidHide] WARN: Inverse application cloak is ON — listed apps are blocked instead of whitelisted!",
            file=sys.stderr,
        )
    if not outcome.present_devices:
        print("[HidHide] No connected OBOX HID interfaces yet (will hide automatically on arrival).")
    else:
        for inst in outcome.newly_hidden:
            print(f"[HidHide] Hidden (new): {inst}")
        print(
            f"[HidHide] {len(outcome.newly_hidden)} newly hidden, "
            f"{outcome.already_hidden} already hidden."
        )
        if outcome.newly_hidden:
            if outcome.reenabled_ok is True:
                print("[HidHide] Soft-restarted newly hidden HID interface(s); hiding is active immediately.")
            elif outcome.reenabled_ok is False:
                print(
                    "[HidHide] Note: Soft-restart skipped (requires elevation). "
                    "Newly opened games will hide immediately; if an already-running app sees 2 controllers, reconnect once."
                )


def cmd_hidhide_status() -> None:
    try:
        st = hidhide_query_status()
    except HidHideError as e:
        print(f"[HidHide] {e}", file=sys.stderr)
        sys.exit(1)

    print("=== HidHide Status (Direct IOCTL) ===")
    print(
        "Cloak: "
        + (
            "ON (ACTIVE — hidden devices are hidden from other apps)"
            if st.active
            else "OFF (INACTIVE — hidden devices are NOT actually hidden)"
        )
    )
    print(
        "Inverse application cloak: "
        + (
            "ON (WARNING — listed apps are BLOCKED instead of whitelisted!)"
            if st.inverse
            else "OFF (normal whitelist mode)"
        )
    )
    print(f"This app in list: {'YES' if st.app_in_list else 'NO'}")
    print(f"  (NT path: {st.app_nt_path})")
    print(f"Total apps in list: {st.total_apps}")

    if not st.present_obox_devices:
        print("Connected OBOX HID interfaces: NONE (controller disconnected?)")
    else:
        print(f"Connected OBOX HID interfaces ({len(st.present_obox_devices)}):")
        for inst, hidden in st.present_obox_devices:
            print(f"  [{'HIDDEN' if hidden else 'VISIBLE'}] {inst}")

    if st.stale_hidden_obox_devices:
        print(
            f"Hidden OBOX interfaces (currently disconnected, {len(st.stale_hidden_obox_devices)}):"
        )
        for inst in st.stale_hidden_obox_devices:
            print(f"  [HIDDEN] {inst}")


def cmd_hidhide_enable() -> None:
    try:
        outcome = hidhide_ensure_configured(attempt_reenable=True)
        print_hidhide_outcome(outcome)
    except HidHideError as e:
        print(f"[HidHide] {e}", file=sys.stderr)
        sys.exit(1)


def cmd_hidhide_disable() -> None:
    print("[HidHide] Removing OBOX devices from HidHide blacklist...")
    try:
        removed = hidhide_disable()
    except HidHideError as e:
        print(f"[HidHide] {e}", file=sys.stderr)
        sys.exit(1)

    if not removed:
        print("[HidHide] No OBOX device entries found in blacklist.")
    else:
        for inst in removed:
            print(f"[HidHide] Unhidden: {inst}")
        print(f"[HidHide] Removed {len(removed)} OBOX interface(s) from blacklist.")
    print("[HidHide] NOTE: Global cloak state left unchanged.")


# ============================================================
# Event-driven HID Arrival Notifier (WM_DEVICECHANGE)
# ============================================================
class DeviceArrivalNotifier:
    """Wake the reconnect loop in milliseconds on GUID_DEVINTERFACE_HID arrival."""

    def __init__(self):
        self._cond = threading.Condition()
        self._gen = 0
        if sys.platform == "win32":
            t = threading.Thread(target=self._run_win32_watcher, daemon=True)
            t.start()

    def generation(self) -> int:
        with self._cond:
            return self._gen

    def _bump(self) -> None:
        with self._cond:
            self._gen += 1
            self._cond.notify_all()

    def wait_since(self, seen_gen: int, timeout: float) -> int:
        deadline = time.monotonic() + timeout
        with self._cond:
            while self._gen == seen_gen:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._cond.wait(timeout=min(remaining, 0.2))
            return self._gen

    def _run_win32_watcher(self) -> None:
        WM_DEVICECHANGE = 0x0219
        DBT_DEVICEARRIVAL = 0x8000
        DBT_DEVNODES_CHANGED = 0x0007
        DBT_DEVTYP_DEVICEINTERFACE = 0x00000005
        DEVICE_NOTIFY_WINDOW_HANDLE = 0x00000000
        HWND_MESSAGE = wintypes.HWND(-3)

        LRESULT = ctypes.c_ssize_t
        WNDPROC = ctypes.WINFUNCTYPE(
            LRESULT, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
        )

        class WNDCLASSW(ctypes.Structure):
            _fields_ = [
                ("style", wintypes.UINT),
                ("lpfnWndProc", WNDPROC),
                ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int),
                ("hInstance", wintypes.HINSTANCE),
                ("hIcon", wintypes.HICON),
                ("hCursor", wintypes.HANDLE),
                ("hbrBackground", wintypes.HBRUSH),
                ("lpszMenuName", wintypes.LPCWSTR),
                ("lpszClassName", wintypes.LPCWSTR),
            ]

        class DEV_BROADCAST_DEVICEINTERFACE_W(ctypes.Structure):
            _fields_ = [
                ("dbcc_size", wintypes.DWORD),
                ("dbcc_devicetype", wintypes.DWORD),
                ("dbcc_reserved", wintypes.DWORD),
                ("dbcc_classguid", _GUID),
                ("dbcc_name", wintypes.WCHAR * 1),
            ]

        _user32.DefWindowProcW.argtypes = [
            wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
        ]
        _user32.DefWindowProcW.restype = LRESULT
        _user32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
        _user32.RegisterClassW.restype = wintypes.ATOM
        _user32.CreateWindowExW.argtypes = [
            wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
            ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
            wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID,
        ]
        _user32.CreateWindowExW.restype = wintypes.HWND
        _user32.RegisterDeviceNotificationW.argtypes = [
            wintypes.HANDLE, wintypes.LPVOID, wintypes.DWORD
        ]
        _user32.RegisterDeviceNotificationW.restype = wintypes.HANDLE
        _user32.GetMessageW.argtypes = [
            ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT
        ]
        _user32.GetMessageW.restype = wintypes.BOOL
        _kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
        _kernel32.GetModuleHandleW.restype = wintypes.HMODULE

        def wnd_proc(hwnd, msg, wparam, lparam):
            if msg == WM_DEVICECHANGE and wparam in (DBT_DEVICEARRIVAL, DBT_DEVNODES_CHANGED):
                self._bump()
            return _user32.DefWindowProcW(hwnd, msg, wparam, lparam)

        proc_cb = WNDPROC(wnd_proc)
        hinstance = _kernel32.GetModuleHandleW(None)
        class_name = "OBOXPyDeviceWatcher"

        wc = WNDCLASSW()
        wc.lpfnWndProc = proc_cb
        wc.hInstance = hinstance
        wc.lpszClassName = class_name
        _user32.RegisterClassW(ctypes.byref(wc))

        hwnd = _user32.CreateWindowExW(
            0, class_name, "", 0, 0, 0, 0, 0, HWND_MESSAGE, None, hinstance, None
        )
        if not hwnd:
            return

        filt = DEV_BROADCAST_DEVICEINTERFACE_W()
        filt.dbcc_size = ctypes.sizeof(DEV_BROADCAST_DEVICEINTERFACE_W)
        filt.dbcc_devicetype = DBT_DEVTYP_DEVICEINTERFACE
        filt.dbcc_reserved = 0
        filt.dbcc_classguid = GUID_DEVINTERFACE_HID

        _user32.RegisterDeviceNotificationW(
            hwnd, ctypes.byref(filt), DEVICE_NOTIFY_WINDOW_HANDLE
        )

        msg = wintypes.MSG()
        while _user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            _user32.TranslateMessage(ctypes.byref(msg))
            _user32.DispatchMessageW(ctypes.byref(msg))


# ============================================================
# Controller State (thread-safe)
# ============================================================
class ControllerState:
    """Thread-shared controller state."""

    def __init__(self, deadzone_enabled: bool = True,
                 jitter_tolerance: int = JITTER_TOLERANCE):
        self._lock = threading.Lock()
        self.deadzone_enabled = deadzone_enabled
        self.jitter_tolerance = jitter_tolerance
        self.gamepad_buttons: int = 0
        self.consumer_buttons: int = 0
        self.lt: int = 0
        self.rt: int = 0
        self.thumb_lx: int = 0
        self.thumb_ly: int = 0
        self.thumb_rx: int = 0
        self.thumb_ry: int = 0
        self._raw_lx: int = 0
        self._raw_ly: int = 0
        self._raw_rx: int = 0
        self._raw_ry: int = 0
        self.dirty: bool = True

    def _apply_stick_filter(self, raw_x: int, raw_y: int,
                            prev_x: int, prev_y: int) -> Tuple[int, int, bool]:
        cx = raw_x - STICK_CENTER
        cy = -(raw_y - STICK_CENTER)

        deadzone = STICK_DEADZONE if self.deadzone_enabled else 0
        out_x, out_y = _radial_deadzone(cx, cy, deadzone)

        if self.jitter_tolerance > 0:
            dx = out_x - prev_x
            dy = out_y - prev_y
            if abs(dx) <= self.jitter_tolerance and abs(dy) <= self.jitter_tolerance:
                return prev_x, prev_y, False

        changed = (out_x != prev_x) or (out_y != prev_y)
        return out_x, out_y, changed

    def update(self, gamepad_buttons: int = None, consumer_buttons: int = None,
               lt: int = None, rt: int = None,
               thumb_lx_raw: int = None, thumb_ly_raw: int = None,
               thumb_rx_raw: int = None, thumb_ry_raw: int = None):
        with self._lock:
            changed = False
            if gamepad_buttons is not None and self.gamepad_buttons != gamepad_buttons:
                self.gamepad_buttons = gamepad_buttons
                changed = True
            if consumer_buttons is not None and self.consumer_buttons != consumer_buttons:
                self.consumer_buttons = consumer_buttons
                changed = True
            if lt is not None and self.lt != lt:
                self.lt = lt
                changed = True
            if rt is not None and self.rt != rt:
                self.rt = rt
                changed = True

            if thumb_lx_raw is not None and thumb_ly_raw is not None:
                fx, fy, c = self._apply_stick_filter(
                    thumb_lx_raw, thumb_ly_raw, self.thumb_lx, self.thumb_ly
                )
                if c:
                    self.thumb_lx = fx
                    self.thumb_ly = fy
                    changed = True
                self._raw_lx = thumb_lx_raw
                self._raw_ly = thumb_ly_raw

            if thumb_rx_raw is not None and thumb_ry_raw is not None:
                fx, fy, c = self._apply_stick_filter(
                    thumb_rx_raw, thumb_ry_raw, self.thumb_rx, self.thumb_ry
                )
                if c:
                    self.thumb_rx = fx
                    self.thumb_ry = fy
                    changed = True
                self._raw_rx = thumb_rx_raw
                self._raw_ry = thumb_ry_raw

            if changed:
                self.dirty = True

    def snapshot_and_clear_dirty(self):
        with self._lock:
            if not self.dirty:
                return None
            self.dirty = False
            return {
                "buttons": self.gamepad_buttons | self.consumer_buttons,
                "lt": self.lt,
                "rt": self.rt,
                "thumb_lx": self.thumb_lx,
                "thumb_ly": self.thumb_ly,
                "thumb_rx": self.thumb_rx,
                "thumb_ry": self.thumb_ry,
            }


# ============================================================
# HID Device Finding
# ============================================================
def is_obox_present() -> bool:
    h = _require_hid()
    return bool(h.enumerate(VENDOR_ID, PRODUCT_ID))


def find_path(usage_page: int, usage: int) -> Optional[str]:
    """Find HID device path by usage_page and usage."""
    h = _require_hid()
    devices = h.enumerate(VENDOR_ID, PRODUCT_ID)
    for d in devices:
        if d.get("usage_page", 0) == usage_page and d.get("usage", 0) == usage:
            return d["path"]
    return None


def get_mac_address() -> str:
    """Extract MAC address from HID device serial number."""
    h = _require_hid()
    devices = h.enumerate(VENDOR_ID, PRODUCT_ID)
    for d in devices:
        serial = d.get("serial_number", "")
        if len(serial) >= 12:
            return ":".join(serial[i:i+2].upper() for i in range(0, 12, 2))
    return ""


# ============================================================
# Stick Processing: radial deadzone + ADC jitter filter
# ============================================================
def _radial_deadzone(x: int, y: int, deadzone: int) -> Tuple[int, int]:
    """Apply 2D radial (vector) deadzone with rescaling."""
    if deadzone <= 0:
        return (
            max(-32768, min(32767, x)),
            max(-32768, min(32767, y)),
        )

    magnitude = math.hypot(x, y)
    if magnitude < deadzone:
        return (0, 0)

    outer = STICK_CENTER - deadzone
    scale = (magnitude - deadzone) / outer if outer > 0 else 0.0
    if scale > 1.0:
        scale = 1.0
    nx = x / magnitude * scale * 32767.0
    ny = y / magnitude * scale * 32767.0
    return (
        int(math.copysign(abs(nx) + 0.5, nx)),
        int(math.copysign(abs(ny) + 0.5, ny)),
    )


def apply_trigger_deadzone(val: int) -> int:
    """Apply trigger threshold and compress 16-bit to 8-bit (protocol: value >> 8)."""
    if val < TRIGGER_THRESHOLD:
        return 0
    return min(255, val >> 8)


# ============================================================
# Consumer Reader Thread
# ============================================================
class ConsumerReader(threading.Thread):
    """Read Col03 Consumer interface (Report ID 0x0A)."""

    def __init__(self, path: str, state: ControllerState, debug: bool = False):
        super().__init__(daemon=True)
        self.path = path
        self.state = state
        self.debug = debug
        self.running = True
        self._prev_usages = set()

    def _process(self, h):
        buf = h.read(64, timeout_ms=100)
        if not buf:
            return True
        buf = bytes(buf)
        if len(buf) < 7 or buf[0] != REPORT_ID_CONSUMER:
            return True

        curr_usages = set()
        for i in range(3):
            u = buf[1 + i * 2] | (buf[2 + i * 2] << 8)
            if u:
                curr_usages.add(u)

        for u in curr_usages - self._prev_usages:
            bit = _xbox_bit_from_usage(u)
            if bit:
                with self.state._lock:
                    self.state.consumer_buttons |= bit
                    self.state.dirty = True
                if self.debug:
                    print(f"[Col03] Usage 0x{u:04X} ({CONSUMER_USAGE_NAMES.get(u, 'unknown')}) pressed")

        for u in self._prev_usages - curr_usages:
            bit = _xbox_bit_from_usage(u)
            if bit:
                with self.state._lock:
                    self.state.consumer_buttons &= ~bit
                    self.state.dirty = True
                if self.debug:
                    print(f"[Col03] Usage 0x{u:04X} ({CONSUMER_USAGE_NAMES.get(u, 'unknown')}) released")

        self._prev_usages = curr_usages
        return True

    def run(self):
        hid_mod = _require_hid()
        h = None
        try:
            h = hid_mod.device()
            h.open_path(self.path)
            while self.running:
                if not self._process(h):
                    break
                time.sleep(0.001)
        except Exception as e:
            if self.running:
                print(f"[Col03] read error: {e}")
        finally:
            if h is not None:
                try:
                    h.close()
                except Exception:
                    pass


def _xbox_bit_from_usage(usage: int) -> int:
    if usage == USAGE_BACK:
        return XBUTTON_BACK
    elif usage == USAGE_MENU:
        return XBUTTON_START
    elif usage == USAGE_HOME:
        return XBUTTON_GUIDE
    return 0


# ============================================================
# Rumble Handler — XInput state-machine -> OBOX pulse-mode adapter
# ============================================================
RUMBLE_HEARTBEAT_INTERVAL = 0.03   # 30 ms between pulse commands
RUMBLE_IDLE_INTERVAL      = 0.01   # 10 ms idle polling


class RumbleHandler:
    """Adapt XInput state-machine rumble to OBOX pulse-mode rumble."""

    def __init__(self):
        self._lock = threading.Lock()
        self._output_device = None
        self._large = 0
        self._small = 0
        self._active = False
        self._stop_event = threading.Event()
        self._thread: Optional[threading.Thread] = None

    def set_output_device(self, device):
        with self._lock:
            self._output_device = device

    def start(self):
        if self._thread is None or not self._thread.is_alive():
            self._stop_event.clear()
            self._thread = threading.Thread(target=self._heartbeat_loop, daemon=True)
            self._thread.start()

    def handle(self, large_motor: int, small_motor: int):
        with self._lock:
            self._large = large_motor
            self._small = small_motor
            self._active = (large_motor > 0 or small_motor > 0)

    def _heartbeat_loop(self):
        last_was_active = False
        while not self._stop_event.is_set():
            with self._lock:
                large = self._large
                small = self._small
                active = self._active
                dev = self._output_device

            if active and dev is not None:
                enable = 0
                if large > 0:
                    enable |= 0x01
                if small > 0:
                    enable |= 0x04
                cmd = bytearray(13)
                cmd[0] = REPORT_ID_OUTPUT
                cmd[1] = 0x02
                cmd[2] = enable
                cmd[3] = large
                cmd[4] = 0x00
                cmd[5] = small
                cmd[6] = 0x00
                try:
                    dev.write(bytes(cmd))
                except Exception:
                    pass
                last_was_active = True
                time.sleep(RUMBLE_HEARTBEAT_INTERVAL)
            else:
                if last_was_active and dev is not None:
                    cmd = bytearray(13)
                    cmd[0] = REPORT_ID_OUTPUT
                    cmd[1] = 0x02
                    cmd[2] = 0x0A
                    try:
                        dev.write(bytes(cmd))
                    except Exception:
                        pass
                    last_was_active = False
                time.sleep(RUMBLE_IDLE_INTERVAL)

    def stop(self):
        self._stop_event.set()
        with self._lock:
            self._active = False
            self._large = 0
            self._small = 0
            dev = self._output_device
        if dev is not None:
            cmd = bytearray(13)
            cmd[0] = REPORT_ID_OUTPUT
            cmd[1] = 0x02
            cmd[2] = 0x0A

            def _send_stop():
                try:
                    dev.write(bytes(cmd))
                except Exception:
                    pass

            sender = threading.Thread(target=_send_stop, daemon=True)
            sender.start()
            sender.join(timeout=1.0)


# ============================================================
# Link Watchdog
# ============================================================
LINK_PROBE_INTERVAL = 0.5  # seconds between link probes


class LinkWatchdog:
    """Detect dead Bluetooth links by probing with no-op LED reports."""

    def __init__(self, path: str):
        self._path = path
        self._stop_event = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self.failed_reason: Optional[str] = None

    def start(self):
        hid_mod = _require_hid()
        dev = hid_mod.device()
        dev.open_path(self._path)
        self._dev = dev
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def _loop(self):
        probe = bytearray(13)
        probe[0] = REPORT_ID_OUTPUT
        probe[1] = 0x01  # LED command, all zones 0x00 = no-op
        while not self._stop_event.is_set():
            self._stop_event.wait(LINK_PROBE_INTERVAL)
            if self._stop_event.is_set():
                break
            try:
                n = self._dev.write(bytes(probe))
                if n < 0:
                    self.failed_reason = f"Link watchdog: write returned {n}"
                    break
            except Exception as e:
                self.failed_reason = f"Link watchdog: write error: {e}"
                break
        try:
            self._dev.close()
        except Exception:
            pass

    def stop(self):
        self._stop_event.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)


# ============================================================
# Output Thread (state -> vgamepad)
# ============================================================
class OutputThread(threading.Thread):
    """Periodically write ControllerState to Xbox360 virtual gamepad."""

    def __init__(self, gamepad, state: ControllerState, debug: bool = False):
        super().__init__(daemon=True)
        self.gamepad = gamepad
        self.state = state
        self.debug = debug
        self.running = True

    def run(self):
        vg_mod = _require_vgamepad()
        btn_pairs = [
            (XBUTTON_A,     vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_A),
            (XBUTTON_B,     vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_B),
            (XBUTTON_X,     vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_X),
            (XBUTTON_Y,     vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_Y),
            (XBUTTON_LB,    vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_LEFT_SHOULDER),
            (XBUTTON_RB,    vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_RIGHT_SHOULDER),
            (XBUTTON_L3,    vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_LEFT_THUMB),
            (XBUTTON_R3,    vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_RIGHT_THUMB),
            (XBUTTON_BACK,  vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_BACK),
            (XBUTTON_START, vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_START),
            (XBUTTON_GUIDE, vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_GUIDE),
            (XBUTTON_UP,    vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_DPAD_UP),
            (XBUTTON_DOWN,  vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_DPAD_DOWN),
            (XBUTTON_LEFT,  vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_DPAD_LEFT),
            (XBUTTON_RIGHT, vg_mod.XUSB_BUTTON.XUSB_GAMEPAD_DPAD_RIGHT),
        ]

        while self.running:
            snap = self.state.snapshot_and_clear_dirty()
            if snap is None:
                time.sleep(0.005)
                continue

            self.gamepad.reset()

            btns = snap["buttons"]
            for bit, vbtn in btn_pairs:
                if btns & bit:
                    self.gamepad.press_button(vbtn)

            lx_f = snap["thumb_lx"] / 32767.0
            ly_f = snap["thumb_ly"] / 32767.0
            rx_f = snap["thumb_rx"] / 32767.0
            ry_f = snap["thumb_ry"] / 32767.0

            self.gamepad.left_joystick_float(lx_f, ly_f)
            self.gamepad.right_joystick_float(rx_f, ry_f)
            self.gamepad.left_trigger(snap["lt"])
            self.gamepad.right_trigger(snap["rt"])
            self.gamepad.update()

            if self.debug:
                btn_names = [name for bit, name in XBOX_BUTTON_NAMES if btns & bit]
                ts = datetime.now().strftime("%H:%M:%S.%f")[:-3]
                print(
                    f"  [Output] {ts}  btns:{btn_names}  "
                    f"L({lx_f:.2f},{ly_f:.2f}) R({rx_f:.2f},{ry_f:.2f}) "
                    f"LT:{snap['lt']} RT:{snap['rt']}"
                )

            time.sleep(0.005)


# ============================================================
# Debug: Real-time Key Input
# ============================================================
def debug_keys() -> None:
    """Debug mode: print real-time key input from controller."""
    hid_mod = _require_hid()
    gamepad_path = find_path(0x0001, 0x0005)
    consumer_path = find_path(0x000C, 0x0001)

    if not gamepad_path:
        print("Gamepad interface (Col01) not found. Is controller connected?")
        sys.exit(1)
    if not consumer_path:
        print("Consumer interface (Col03) not found. Is controller connected?")
        sys.exit(1)

    gp = hid_mod.device()
    gp.open_path(gamepad_path)
    gp.set_nonblocking(True)

    cs = hid_mod.device()
    cs.open_path(consumer_path)
    cs.set_nonblocking(True)

    prev_gamepad_btns = 0
    prev_consumer_usages = set()

    print("Debug mode: Press any button on controller...")
    print("Press Ctrl+C to exit.\n")

    try:
        while True:
            buf = gp.read(64, timeout_ms=5)
            if buf:
                buf = bytes(buf)
                if len(buf) >= 16 and buf[0] == REPORT_ID_GAMEPAD:
                    buttons = buf[1] | (buf[2] << 8)
                    hat = buf[3] & 0x0F

                    btns = 0
                    if buttons & (1 << 0):  btns |= XBUTTON_A
                    if buttons & (1 << 1):  btns |= XBUTTON_B
                    if buttons & (1 << 3):  btns |= XBUTTON_X
                    if buttons & (1 << 4):  btns |= XBUTTON_Y
                    if buttons & (1 << 6):  btns |= XBUTTON_LB
                    if buttons & (1 << 7):  btns |= XBUTTON_RB
                    if buttons & (1 << 13): btns |= XBUTTON_L3
                    if buttons & (1 << 14): btns |= XBUTTON_R3

                    dpad_names = [
                        "UP", "UP+RIGHT", "RIGHT", "RIGHT+DOWN",
                        "DOWN", "DOWN+LEFT", "LEFT", "LEFT+UP",
                    ]
                    dpad = dpad_names[hat] if hat < 8 else "?"

                    lx = struct.unpack_from("<H", buf, 4)[0]
                    ly = struct.unpack_from("<H", buf, 6)[0]
                    rx = struct.unpack_from("<H", buf, 8)[0]
                    ry = struct.unpack_from("<H", buf, 10)[0]
                    lt = struct.unpack_from("<H", buf, 12)[0]
                    rt = struct.unpack_from("<H", buf, 14)[0]

                    if btns != prev_gamepad_btns or hat != 8:
                        prev_gamepad_btns = btns
                        btn_names = [name for bit, name in XBOX_BUTTON_NAMES if btns & bit]
                        print(
                            f"[Col01] btns=0x{btns:04X} ({' '.join(btn_names) or 'none'}), "
                            f"hat={hat} ({dpad}), "
                            f"LX={lx} LY={ly} RX={rx} RY={ry} LT={lt} RT={rt}"
                        )

            buf = cs.read(64, timeout_ms=5)
            if buf:
                buf = bytes(buf)
                if len(buf) >= 7 and buf[0] == REPORT_ID_CONSUMER:
                    curr_usages = set()
                    for i in range(3):
                        u = buf[1 + i * 2] | (buf[2 + i * 2] << 8)
                        if u:
                            curr_usages.add(u)

                    if curr_usages != prev_consumer_usages:
                        prev_consumer_usages = curr_usages
                        usage_names = [
                            f"0x{u:04X}({CONSUMER_USAGE_NAMES.get(u, 'unknown')})"
                            for u in curr_usages
                        ]
                        print(f"[Col03] usages: {', '.join(usage_names) or 'none'}")

    except KeyboardInterrupt:
        pass
    finally:
        gp.close()
        cs.close()


# ============================================================
# Debug: Vibration/LED Test
# ============================================================
def debug_output() -> None:
    """Debug mode: interactive vibration and LED tester."""
    hid_mod = _require_hid()
    gamepad_path = find_path(0x0001, 0x0005)
    if not gamepad_path:
        print("Gamepad interface (Col01) not found. Is controller connected?")
        sys.exit(1)

    dev = hid_mod.device()
    dev.open_path(gamepad_path)

    print("Debug mode: Output command tester")
    print("Press Ctrl+C to exit.\n")

    try:
        while True:
            print("--- Vibration (Rumble, cmd=0x02) ---")
            print("  1  Left motor (large) pulse, full intensity")
            print("  2  Right motor (small) pulse, full intensity")
            print("  3  Both motors pulse, full intensity")
            print("  4  Stop all motors")
            print("  5  Left motor timed 1s")
            print("  6  Right motor timed 1s")
            print("  7  Both motors timed 1s")
            print("--- LED (cmd=0x01) ---")
            print("  r  Red LED on")
            print("  g  Green LED on")
            print("  b  Blue LED on")
            print("  w  White (R+G+B)")
            print("  h  HOME LED on")
            print("  c  Consumer area LED on")
            print("  o  All LED off")
            choice = input("Select command: ").strip()
            if not choice:
                continue

            cmd_char = choice[0]
            cmd = None

            if cmd_char == '1':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x01, 0xFF, 0x00, 0, 0, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '2':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x04, 0, 0, 0xFF, 0x00, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '3':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x05, 0xFF, 0x00, 0xFF, 0x00, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '4':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '5':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x01, 0xFF, 0x04, 0, 0, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '6':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x04, 0, 0, 0xFF, 0x04, 0, 0, 0, 0, 0, 0])
            elif cmd_char == '7':
                cmd = bytes([REPORT_ID_OUTPUT, 0x02, 0x05, 0xFF, 0x04, 0xFF, 0x04, 0, 0, 0, 0, 0, 0])
            elif cmd_char == 'r':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0x01, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            elif cmd_char == 'g':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0, 0, 0x01, 0xFF, 0, 0, 0, 0, 0, 0, 0])
            elif cmd_char == 'b':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0, 0, 0, 0, 0x01, 0xFF, 0, 0, 0, 0, 0])
            elif cmd_char == 'w':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0x01, 0xFF, 0x01, 0xFF, 0x01, 0xFF, 0, 0, 0, 0, 0])
            elif cmd_char == 'h':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0, 0, 0, 0, 0, 0, 0x01, 0xFF, 0, 0, 0])
            elif cmd_char == 'c':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0xFF, 0])
            elif cmd_char == 'o':
                cmd = bytes([REPORT_ID_OUTPUT, 0x01, 0x02, 0x00, 0x02, 0x00, 0x02, 0x00, 0x02, 0x00, 0x02, 0x00, 0])
            else:
                print("Unknown command")
                continue

            print(f"Sending: {' '.join(f'{b:02X}' for b in cmd)}")
            dev.write(cmd)
            print()

    except KeyboardInterrupt:
        pass
    finally:
        dev.close()


# ============================================================
# CLI Help
# ============================================================
def print_usage():
    print(
        f"OBOX Bluetooth Controller -> ViGEmBus Xbox360 (Python v{APP_VERSION})\n"
        "\n"
        "Usage:\n"
        "  obox_middleware.py                     Run in CLI mode (default)\n"
        "  obox_middleware.py --cli               Run in CLI mode (explicit)\n"
        "  obox_middleware.py --no-deadzone       Disable joystick deadzone (ADC jitter filter active)\n"
        "  obox_middleware.py --hidhide-status    Show HidHide configuration (direct IOCTL)\n"
        "  obox_middleware.py --hidhide-enable    Configure HidHide now and exit\n"
        "  obox_middleware.py --hidhide-disable   Remove OBOX devices from HidHide blacklist\n"
        "  obox_middleware.py --debug-keys        Debug: real-time key input\n"
        "  obox_middleware.py --debug-output      Debug: vibration/LED test\n"
        "  obox_middleware.py -h, --help          Show this help"
    )


# ============================================================
# Main Session Loop (matching Rust's driver::run_session)
# ============================================================
def run_session(gamepad, deadzone_enabled: bool = True) -> str:
    """Run one controller session. Returns disconnect reason string."""
    hid_mod = _require_hid()

    mac = get_mac_address()
    gamepad_path = find_path(0x0001, 0x0005)
    if not gamepad_path:
        raise RuntimeError("Controller not connected (Col01 gamepad interface not found)")

    consumer_path = find_path(0x000C, 0x0001)
    if not consumer_path:
        raise RuntimeError("Controller not connected (Col03 consumer interface not found)")

    state = ControllerState(deadzone_enabled=deadzone_enabled)
    rumble = RumbleHandler()

    output_dev = hid_mod.device()
    output_dev.open_path(gamepad_path)
    rumble.set_output_device(output_dev)
    rumble.start()

    watchdog = LinkWatchdog(gamepad_path)
    watchdog.start()

    gp_dev = hid_mod.device()
    gp_dev.open_path(gamepad_path)

    consumer_thread = ConsumerReader(consumer_path, state, debug=False)
    consumer_thread.start()

    output = OutputThread(gamepad, state)
    output.start()

    gamepad.register_notification(_make_rumble_callback(rumble))

    if mac:
        print(f"[Main] Controller connected (MAC: {mac}) -> virtual Xbox 360 active.")
    else:
        print("[Main] Controller connected -> virtual Xbox 360 active.")

    disconnect_reason = ""
    try:
        while True:
            try:
                data = gp_dev.read(64, timeout_ms=5)
                if data:
                    data = bytes(data)
                    if len(data) >= 16 and data[0] == REPORT_ID_GAMEPAD:
                        buttons = data[1] | (data[2] << 8)
                        hat = data[3] & 0x0F

                        btns = 0
                        if buttons & (1 << 0):  btns |= XBUTTON_A
                        if buttons & (1 << 1):  btns |= XBUTTON_B
                        if buttons & (1 << 3):  btns |= XBUTTON_X
                        if buttons & (1 << 4):  btns |= XBUTTON_Y
                        if buttons & (1 << 6):  btns |= XBUTTON_LB
                        if buttons & (1 << 7):  btns |= XBUTTON_RB
                        if buttons & (1 << 13): btns |= XBUTTON_L3
                        if buttons & (1 << 14): btns |= XBUTTON_R3

                        dpad = 0
                        if hat == 0: dpad = XBUTTON_UP
                        elif hat == 1: dpad = XBUTTON_UP | XBUTTON_RIGHT
                        elif hat == 2: dpad = XBUTTON_RIGHT
                        elif hat == 3: dpad = XBUTTON_RIGHT | XBUTTON_DOWN
                        elif hat == 4: dpad = XBUTTON_DOWN
                        elif hat == 5: dpad = XBUTTON_DOWN | XBUTTON_LEFT
                        elif hat == 6: dpad = XBUTTON_LEFT
                        elif hat == 7: dpad = XBUTTON_LEFT | XBUTTON_UP

                        btns |= dpad

                        lx_raw = struct.unpack_from("<H", data, 4)[0]
                        ly_raw = struct.unpack_from("<H", data, 6)[0]
                        rx_raw = struct.unpack_from("<H", data, 8)[0]
                        ry_raw = struct.unpack_from("<H", data, 10)[0]
                        lt_raw = struct.unpack_from("<H", data, 12)[0]
                        rt_raw = struct.unpack_from("<H", data, 14)[0]

                        state.update(
                            gamepad_buttons=btns,
                            lt=apply_trigger_deadzone(lt_raw),
                            rt=apply_trigger_deadzone(rt_raw),
                            thumb_lx_raw=lx_raw, thumb_ly_raw=ly_raw,
                            thumb_rx_raw=rx_raw, thumb_ry_raw=ry_raw,
                        )
            except Exception as e:
                disconnect_reason = f"Col01 read error: {e}"
                break

            # Yield GIL so ViGEmBus notification callback thread can execute.
            time.sleep(0.001)

            if not consumer_thread.is_alive():
                disconnect_reason = "Col03 (consumer) thread died"
                break

            if watchdog.failed_reason is not None:
                disconnect_reason = watchdog.failed_reason
                break

    except KeyboardInterrupt:
        disconnect_reason = "User interrupt"
    finally:
        output.running = False
        consumer_thread.running = False
        output.join(timeout=2.0)
        consumer_thread.join(timeout=2.0)

        if disconnect_reason == "User interrupt":
            rumble._stop_event.set()
            os._exit(0)

        rumble.stop()
        watchdog.stop()

        def _close_devices():
            for dev in (gp_dev, output_dev):
                try:
                    dev.close()
                except Exception:
                    pass

        closer = threading.Thread(target=_close_devices, daemon=True)
        closer.start()
        closer.join(timeout=1.0)

    return disconnect_reason


def _make_rumble_callback(rumble_handler):
    def callback(client, target, large_motor, small_motor, led_number, user_data):
        rumble_handler.handle(large_motor, small_motor)
    return callback


# ============================================================
# Entry Point
# ============================================================
def main():
    parser = argparse.ArgumentParser(
        description="OBOX Bluetooth Controller -> ViGEmBus Xbox360",
        add_help=False,
    )
    parser.add_argument("--cli", action="store_true", help="Run in CLI mode (default)")
    parser.add_argument("--no-deadzone", action="store_true", help="Disable joystick deadzone")
    parser.add_argument("-h", "--help", action="store_true", help="Show help")
    parser.add_argument("--hidhide-status", action="store_true", help="Show HidHide configuration")
    parser.add_argument("--hidhide-enable", action="store_true", help="Configure HidHide now and exit")
    parser.add_argument("--hidhide-disable", action="store_true", help="Remove OBOX from HidHide blacklist")
    parser.add_argument("--debug-keys", action="store_true", help="Debug: real-time key input")
    parser.add_argument("--debug-output", action="store_true", help="Debug: vibration/LED test")
    args = parser.parse_args()

    if args.help:
        print_usage()
        return

    if args.hidhide_status:
        cmd_hidhide_status()
        return

    if args.hidhide_enable:
        cmd_hidhide_enable()
        return

    if args.hidhide_disable:
        cmd_hidhide_disable()
        return

    if args.debug_keys:
        debug_keys()
        return

    if args.debug_output:
        debug_output()
        return

    if not check_single_instance():
        print("Another OBOX controller driver instance is already running.", file=sys.stderr)
        sys.exit(1)

    _require_hid()
    vg_mod = _require_vgamepad()

    print(f"OBOX Bluetooth Controller -> ViGEmBus Xbox360 (Python v{APP_VERSION})")
    print("=" * 57)
    print("[ViGEm] Connected to ViGEmBus driver")

    deadzone_enabled = not args.no_deadzone
    if deadzone_enabled:
        print("[Config] Joystick deadzone: ON (radial 2D, rescaling)")
    else:
        print("[Config] Joystick deadzone: OFF (ADC jitter filter only)")
    print()

    hh_installed = True
    hh_retry_needed = False
    try:
        outcome = hidhide_ensure_configured(attempt_reenable=True)
        print_hidhide_outcome(outcome)
    except HidHideError as e:
        if e.kind == "not_installed":
            hh_installed = False
            print("[HidHide] Not installed — continuing without HidHide.", file=sys.stderr)
        else:
            hh_retry_needed = True
            print(f"[HidHide] WARN: {e}", file=sys.stderr)
            print("[HidHide] Will retry automatically...", file=sys.stderr)
    print()

    notifier = DeviceArrivalNotifier()
    waiting_printed = False
    last_hh_retry = time.monotonic()

    try:
        while True:
            seen_gen = notifier.generation()

            if hh_installed and hh_retry_needed and (time.monotonic() - last_hh_retry) >= 3.0:
                last_hh_retry = time.monotonic()
                try:
                    outcome = hidhide_ensure_configured(attempt_reenable=True)
                    hh_retry_needed = False
                    print()
                    print_hidhide_outcome(outcome)
                except HidHideError as e:
                    if e.kind == "not_installed":
                        hh_installed = False
                        hh_retry_needed = False

            hid_ready = False
            if is_obox_present():
                if hh_installed:
                    try:
                        outcome = hidhide_ensure_configured(attempt_reenable=True)
                        hh_retry_needed = False
                        if (
                            outcome.app_updated
                            or outcome.cloak_turned_on
                            or outcome.newly_hidden
                            or outcome.inverse_mode
                        ):
                            if waiting_printed:
                                print()
                                waiting_printed = False
                            print_hidhide_outcome(outcome)
                    except HidHideError as e:
                        if e.kind == "not_installed":
                            hh_installed = False
                            hh_retry_needed = False
                        else:
                            if not hh_retry_needed:
                                print(f"\n[HidHide] WARN: {e}", file=sys.stderr)
                            hh_retry_needed = True

                hid_ready = bool(find_path(0x0001, 0x0005) and find_path(0x000C, 0x0001))

            if hid_ready:
                if waiting_printed:
                    print("\r[Main] Controller detected.                              ")
                    waiting_printed = False
                gamepad = None
                try:
                    gamepad = vg_mod.VX360Gamepad()
                    reason = run_session(gamepad, deadzone_enabled=deadzone_enabled)
                    if reason == "User interrupt":
                        print("\n[Main] Session ended by user, exiting.")
                        break
                    print(f"[Main] Controller disconnected: {reason}", file=sys.stderr)
                except Exception as e:
                    print(f"[Main] Session error: {e}", file=sys.stderr)
                finally:
                    if gamepad is not None:
                        try:
                            gamepad.unregister_notification()
                        except Exception:
                            pass
                        gamepad = None
                        gc.collect()
                print("[Main] Waiting for controller reconnect...")
                after_gen = notifier.generation()
                notifier.wait_since(after_gen, 1.0)
            else:
                if not waiting_printed:
                    print("[Main] Waiting for OBOX controller to connect...", end="", flush=True)
                    waiting_printed = True
                notifier.wait_since(seen_gen, 3.0)
    except KeyboardInterrupt:
        print("\n[Main] Interrupted by user, exiting.")

    os._exit(0)


if __name__ == "__main__":
    main()
