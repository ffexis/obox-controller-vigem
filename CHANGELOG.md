# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [2.0.1] - 2027-01-01

### Added

- **Python middleware aligned with direct HidHide IOCTL and `WM_DEVICECHANGE`** — `python/obox_middleware.py` now talks directly to `\\.\HidHide` via `ctypes`/`DeviceIoControl` (no `HidHideCLI.exe` subprocesses), detects HID arrival via `WM_DEVICECHANGE`, dynamically hides non-keyboard OBOX collections (`Col01`/`Col02`/`Col03`, excluding `Col04`), drops the unused `pynput` dependency, and reports `APP_VERSION = "2.0.1"`. This landed on `main` (`9c37f68`) immediately after the `v2.0.0` tag was created; `v2.0.1` is the first tag to include it.

### Fixed (Release & Packaging)

- **Release archive now bundles `LICENSE`** — `obox-controller-driver-v2.0.1.zip` contains `obox-controller-driver.exe`, `obox-controller-cli.exe`, and `LICENSE` (the `v2.0.0` archive omitted `LICENSE`, which MITNC-1.0 requires in all copies).
- **Complete v2.0.0 release disclosures** — documented the MIT → MITNC-1.0 relicensing under `[2.0.0]`, qualified the HidHide "no Administrator privileges" claim (IOCTL configuration vs. elevated `DIF_PROPERTYCHANGE` soft-restart), and softened the absolute "never lock out" wording regarding HidHide's single-handle exclusive lock.

## [2.0.0] - 2027-01-01

### Breaking Changes

- **Split into dedicated Tray and CLI binaries** — `obox-controller-driver.exe` is now a pure Windows GUI subsystem (`windows_subsystem = "windows"`) tray application with zero console flash and no `FreeConsole()` / `GetConsoleProcessList()` heuristics; all CLI usage (`--cli`, `--no-deadzone`, `--hidhide-status`, `--hidhide-enable`, `--hidhide-disable`, `--debug-keys`, `--debug-output`, `--help`) has moved to a dedicated console binary `obox-controller-cli.exe` (both share core logic via `src/lib.rs` and the same single-instance mutex)

### Added

- **Direct `\\.\HidHide` IOCTL integration** — replaced spawning `HidHideCLI.exe` with direct Win32 `DeviceIoControl` calls (`IOCTL_GET/SET_WHITELIST`, `BLACKLIST`, `ACTIVE`, `WLINVERSE`) and `CfgMgr32` (`CM_Get_Device_ID_ListW`) device enumeration (inspired by `grayver/mi-vigem`): IOCTL configuration requires no Administrator privileges, zero child processes, ~1 ms round-trip, and RAII `CloseHandle` immediately after each operation plus retry on `ERROR_ACCESS_DENIED` to minimize contention with `HidHideClient` or `mi-vigem` over HidHide's exclusive handle (the SetupAPI `DIF_PROPERTYCHANGE` soft-restart step itself still requires elevation; non-elevated runs fall back cleanly and apply fully after reconnecting the controller)
- **Event-driven HID arrival detection (`WM_DEVICECHANGE`)** — a dedicated message-only watcher thread subscribes to `GUID_DEVINTERFACE_HID` arrival events so newly paired or reconnected Bluetooth controllers wake the driver in milliseconds instead of waiting up to 3 seconds
- **Dynamic HidHide binding on controller arrival** — hides all non-keyboard OBOX HID collections (`Col01`/`Col02`/`Col03`, excluding `Col04` keyboard) immediately before opening the controller or plugging in ViGEmBus, attempts SetupAPI `DIF_PROPERTYCHANGE` soft-restart on newly hidden devices (gracefully falling back when non-elevated), checks `IOCTL_GET_WLINVERSE` inverse mode, retries on transient `ERROR_ACCESS_DENIED` handle locks, and surfaces HidHide warnings via tray notifications instead of swallowing them silently
- **`--hidhide-enable` CLI subcommand** — configure HidHide once and exit (useful for scripts and automation)

### Fixed

- **Newly Bluetooth-paired controllers were not hidden by HidHide** — previously `hidhide::ensure_enabled()` ran only once at process startup, so controllers paired after startup were never added to HidHide until restarting the driver and reconnecting
- **Intermittent silent HidHide configuration failures** — fixed exclusive-lock sensitivity and silent failure swallowing in tray mode; `--hidhide-disable` now also cleans up OBOX blacklist entries even when the controller is disconnected
- **Temporary duplicate default icon on tray notifications** — `send_toast()` previously created a temporary window and called `NIM_ADD`/`NIM_DELETE` with `IDI_APPLICATION`; notifications now reuse the main tray icon directly via `NIM_MODIFY` (`NIF_INFO` + `NIIF_USER | NIIF_LARGE_ICON` + `hBalloonIcon`) using the embedded joystick icon
- **Opening the tray menu swallowed notifications** — removed the early drop when the tray menu was open; because the tray icon thread and popup menu thread are decoupled, notifications now display immediately even while the menu is open
- **Clean tray icon removal on exit** — clicking `Exit` now cleanly removes the tray icon (`NIM_DELETE`) and joins the driver thread to unplug the virtual Xbox 360 controller

### Changed

- **Replaced `tray-icon`, `winit`, and `ico` with native Win32 `Shell_NotifyIconW`** — handles `TaskbarCreated` Explorer restarts, diffed tooltip updates, and embedded `.ico` decoding directly (`muda` retained for menus), cutting `obox-controller-driver.exe` release size nearly in half (~651 KB)
- **Relicensed from MIT to MITNC-1.0 (`LicenseRef-MITNC-1.0`)** — source-available license with an explicit exclusion of Anthropic/Claude and mandatory notice/license flow-down (`f3735f6`); not an OSI-approved license, and redistributors must bundle `LICENSE`

## [1.2.0] - 2026-10-28

### Added

- **Tray menu: `Block PrintScreen Key` toggle** — a checkable menu item that reads and writes `HKCU\Control Panel\Keyboard\PrintScreenKeyForSnippingEnabled`, so the PrintScreen key can be freed from the Windows Snipping Tool without leaving the tray. The check state follows the registry, including changes made from Windows Settings
- **Live tray menu content** — while the menu is open, connection status, MAC address, deadzone state and the LED submenu's enabled state are refreshed from the driver (~100 ms) instead of being frozen at pop-up time

### Fixed

- **Tray menu froze together with the whole taskbar** — the popup menu's modal loop (`TrackPopupMenu`) was running on winit's event-loop thread. winit registers its message-target window with `RIDEV_DEVNOTIFY`, so a controller connecting/disconnecting made it continuously post wake-up messages to that thread; inside the modal loop those posted messages are consumed endlessly, which starves hardware mouse input and `WM_TIMER` (diagnosed from a message-timing log showing `WM_TIMER` stopping at the first `WM_DEVICECHANGE`). The menu is now built, owned and pumped by a **dedicated menu thread** with a plain Win32 message loop, so the winit thread is no longer blocked and input is no longer starved
- **Tray menu could not be dismissed by clicking outside** — the notify-icon owner window supplied by `tray-icon` is invisible, so Windows never treats the popup as a real foreground menu; the menu's modal loop never returned and its mouse capture blocked the taskbar. The menu now uses its own visible, activatable host window, posts `WM_NULL` after `TrackPopupMenu` (the standard notification-icon menu pattern), and a watcher closes it when the foreground window changes
- **Tray tooltip no longer spams `Shell_NotifyIcon`** — the tooltip is now updated only when the connection state or MAC actually changes; previously every idle event-loop tick issued a synchronous `Shell_NotifyIconW(NIM_MODIFY)` call to Explorer

### Changed

- **Menu status wording** — the not-connected state now reads `Status: Waiting for connection` instead of `Status: Connecting...`
- **Source comments translated to English** (`src/main.rs`, `src/tray.rs`, `src/hidhide.rs`)

## [1.1.2] - 2026-10-03

### Fixed

- **Silent exit when ViGEmBus is not installed** — both implementations now detect a missing ViGEmBus driver and show a clear, actionable prompt (with the download link) instead of terminating silently:
  - **Rust**: ViGEmBus is probed before anything else runs; on failure the reason is printed to stderr and, on Windows, raised in a message box. Previously a double-clicked build only flashed its console window and vanished, leaving the user with no explanation
  - **Python**: `vgamepad` connects to ViGEmBus at import time and raises a plain `Exception` (not `ImportError`) when the driver is missing, which escaped the import guard and killed the process silently. It is now caught and reported via a console message plus a Windows message box

## [1.1.1] - 2026-08-22

### Fixed

- **Tray menu lag when disconnected**: driver thread now releases the `connection_status` lock before the 3s reconnection sleep, eliminating lock contention with the UI thread; UI thread additionally uses `try_lock()` as a secondary defense so the message pump can never block
- **Tray icon tooltip**: added a base tooltip on creation (fixes blank tooltip box) and dynamic hover text reflecting connection state ("Connected (MAC)" / "Waiting for controller...")

## [1.1.0] - 2026-08-16

### Added

- **Link Watchdog** — detects a controller powered off without a graceful Bluetooth disconnect in ~1s instead of minutes. Windows keeps a "zombie" HID link alive for minutes on an idle connection; periodically probing the link with a no-op LED report (all zones `0x00`, no visual side effects, dedicated HID handle) forces the baseband to surface a write error as soon as the link is dead, which triggers the normal disconnect path (virtual gamepad unplugged + tray notification)
- **Bounded thread joins (Rust)** — session teardown joins rumble-heartbeat / consumer / watchdog threads with a 2s timeout, so final writes blocked on a dead link can no longer stall the reconnect loop

### Fixed

- **Rust tray mode crashed on double-click launch** (regression in 1.0.4): after `FreeConsole()`, `println!` on the invalid stdout handle panicked and aborted the whole process once a controller connected. Session-thread logging now goes through a panic-free `log_e!` macro that ignores write errors
- **Python: virtual Xbox360 was never unplugged** — `VX360Gamepad` was created once outside the session loop with no teardown; now created per-session and deterministically unplugged (via destructor after dropping the last reference) on every session end/error
- **Python: rumble stop command could block teardown** for seconds on a dead link; now sent from a daemon thread with a 1s bound

## [1.0.4] - 2026-07-28

### Added

- **Radial 2D Deadzone** — replaced per-axis linear deadzone with vector-based radial deadzone algorithm, eliminating non-linear diagonal behavior
- **ADC Jitter Filter** — new `JITTER_TOLERANCE` (64) suppresses sub-threshold stick noise, always active regardless of deadzone setting
- **`--no-deadzone` CLI Flag** — disables deadzone filtering while keeping ADC jitter filter active
- **Tray Menu Deadzone Toggle** — clickable "Deadzone: ON/OFF" item in tray menu for runtime switching (tray mode only)

### Fixed

- CLI mode now waits for physical controller to be confirmed connected before registering virtual Xbox360 gamepad with ViGEmBus (previously registered an idle virtual device when no OBOX was paired)

### Changed

- `ControllerState` now holds `Arc<AtomicBool>` for deadzone flag, enabling runtime toggle in tray mode
- Updated CLI/tray version display to v1.0.4
- Updated help text with new `--no-deadzone` option and deadzone/jitter filter features

## [1.0.3] - 2026-07-26

### Fixed

- Fixed tray status showing "Connected" at startup when controller is not actually connected
- Connection status is now only set to Connected after virtual gamepad is fully established
- LED Control menu is now greyed out (disabled) when controller is not connected

### Changed

- Renamed tray status "Reconnecting..." to "Connecting..."
- Simplified notification text: "Connected successfully!" → "Connected"
- Updated CLI version display to v1.0.3

## [1.0.2] - 2026-07-25

### Fixed

- Fixed critical button mapping error: entire Col01 report parsing was off by one byte (buttons read from wrong offset, hat/sticks/triggers all shifted)
- Button bitmap now correctly read as 16-bit LE from bytes[1-2], hat from byte[3], sticks from bytes[4-11], triggers from bytes[12-15]
- Added missing L3/R3 (stick click) button support

### Changed

- Replaced single-shot rumble forwarding with persistent heartbeat thread model (producer-consumer)
- ViGEmBus notification callback now only updates shared state; heartbeat thread sends pulse commands at ~30ms intervals while active
- Properly bridges XInput state-machine rumble to OBOX pulse-mode hardware requirement
- Long/sustained vibrations now work correctly (previously only a single pulse was sent)

## [1.0.1] - 2026-07-25

### Fixed

- Fixed LED control mapping: HOME LED and Consumer Area LED were swapped in both tray mode and CLI debug mode
- HOME LED now correctly uses byte offset 8-9
- Consumer Area LED now correctly uses byte offset 10-11

## [1.0.0] - 2026-07-25

### Added

- **System Tray Mode** — runs in background with tray icon, shows connection status/MAC address, and LED control menu
- **Windows Notifications** — shows "Waiting for connection", "Connected successfully!", and "Disconnected"
- **LED Control Menu** — RGB status LED (Red/Green/Blue ON/OFF), Consumer Area LED (ON/OFF), HOME button LED (ON/OFF)
- **CLI/Tray Auto-detection** — uses `GetConsoleProcessList` to automatically select mode based on launch method
- **Single Instance Protection** — prevents multiple instances from running simultaneously using named mutex
- **LED Control** — HID Output Report 0xB3 with command 0x01 for LED brightness control

### Changed

- Updated README with tray mode documentation and acknowledgments for open-source components

### Dependencies

- Added `tray-icon`, `winit`, `muda`, `winres`, `windows` crates for system tray and Windows API integration
