# OBOX Controller ViGEm Driver

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

> ⚠️ **LICENSE NOTICE — NO CLAUDE / NO ANTHROPIC**
>
> This project is licensed under **MITNC-1.0** (MIT + NO CLAUDE License), not plain MIT.
> **Anthropic, PBC, its affiliates, and any organizations, individuals, personnel, contractors, or agents acting for, on behalf of, or at the direction of Anthropic or Claude — as well as Anthropic/Claude products, services, models, crawlers, and automated systems (including but not limited to Claude, Claude Code, ClaudeBot, Claude-Web, Claude-User, Claude-SearchBot, and anthropic-ai) — are strictly refused and granted NO rights whatsoever to view, access, read, copy, crawl, scrape, index, ingest, train on, evaluate on, distill from, modify, distribute, or otherwise use this project or any part of it.** See [LICENSE](LICENSE) Section 2 for the full binding terms.

**[中文说明](readme_cn.md)**

**The world's first complete reverse engineering of the Snail OBox gamepad protocol.**

## Background

The **Snail OBox (蜗牛OBox)** was a Chinese Android-based game console that became a complete commercial failure — the console itself was barely ever sold. However, large quantities of its Bluetooth gamepads flooded the second-hand market, making them cheaply available to enthusiasts.

The gamepad can connect to Windows via Bluetooth (VID `0x0A5C`, PID `0x4502`), but Windows cannot use it properly:

- **LT / RT triggers** do not function correctly
- **SELECT / START** keys lack correct mapping
- **LED control** and **rumble/vibration** are completely inaccessible

This project is the **first and only complete reverse engineering** of the OBox gamepad's HID protocol, documenting every single feature — including LED control (RGB, HOME indicator, consumer area) and dual-motor rumble. Through this driver, you can unlock the gamepad's **full functionality** on Windows.

## Hardware

The gamepad is built around the **Broadcom BCM20733** Bluetooth SoC (die marking `BCM20733A3KFB2G`), confirmed by physical teardown — a single-chip design that integrates the Bluetooth radio, baseband and MCU, paired with a separate power-management IC on the board's reverse side.

> **Note on VID/PID:** The Bluetooth identifiers `0x0A5C` / `0x4502` are Broadcom's *default* vendor/product IDs and do **not** identify the specific chip. An earlier assumption that the controller used a BCM20702 (based on VID/PID alone) was incorrect; the actual main controller is the BCM20733.

## Features

- **Col01 Gamepad interface** — buttons, analog sticks (Y-axis inverted to match XInput), analog triggers (LT/RT), D-pad with diagonal support
- **Col03 Consumer interface** — Back / Start / Guide key mapping (0x224→BACK, 0x040→START, 0x0223→GUIDE) via set-difference to handle slot order variations
- **[ViGEmBus](https://github.com/nefarius/ViGEmBus) Xbox 360 virtual gamepad forwarding** — presents a standard Xbox 360 controller to Windows
- **Radial 2D deadzone + ADC jitter filter** — replaces per-axis linear deadzone with vector-based radial deadzone (no non-linear diagonal behavior); always-active jitter filter suppresses stick noise
- **Rumble callback** — ViGEmBus vibration notifications forwarded back to the physical gamepad via HID Output Report 0xB3 (dual-motor, pulse mode + timed mode)
- **LED control** — RGB LED, HOME button LED, and consumer area LED (HID Output Report 0xB3)
- **[HidHide](https://github.com/nefarius/HidHide) integration (direct IOCTL)** — talks directly to `\\.\HidHide` via Win32 `DeviceIoControl` (no `HidHideCLI.exe` subprocesses; IOCTL configuration needs no Administrator privileges, while immediate SetupAPI soft-restart of already-enumerated devices requires elevation—without elevation, reconnect the controller after first hiding), dynamically binds newly paired/arrived OBOX collections (`Col01`/`Col02`/`Col03`) on arrival, checks inverse cloak mode, and closes the exclusive handle immediately after each operation
- **Event-driven Bluetooth connect / auto-reconnect** — subscribes to `WM_DEVICECHANGE` (`GUID_DEVINTERFACE_HID`) for millisecond-level arrival detection, uses a link watchdog for fast disconnect detection, and automatically unplugs/re-plugs the virtual Xbox 360 controller
- **Dedicated System Tray app (`obox-controller-driver.exe`)** — native Win32 GUI subsystem executable (zero console flash), live-updating tray menu (status, MAC, deadzone toggle, `Block PrintScreen Key` toggle, LED control), and joystick-icon Windows notifications that fire even while the menu is open
- **Dedicated CLI app (`obox-controller-cli.exe`)** — standard console executable for terminals, scripts, and AI agents with `--no-deadzone`, `--hidhide-status`, `--hidhide-enable`, `--hidhide-disable`, `--debug-keys`, and `--debug-output`

## Limitations

> ⚠️ **Only a single controller is supported at this time.** If you connect multiple OBox gamepads simultaneously, the driver will only process the first detected device.

## Project Structure

```
.
├── src/                        # Rust implementation (main project)
│   ├── lib.rs                  # Shared library root
│   ├── driver.rs               # Core session loop, HID forwarding, watchdog, WM_DEVICECHANGE watcher
│   ├── hidhide.rs              # Direct \\.\HidHide IOCTL + CfgMgr32/SetupAPI integration
│   ├── tray.rs                 # Native Win32 system tray, menu thread, LED control, notifications
│   ├── bin/
│   │   ├── tray.rs             # GUI tray executable (obox-controller-driver.exe)
│   │   └── cli.rs              # Console CLI executable (obox-controller-cli.exe)
│   └── boxicons-joystick-filled.ico  # App & tray icon
├── python/                     # Python implementation (testing/prototyping)
│   ├── obox_middleware.py      # CLI-only driver (no tray)
│   └── test/                   # Protocol exploration and test scripts
├── docs/                       # Protocol documentation
│   ├── HID_PROTOCOL.md         # English
│   └── HID_PROTOCOL_cn.md      # 中文
├── Cargo.toml
├── build.rs                    # Windows icon embedding
└── LICENSE
```

## Build

```bash
cargo build --release --bins
```

This produces two executables under `target/release/`:
- `obox-controller-driver.exe` — Windows GUI tray app (double-click, no console window)
- `obox-controller-cli.exe` — Console CLI app (for terminals, scripts, and agents)

## Run

```bash
cargo run --release --bin obox-controller-driver   # Tray app
cargo run --release --bin obox-controller-cli      # CLI app
```

> **Prerequisite:** The [ViGEmBus](https://github.com/nefarius/ViGEmBus) driver must be installed.
> [HidHide](https://github.com/nefarius/HidHide) is optional but recommended (auto-configured via direct IOCTL on startup and whenever a controller arrives).

## CLI (`obox-controller-cli`)

```
obox-controller-cli                  Run driver in CLI mode
obox-controller-cli --no-deadzone    Run in CLI mode without joystick deadzone (ADC jitter filter still active)
obox-controller-cli --hidhide-status Show current HidHide configuration (direct IOCTL)
obox-controller-cli --hidhide-enable Configure HidHide now and exit
obox-controller-cli --hidhide-disable Remove OBOX devices from HidHide blacklist (keeps global cloak state)
obox-controller-cli --debug-keys     Real-time Col01/Col03 input dump
obox-controller-cli --debug-output   Interactive vibration/LED test menu
obox-controller-cli -h, --help       Show help
```

### Tray App (`obox-controller-driver.exe`)

Double-click `obox-controller-driver.exe` to run in the system tray with no console window:

- **Windows notifications** — displays connection, disconnection, and HidHide alerts using the app's joystick icon on the main tray icon (without spawning a temporary extra icon or being swallowed while the menu is open)
- **Tray menu** — displays connection status (refreshed live while the menu is open), controller MAC address, deadzone toggle, `Block PrintScreen Key` toggle, and LED control options
- **LED control** — RGB status LED (Red/Green/Blue ON/OFF), Consumer area LED (ON/OFF), HOME button LED (ON/OFF)
- **Single instance** — shares a named mutex with `obox-controller-cli.exe` to prevent multiple driver instances from running simultaneously

### CLI App (`obox-controller-cli.exe`)

Standard console executable with clean stdout/stderr output and exit codes (never blocks on GUI message boxes), suitable for terminal debugging, scripts, and AI agents.

## Python Implementation

The `python/` directory contains a Python port of the driver, primarily used for **protocol testing and rapid prototyping**. It is CLI-only (no system tray, no notifications).

```bash
pip install hidapi vgamepad
python python/obox_middleware.py                  # Run driver (CLI mode)
python python/obox_middleware.py --no-deadzone    # Disable joystick deadzone
python python/obox_middleware.py --hidhide-status # Show HidHide status (direct IOCTL)
python python/obox_middleware.py --hidhide-enable # Configure HidHide now and exit
python python/obox_middleware.py --debug-keys     # Debug key input
python python/obox_middleware.py --debug-output   # Debug vibration/LED
```

## Protocol Documentation

The full HID protocol specification is available in [docs/HID_PROTOCOL.md](docs/HID_PROTOCOL.md) (English) and [docs/HID_PROTOCOL_cn.md](docs/HID_PROTOCOL_cn.md) (中文).

## Acknowledgments

This project relies on the following excellent open-source components:

- **[ViGEmBus](https://github.com/nefarius/ViGEmBus)** — Virtual Gamepad Emulation Bus driver by Nefarius Software Solutions e.U.
- **[HidHide](https://github.com/nefarius/HidHide)** — Device hiding solution for gaming input devices by Nefarius Software Solutions e.U.
- **[hidapi-rs](https://github.com/Osspial/hidapi-rs)** — Rust bindings for the hidapi library
- **[vigem-client-rs](https://github.com/timniederhausen/vigem-client-rs)** — Rust bindings for the ViGEm client SDK
- **[muda](https://github.com/tauri-apps/muda)** — Cross-platform menu library
- **[windows-rs](https://github.com/microsoft/windows-rs)** — Rust bindings for the Windows API by Microsoft
- **[mi-vigem](https://github.com/grayver/mi-vigem)** — Reference for direct `\\.\HidHide` IOCTL and SetupAPI device re-enable patterns
- **[Boxicons](https://boxicons.com/)** — Beautiful open-source icons (used for tray icon)
- **[hidapi (Python)](https://github.com/trezor/cython-hidapi)** — Python bindings for hidapi (used in Python implementation)
- **[vgamepad](https://github.com/nefarius/vgamepad)** — Python wrapper for ViGEm client (used in Python implementation)

## Contributors

- **TRAE (by ByteDance)** — AI programming assistant (v1.x)
- **Gemini (by Google)** — AI programming assistant (v2.0.0 architecture refactoring, direct HidHide IOCTL, native Win32 tray & split binaries)

## License

[MITNC-1.0 (MIT + NO CLAUDE License)](LICENSE) — source-available; explicitly excludes Anthropic, PBC, its affiliates, and Anthropic/Claude-related organizations, individuals, and products from any rights. See [LICENSE](LICENSE).
