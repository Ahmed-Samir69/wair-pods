//! "Start with Windows" (`StartupRegistration.cs`): the HKCU Run value `wair-pods` =
//! `"<exe>" --startup`. It has its own name while the C# app keeps its `WPods` value, so the two
//! never overwrite each other's.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{PCWSTR, w};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const NAME: PCWSTR = w!("wair-pods");

fn check(e: WIN32_ERROR) -> io::Result<()> {
    if e == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(e.0 as i32)) }
}

fn exe() -> io::Result<String> { Ok(std::env::current_exe()?.to_string_lossy().into_owned()) }

/// The Run value starts this executable.
pub fn is_enabled() -> bool {
    let Ok(exe) = exe() else { return false };
    let mut size = 0u32;
    // SAFETY: a size query; the strings are static and NUL-terminated.
    if unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, None, Some(&mut size)) } != ERROR_SUCCESS {
        return false;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: `buf` holds `size` bytes, as the query said.
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size))
    };
    if read != ERROR_SUCCESS {
        return false;
    }
    let command = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]);
    command.to_lowercase().contains(&exe.to_lowercase())
}

/// Writes or removes the Run value.
pub fn set_enabled(on: bool) -> io::Result<()> {
    if !on {
        // SAFETY: static NUL-terminated strings.
        let e = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME) };
        return if e == ERROR_FILE_NOT_FOUND { Ok(()) } else { check(e) };
    }
    let command: Vec<u16> = format!("\"{}\" --startup", exe()?).encode_utf16().chain([0]).collect();
    let bytes = u32::try_from(command.len() * 2).map_err(|_| io::Error::other("command too long"))?;
    // SAFETY: `command` is NUL-terminated and `bytes` long.
    check(unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, Some(command.as_ptr().cast()), bytes) })
}
