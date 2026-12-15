//! The active keyboard layout, for the hotkeys: where a virtual key sits and what it types.
//!
//! Hotkeys are stored as the layout's virtual-key codes, as the C# app stored them; Rune registers
//! a shortcut by where its key sits, so the app converts between the two here.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MAPVK_VSC_TO_VK_EX, MapVirtualKeyW};

/// The scan code of the key that types `vk` in the active layout; `None` if no key does.
pub fn scan_code(vk: i32) -> Option<u32> {
    let vk = u32::try_from(vk).ok()?;
    // SAFETY: MapVirtualKeyW takes integers only.
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) };
    (scan != 0).then_some(scan)
}

/// The virtual-key code of the key at `scan` in the active layout; `None` if it has none.
pub fn virtual_key(scan: u32) -> Option<i32> {
    // SAFETY: MapVirtualKeyW takes integers only.
    let vk = unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) };
    i32::try_from(vk).ok().filter(|&vk| vk != 0)
}

/// What `vk` types without Shift in the active layout, upper-cased for a keycap ("ò" is "Ò");
/// a dead key gives its accent. `None` for keys that type nothing.
pub fn key_char(vk: i32) -> Option<char> {
    let vk = u32::try_from(vk).ok()?;
    // SAFETY: MapVirtualKeyW takes integers only. Dead keys set the top bit.
    let code = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_CHAR) } & 0xFFFF;
    let c = char::from_u32(code).filter(|c| *c != '\0' && !c.is_control())?;
    c.to_uppercase().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_round_trip_through_their_key() {
        // Whatever the layout, the key that types A is the key whose virtual key is A.
        let scan = scan_code(0x41).expect("a key types A");
        assert_eq!(virtual_key(scan), Some(0x41));
        assert_eq!(key_char(0x41), Some('A'));
    }

    #[test]
    fn keys_without_a_character() {
        assert_eq!(key_char(0x70), None); // F1
        assert_eq!(scan_code(-1), None);
        assert_eq!(key_char(-1), None);
    }
}
