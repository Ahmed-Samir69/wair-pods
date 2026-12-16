//! The console of the terminal wair-pods was started from.
//!
//! The app is a windowed program (no console of its own), so started from a terminal its log
//! lines would go nowhere. Attaching to the parent's console sends them there; started from
//! Explorer, the Start menu or at sign-in there is no parent console and nothing happens.

use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE};

/// Attaches to the parent process' console, if it has one and stderr is not already redirected
/// (a pipe or a file keeps receiving the lines).
pub fn attach_parent() {
    // SAFETY: GetStdHandle only reads the process' standard handle; AttachConsole takes a
    // process id and has no pointer arguments.
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
