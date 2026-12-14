//! The user's Windows display language, as the C# `NativeUi.UserUiLanguage` reads it.

use windows_sys::Win32::Globalization::{GetUserDefaultLocaleName, GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

/// The first preferred display language ("it-IT"), else the user's locale; empty if neither.
pub fn user_ui_language() -> String {
    let mut buffer = [0u16; 256];
    let mut count = 0u32;
    let mut len = buffer.len() as u32;
    // SAFETY: the buffer holds `len` wide characters.
    let ok = unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut len) };
    if ok != 0 && len > 1 {
        return first(&buffer);
    }
    // SAFETY: LOCALE_NAME_MAX_LENGTH is 85.
    let n = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), 85) };
    if n > 1 { first(&buffer) } else { String::new() }
}

/// The first string of a NUL-separated list.
fn first(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_a_language_tag() {
        let tag = super::user_ui_language();
        assert!(tag.len() >= 2 && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "{tag:?}");
    }
}
