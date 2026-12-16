//! Priority for the threads that carry audio between Windows and the adapter. A game can keep every
//! core busy with threads above normal priority; the AirPods' music then reached the radio late and
//! played in bursts. MMCSS "Pro Audio" is the class Windows' own audio engine runs in, and it stays
//! ahead of a game's threads.

use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentThread,
    GetThreadPriority, SetThreadInformation, SetThreadPriority,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_TIME_CRITICAL, ThreadPowerThrottling,
};

/// GetThreadPriority's failure value.
const PRIORITY_UNKNOWN: i32 = 0x7FFF_FFFF;

/// The calling thread runs as an audio thread until this is dropped, on the same thread.
pub(crate) struct AudioThread {
    task: HANDLE,
    previous: i32,
}

impl AudioThread {
    pub(crate) fn enter() -> AudioThread {
        let task_name: Vec<u16> = "Pro Audio".encode_utf16().chain(Some(0)).collect();
        let mut task_index = 0u32;
        // SAFETY: plain Win32 calls on the current thread; the name is NUL-terminated and outlives the call.
        unsafe {
            let previous = GetThreadPriority(GetCurrentThread());
            let task = AvSetMmThreadCharacteristicsW(task_name.as_ptr(), &mut task_index);
            if task.is_null() {
                // Without the MMCSS service: the highest priority a normal process can give.
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
                log::warn!(target: "radio", "MMCSS Pro Audio not set ({}): time-critical priority instead", std::io::Error::last_os_error());
            }
            // Never slowed to save power (EcoQoS), whatever is in the foreground.
            let state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: 0,
            };
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                ptr::from_ref(&state).cast(),
                size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            );
            AudioThread { task, previous }
        }
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        // SAFETY: undoes `enter` on the thread that made it (the guard is not Send).
        unsafe {
            if !self.task.is_null() {
                AvRevertMmThreadCharacteristics(self.task);
            }
            if self.previous != PRIORITY_UNKNOWN {
                SetThreadPriority(GetCurrentThread(), self.previous);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_then_restores() {
        // SAFETY: reads the current thread's priority.
        let before = unsafe { GetThreadPriority(GetCurrentThread()) };
        {
            let _audio = AudioThread::enter();
            // SAFETY: as above.
            let during = unsafe { GetThreadPriority(GetCurrentThread()) };
            assert!(during > before, "{during} not above {before}");
        }
        // SAFETY: as above.
        assert_eq!(unsafe { GetThreadPriority(GetCurrentThread()) }, before);
    }
}
