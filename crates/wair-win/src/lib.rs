//! The Windows calls wair-pods makes outside its UI, behind safe functions:
//!
//! - [`aap`]: opening an AAP channel through the service; the pipe as a session transport.
//! - [`aes`]: AES-128 blocks through CNG, for nearby pairs' proximity adverts.
//! - [`dpapi`]: encrypting `keys.bin` for the current user, as the C# app does.
//! - [`pipe`]: the client end of the service's named pipes (`WPods.Aap`, `WPods.Mic`,
//!   `WPods.Service`), in message mode, refusing a pipe the service does not own.
//! - [`language`]: the user's Windows display language, to pick a translation.

#![cfg(windows)]

pub mod aap;
pub mod aes;
pub mod dpapi;
pub mod language;
pub mod pipe;

/// A wide, NUL-terminated copy of `s`.
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
