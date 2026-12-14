//! The platform-independent core of wair-pods. It reads and writes the files the C# app uses,
//! unchanged, so either app can run on the same profile.
//!
//! - [`settings`]: `%LOCALAPPDATA%\WPods\settings.json` and the proximity keys in `keys.bin`.
//! - [`locale`]: the `locales\<code>.json` translations and how one is picked.
//! - [`mac`]: Bluetooth addresses as the settings write them.

#![forbid(unsafe_code)]

pub mod locale;
pub mod mac;
pub mod settings;
mod dotnet;
