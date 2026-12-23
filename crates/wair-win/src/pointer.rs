//! Where the mouse pointer is.

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// The pointer in physical pixels of the virtual screen; `None` while another desktop (the lock
/// screen) has it.
pub fn position() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: `p` is a valid POINT for the call to fill.
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}
