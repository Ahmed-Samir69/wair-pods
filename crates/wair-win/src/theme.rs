//! Windows' light and dark settings (`WindowsTheme.cs`): `HKCU\...\Themes\Personalize`, where
//! `SystemUsesLightTheme` colours the taskbar and `AppsUseLightTheme` the apps.

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::core::{PCWSTR, w};

const PERSONALIZE: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");

fn dword(name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: `value` holds the 4 bytes a REG_DWORD needs; the strings are static and NUL-terminated.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PERSONALIZE,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    (e == ERROR_SUCCESS).then_some(value)
}

/// The taskbar and the tray are light. Windows' default is dark.
pub fn taskbar_uses_light() -> bool { dword(w!("SystemUsesLightTheme")) == Some(1) }

/// Apps are asked to be light. Windows' default is light.
pub fn apps_use_light() -> bool { dword(w!("AppsUseLightTheme")) != Some(0) }
