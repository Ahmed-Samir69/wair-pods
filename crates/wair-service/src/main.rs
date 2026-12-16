//! wair-pods' Windows service (phase 5 of `docs/rune-rewrite-plan.md`), ported from the C#
//! `WPods.Service`: it takes the Bluetooth adapter over with WinUSB, hands it back to Windows as a
//! virtual adapter over usbip-win2, carries the app's AAP channel and serves the wair-pods mic.

mod engine;
mod hci;
mod hfp_ag;
mod log_file;
mod mic_device;
mod pipes;
mod radio_driver;
mod radio_link;
mod realtime;
mod registry;
mod rfcomm;
mod session_launcher;
mod setup;
mod updater;
mod usbip;
mod winusb;

fn main() {
    std::process::exit(setup::main());
}
