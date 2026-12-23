//! The Windows calls wair-pods makes outside its UI, behind safe functions:
//!
//! - [`aap`]: opening an AAP channel through the service; the pipe as a session transport.
//! - [`aes`]: AES-128 blocks through CNG, for nearby pairs' proximity adverts.
//! - [`audio`]: a pair's audio: default output, the driver's one-shot connect and disconnect.
//! - [`ble`]: the passive BLE scan for nearby pairs' proximity adverts.
//! - [`console`]: the console of the terminal the app was started from, for its log lines.
//! - [`bluetooth`]: paired devices without paging, their Hands-Free service, device lists and install dates.
//! - [`default_output`]: changes of Windows' default sound output.
//! - [`dpapi`]: encrypting `keys.bin` for the current user, as the C# app does.
//! - [`pipe`]: the client end of the service's named pipes (`WPods.Aap`, `WPods.Mic`,
//!   `WPods.Service`), in message mode, refusing a pipe the service does not own.
//! - [`link`]: the paired AirPods and their link state, from Windows' device notifications.
//! - [`platform`]: Windows for the connection manager.
//! - [`pointer`]: where the mouse pointer is, for dragging the heart-rate overlay.
//! - [`power`]: the process' power throttling and performance cores while the virtual mic captures.
//! - [`service_status`]: the service's state and updates over `WPods.Service`, and the app's commands.
//! - [`sound`]: short sounds on the default output, for the hotkeys.
//! - [`runtime`]: link, connection manager, nearby logic and BLE scan wired together for the app.
//! - [`language`]: the user's Windows display language, to pick a translation; lists joined as it writes them.
//! - [`keyboard`]: the active keyboard layout, for the hotkeys' keys and keycaps.

#![cfg(windows)]

pub mod aap;
pub mod aes;
pub mod audio;
pub mod ble;
pub mod bluetooth;
pub mod console;
mod com;
pub mod default_output;
pub mod dpapi;
pub mod keyboard;
pub mod language;
pub mod link;
pub mod pipe;
pub mod platform;
pub mod pointer;
pub mod power;
pub mod runtime;
pub mod service_status;
pub mod sound;
pub mod startup;
pub mod theme;

/// A wide, NUL-terminated copy of `s`.
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
