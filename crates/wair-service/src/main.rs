//! wair-pods' Windows service (phase 5 of `docs/rune-rewrite-plan.md`), ported from
//! `src/WPods.Service` and `native/helper/jitter.cpp`. Being ported: until it matches the C#
//! service on real hardware, the installer keeps shipping `WPods.Service.exe`.

mod engine;
mod hci;
mod hfp_ag;
mod jitter;
mod log_file;
mod mic_device;
mod pipes;
mod radio_driver;
mod radio_link;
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
