//! The platform-independent core of wair-pods. It reads and writes the files the C# app uses,
//! unchanged, so either app can run on the same profile.
//!
//! - [`settings`]: `%LOCALAPPDATA%\WPods\settings.json` and the proximity keys in `keys.bin`.
//! - [`locale`]: the `locales\<code>.json` translations and how one is picked.
//! - [`aap`], [`device`]: the AAP packets and the state a pair reports with them.
//! - [`models`]: the AirPods models and their features.
//! - [`connection`]: which pair the session belongs to: attaching, retries, switching, disconnecting.
//! - [`session`]: one open AAP channel: the attach sequence, the read loop and the commands.
//! - [`profile`]: the settings store shared between threads, saved on every change.
//! - [`proximity`]: reading the batteries of nearby pairs from their BLE adverts.
//! - [`nearby`]: the nearby popup: which pairs to offer for connecting, from their adverts.
//! - [`glance`]: what adverts say without a pair's keys, for an adapter AAP cannot use.
//! - [`mac`]: Bluetooth addresses as the settings write them.

#![forbid(unsafe_code)]

pub mod aap;
pub mod connection;
pub mod device;
pub mod glance;
pub mod jitter;
pub mod locale;
pub mod mac;
pub mod models;
pub mod nearby;
pub mod profile;
pub mod proximity;
pub mod session;
pub mod settings;
mod dotnet;
#[cfg(test)]
mod testing;
