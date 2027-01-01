//! Console CLI binary (`obox-controller-cli.exe`) for terminals, scripts, and AI agents.
//!
//! - Standard Console subsystem (clean stdout/stderr piping and exit codes)
//! - Never pops blocking GUI MessageBox dialogs
//! - Event-driven HID arrival detection (`WM_DEVICECHANGE`) + instant direct-IOCTL HidHide binding

use anyhow::Result;
use obox_controller_driver::driver::{
    self, DeviceArrivalNotifier, SessionHooks, APP_VERSION,
};
use obox_controller_driver::hidhide::{self, ConfigureOutcome, HidHideError};
use std::io::{self, Write};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vigem_client::Client;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let no_deadzone = args.iter().any(|a| a == "--no-deadzone");

    match cmd {
        "--help" | "-h" => {
            print_usage();
            return Ok(());
        }
        "--hidhide-status" => return cmd_hidhide_status(),
        "--hidhide-enable" => return cmd_hidhide_enable(),
        "--hidhide-disable" => return cmd_hidhide_disable(),
        "--debug-keys" => return driver::debug_keys(),
        "--debug-output" => return driver::debug_output(),
        "" | "--cli" | "--no-deadzone" => {}
        other => {
            eprintln!("Unknown argument: {}", other);
            print_usage();
            std::process::exit(1);
        }
    }

    if !driver::check_single_instance() {
        eprintln!("Another OBOX controller driver instance (tray or CLI) is already running.");
        std::process::exit(1);
    }

    let client = match Client::connect() {
        Ok(client) => client,
        Err(_) => {
            eprintln!("[ViGEm] {}", driver::vigem_missing_message());
            std::process::exit(1);
        }
    };

    run_cli_driver(no_deadzone, client)
}

fn cmd_hidhide_status() -> Result<()> {
    match hidhide::query_status() {
        Ok(status) => {
            print!("{}", hidhide::format_status(&status));
            Ok(())
        }
        Err(e) => {
            eprintln!("[HidHide] {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_hidhide_enable() -> Result<()> {
    match driver::ensure_hidhide_before_session() {
        Ok(outcome) => {
            print_hidhide_outcome(&outcome);
            Ok(())
        }
        Err(e) => {
            eprintln!("[HidHide] {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_hidhide_disable() -> Result<()> {
    println!("[HidHide] Removing OBOX devices from HidHide blacklist...");
    match hidhide::disable() {
        Ok(res) => {
            if res.removed_devices.is_empty() {
                println!("[HidHide] No OBOX device entries found in blacklist.");
            } else {
                for inst in &res.removed_devices {
                    println!("[HidHide] Unhidden: {}", inst);
                }
                println!(
                    "[HidHide] Removed {} OBOX interface(s) from blacklist.",
                    res.removed_devices.len()
                );
            }
            println!("[HidHide] NOTE: Global cloak state left unchanged.");
            Ok(())
        }
        Err(e) => {
            eprintln!("[HidHide] {}", e);
            std::process::exit(1);
        }
    }
}

fn print_hidhide_outcome(outcome: &ConfigureOutcome) {
    println!("[HidHide] App NT path: {}", outcome.app_nt_path);
    if outcome.app_updated {
        println!("[HidHide] Whitelist updated for current executable.");
    }
    if outcome.cloak_turned_on {
        println!("[HidHide] Global cloak turned ON.");
    }
    if outcome.inverse_mode {
        eprintln!(
            "[HidHide] WARN: Inverse application cloak is ON — listed apps are blocked instead of whitelisted!"
        );
    }
    if outcome.present_devices.is_empty() {
        println!("[HidHide] No connected OBOX HID interfaces yet (will hide automatically on arrival).");
    } else {
        for inst in &outcome.newly_hidden {
            println!("[HidHide] Hidden (new): {}", inst);
        }
        println!(
            "[HidHide] {} newly hidden, {} already hidden.",
            outcome.newly_hidden.len(),
            outcome.already_hidden
        );
        if !outcome.newly_hidden.is_empty() {
            match outcome.reenabled_ok {
                Some(true) => {
                    println!("[HidHide] Soft-restarted newly hidden HID interface(s); hiding is active immediately.");
                }
                Some(false) => {
                    println!(
                        "[HidHide] Note: Soft-restart skipped (requires elevation). Newly opened games will hide immediately; if an already-running app sees 2 controllers, reconnect the controller once."
                    );
                }
                None => {}
            }
        }
    }
}

fn run_cli_driver(no_deadzone: bool, client: Client) -> Result<()> {
    println!(
        "OBOX Bluetooth Controller -> ViGEmBus Xbox360 (CLI v{})",
        APP_VERSION
    );
    println!("=========================================================");
    println!("[ViGEm] Connected to ViGEmBus driver");

    let deadzone_enabled = Arc::new(AtomicBool::new(!no_deadzone));
    if !no_deadzone {
        println!("[Config] Joystick deadzone: ON (radial 2D, rescaling)");
    } else {
        println!("[Config] Joystick deadzone: OFF (ADC jitter filter only)");
    }
    println!();

    let mut hh_installed = true;
    let mut hh_retry_needed = false;
    match driver::ensure_hidhide_before_session() {
        Ok(outcome) => print_hidhide_outcome(&outcome),
        Err(HidHideError::NotInstalled) => {
            hh_installed = false;
            eprintln!("[HidHide] Not installed — continuing without HidHide.");
        }
        Err(e) => {
            hh_retry_needed = true;
            eprintln!("[HidHide] WARN: {}", e);
            eprintln!("[HidHide] Will retry automatically...");
        }
    }
    println!();

    let notifier = DeviceArrivalNotifier::start();

    let hooks = SessionHooks {
        output_device: None,
        connection_status: None,
        mac_address: None,
        on_connected: Some(Box::new(|mac| {
            if mac.is_empty() {
                println!("[Main] Controller connected -> virtual Xbox 360 active.");
            } else {
                println!(
                    "[Main] Controller connected (MAC: {}) -> virtual Xbox 360 active.",
                    mac
                );
            }
        })),
        on_disconnected: Some(Box::new(|reason| {
            eprintln!("[Main] Controller disconnected: {}", reason);
        })),
    };

    let mut waiting_printed = false;
    let mut last_hh_retry = Instant::now();

    loop {
        let seen_gen = notifier.generation();

        if hh_installed && hh_retry_needed && last_hh_retry.elapsed() >= Duration::from_secs(3) {
            last_hh_retry = Instant::now();
            match driver::ensure_hidhide_before_session() {
                Ok(outcome) => {
                    hh_retry_needed = false;
                    println!();
                    print_hidhide_outcome(&outcome);
                }
                Err(HidHideError::NotInstalled) => {
                    hh_installed = false;
                    hh_retry_needed = false;
                }
                Err(_) => {}
            }
        }

        let hid_ready = match hidapi::HidApi::new() {
            Ok(hid) => {
                if driver::is_obox_present(&hid) {
                    if hh_installed {
                        match driver::ensure_hidhide_before_session() {
                            Ok(outcome) => {
                                hh_retry_needed = false;
                                if outcome.app_updated
                                    || outcome.cloak_turned_on
                                    || !outcome.newly_hidden.is_empty()
                                    || outcome.inverse_mode
                                {
                                    if waiting_printed {
                                        println!();
                                        waiting_printed = false;
                                    }
                                    print_hidhide_outcome(&outcome);
                                }
                            }
                            Err(HidHideError::NotInstalled) => {
                                hh_installed = false;
                                hh_retry_needed = false;
                            }
                            Err(e) => {
                                if !hh_retry_needed {
                                    eprintln!("\n[HidHide] WARN: {}", e);
                                }
                                hh_retry_needed = true;
                            }
                        }
                    }
                    hidapi::HidApi::new()
                        .map(|h| driver::is_obox_ready(&h))
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            Err(e) => {
                eprintln!("[HID] Failed to initialize hidapi: {}", e);
                false
            }
        };

        if hid_ready {
            if waiting_printed {
                println!("\r[Main] Controller detected.                              ");
                waiting_printed = false;
            }
            match driver::run_session(&client, &hooks, deadzone_enabled.clone(), None) {
                Ok(()) => {
                    println!("[Main] Session ended normally, exiting.");
                    return Ok(());
                }
                Err(_) => {
                    println!("[Main] Waiting for controller reconnect...");
                    let after_gen = notifier.generation();
                    notifier.wait_since(after_gen, Duration::from_secs(1), None);
                }
            }
        } else {
            if !waiting_printed {
                print!("[Main] Waiting for OBOX controller to connect...");
                let _ = io::stdout().flush();
                waiting_printed = true;
            }
            notifier.wait_since(seen_gen, Duration::from_secs(3), None);
        }
    }
}

fn print_usage() {
    println!(
        "OBOX Bluetooth Controller -> ViGEmBus Xbox360 CLI (v{})

Usage:
  obox-controller-cli                  Run driver in CLI mode
  obox-controller-cli --no-deadzone    Run in CLI mode without joystick deadzone
  obox-controller-cli --hidhide-status Show HidHide configuration (direct IOCTL)
  obox-controller-cli --hidhide-enable Configure HidHide now and exit
  obox-controller-cli --hidhide-disable Remove OBOX devices from HidHide blacklist
  obox-controller-cli --debug-keys     Debug: real-time key input
  obox-controller-cli --debug-output   Debug: vibration/LED test
  obox-controller-cli -h, --help       Show this help

For desktop tray mode (no console window), launch obox-controller-driver.exe.",
        APP_VERSION
    );
}
