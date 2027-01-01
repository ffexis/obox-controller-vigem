//! Windows system-tray binary (`obox-controller-driver.exe`) for human desktop use.
//!
//! Compiled as a true Windows GUI subsystem executable (`windows_subsystem = "windows"`):
//! - Zero console flash on double-click
//! - No `FreeConsole()` / `GetConsoleProcessList()` heuristics
//! - Event-driven HID arrival detection (`WM_DEVICECHANGE`) + instant direct-IOCTL HidHide binding

#![cfg_attr(windows, windows_subsystem = "windows")]

use anyhow::{Context, Result};
use obox_controller_driver::driver::{
    self, DeviceArrivalNotifier, OutputDevice, SessionHooks,
};
use obox_controller_driver::hidhide::{ConfigureOutcome, HidHideError};
use obox_controller_driver::tray::{self, ConnectionStatus, TrayState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use vigem_client::Client;

struct HidHideTracker {
    installed: bool,
    retry_needed: bool,
    busy_warned: bool,
    inverse_warned: bool,
    last_reconnect_hint: Option<Instant>,
}

impl Default for HidHideTracker {
    fn default() -> Self {
        Self {
            installed: true,
            retry_needed: false,
            busy_warned: false,
            inverse_warned: false,
            last_reconnect_hint: None,
        }
    }
}

impl HidHideTracker {
    fn run_configure(&mut self) {
        if !self.installed {
            return;
        }
        match driver::ensure_hidhide_before_session() {
            Ok(outcome) => self.handle_ok(outcome),
            Err(HidHideError::NotInstalled) => {
                self.installed = false;
                self.retry_needed = false;
            }
            Err(HidHideError::BusyOrAccessDenied) => {
                self.retry_needed = true;
                if !self.busy_warned {
                    self.busy_warned = true;
                    tray::send_toast(
                        "OBOX Controller — HidHide",
                        "HidHide is busy (close HidHide Client or mi-vigem if open). Will retry automatically.",
                    );
                }
            }
            Err(HidHideError::Other(msg)) => {
                self.retry_needed = true;
                if !self.busy_warned {
                    self.busy_warned = true;
                    tray::send_toast("OBOX Controller — HidHide", &msg);
                }
            }
        }
    }

    fn handle_ok(&mut self, outcome: ConfigureOutcome) {
        self.retry_needed = false;
        self.busy_warned = false;

        if outcome.inverse_mode && !self.inverse_warned {
            self.inverse_warned = true;
            tray::send_toast(
                "OBOX Controller — HidHide",
                "HidHide Inverse mode is ON — turn it OFF in HidHide Client to prevent double input.",
            );
        } else if !outcome.inverse_mode {
            self.inverse_warned = false;
        }

        if !outcome.newly_hidden.is_empty() && outcome.reenabled_ok == Some(false) {
            let should_hint = self
                .last_reconnect_hint
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
            if should_hint {
                self.last_reconnect_hint = Some(Instant::now());
                tray::send_toast(
                    "OBOX Controller — HidHide",
                    "New controller added to HidHide. If an already-open app sees 2 controllers, reconnect once.",
                );
            }
        }
    }
}

fn main() {
    if let Err(e) = run() {
        driver::show_error_dialog(&format!("OBOX Controller Driver failed:\n\n{}", e));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    if !driver::check_single_instance() {
        return Ok(());
    }

    let client = match Client::connect() {
        Ok(client) => client,
        Err(_) => {
            driver::show_error_dialog(&driver::vigem_missing_message());
            std::process::exit(1);
        }
    };

    let output_device: Arc<Mutex<Option<OutputDevice>>> = Arc::new(Mutex::new(None));
    let connection_status = Arc::new(Mutex::new(ConnectionStatus::Disconnected));
    let mac_address = Arc::new(Mutex::new(String::new()));
    let deadzone_enabled = Arc::new(AtomicBool::new(true));
    let should_exit = Arc::new(AtomicBool::new(false));

    let output_clone = output_device.clone();
    let status_clone = connection_status.clone();
    let mac_clone = mac_address.clone();
    let deadzone_clone = deadzone_enabled.clone();
    let should_exit_clone = should_exit.clone();
    let client_clone = client
        .try_clone()
        .context("Failed to clone ViGEmBus client")?;

    let notifier = DeviceArrivalNotifier::start();

    let driver_thread = thread::spawn(move || {
        let mut hh = HidHideTracker::default();
        // Configure HidHide once at startup (registers exe + hides any already-connected OBOX).
        hh.run_configure();

        let hooks = SessionHooks {
            output_device: Some(output_clone),
            connection_status: Some(status_clone.clone()),
            mac_address: Some(mac_clone),
            on_connected: Some(Box::new(|_mac| {
                tray::send_toast("OBOX Controller", "Connected");
            })),
            on_disconnected: Some(Box::new(|_reason| {
                tray::send_toast("OBOX Controller", "Disconnected");
            })),
        };

        let mut first_attempt = true;
        let mut last_hh_retry = Instant::now();

        while !should_exit_clone.load(Ordering::SeqCst) {
            let seen_gen = notifier.generation();

            // If a previous HidHide attempt failed (e.g. mi-vigem/HidHideClient held the lock),
            // retry periodically so we self-heal as soon as the lock is released.
            if hh.retry_needed && last_hh_retry.elapsed() >= Duration::from_secs(3) {
                last_hh_retry = Instant::now();
                hh.run_configure();
            }

            let hid_ready = match hidapi::HidApi::new() {
                Ok(hid) => {
                    if driver::is_obox_present(&hid) {
                        // Dynamically bind any newly paired/arrived OBOX interfaces BEFORE
                        // opening HID handles or plugging in the virtual Xbox 360 gamepad.
                        hh.run_configure();
                        // Re-probe after potential SetupAPI soft-restart.
                        hidapi::HidApi::new()
                            .map(|h| driver::is_obox_ready(&h))
                            .unwrap_or(false)
                    } else {
                        false
                    }
                }
                Err(_) => false,
            };

            if hid_ready {
                first_attempt = false;
                match driver::run_session(
                    &client_clone,
                    &hooks,
                    deadzone_clone.clone(),
                    Some(&should_exit_clone),
                ) {
                    Ok(()) => break,
                    Err(_) => {
                        {
                            let mut s = status_clone.lock().unwrap();
                            *s = ConnectionStatus::Connecting;
                        }
                        // Brief pause after disconnect before checking again.
                        let after_gen = notifier.generation();
                        notifier.wait_since(
                            after_gen,
                            Duration::from_secs(1),
                            Some(&should_exit_clone),
                        );
                    }
                }
            } else {
                if first_attempt {
                    tray::send_toast("OBOX Controller", "Waiting for connection...");
                    first_attempt = false;
                }
                {
                    let mut s = status_clone.lock().unwrap();
                    *s = ConnectionStatus::Connecting;
                }
                // Wake immediately on WM_DEVICECHANGE (milliseconds), with 3s fallback.
                notifier.wait_since(
                    seen_gen,
                    Duration::from_secs(3),
                    Some(&should_exit_clone),
                );
            }
        }
    });

    tray::run_tray(TrayState {
        output_device,
        connection_status,
        mac_address,
        deadzone_enabled,
    })
    .map_err(|_| anyhow::anyhow!("Failed to run tray icon"))?;

    should_exit.store(true, Ordering::SeqCst);
    let _ = driver_thread.join();

    Ok(())
}
