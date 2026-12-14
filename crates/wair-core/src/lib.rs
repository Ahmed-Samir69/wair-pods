//! The platform-independent core of wair-pods. It reads and writes the files the C# app uses,
//! unchanged, so either app can run on the same profile.
//!
//! - [`settings`]: `%LOCALAPPDATA%\WPods\settings.json` and the proximity keys in `keys.bin`.
//! - [`locale`]: the `locales\<code>.json` translations and how one is picked.
//! - [`aap`], [`device`]: the AAP packets and the state a pair reports with them.
//! - [`models`]: the AirPods models and their features.
//! - [`session`]: one open AAP channel: the attach sequence, the read loop and the commands.
//! - [`proximity`]: reading the batteries of nearby pairs from their BLE adverts.
//! - [`mac`]: Bluetooth addresses as the settings write them.

#![forbid(unsafe_code)]

pub mod aap;
pub mod device;
pub mod locale;
pub mod mac;
pub mod models;
pub mod proximity;
pub mod session;
pub mod settings;
mod dotnet;
