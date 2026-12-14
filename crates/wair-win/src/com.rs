//! COM and WinRT on any thread.

use std::sync::OnceLock;

use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::{HRESULT, Result};

/// Keeps the process' multithreaded apartment alive (once, never released), so COM and WinRT calls
/// work on threads that never initialized COM: they run as implicit MTA. The helper DLL does the same.
pub(crate) fn ensure_mta() -> Result<()> {
    static MTA: OnceLock<HRESULT> = OnceLock::new();
    // SAFETY: no arguments besides the cookie, which is kept forever.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map_or_else(|e| e.code(), |_| HRESULT(0))).ok()
}
