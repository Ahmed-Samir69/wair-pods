//! The process' scheduling while the virtual mic captures (C# `Native.SetSpeedThrottling` and
//! `Native.SetPerformanceCoresOnly`): out of power throttling (EcoQoS) and on the performance
//! cores, so the mic thread is not parked on an efficiency core between packets.

use windows_sys::Win32::System::SystemInformation::{CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessDefaultCpuSets, SetProcessInformation,
};

/// Lets Windows throttle the process' execution speed (`allowed`, its default) or not.
pub fn set_speed_throttling(allowed: bool) {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if allowed { 0 } else { PROCESS_POWER_THROTTLING_EXECUTION_SPEED },
        StateMask: 0,
    };
    // SAFETY: the pseudo-handle of this process and a sized, live structure.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// Keeps the process' threads on the performance cores (the highest EfficiencyClass), or lets them
/// run anywhere again. On CPUs whose cores are all one class there is nothing to restrict.
pub fn set_performance_cores_only(on: bool) {
    let ids = if on { performance_cores() } else { Vec::new() };
    if on && ids.is_empty() {
        return;
    }
    // SAFETY: the pseudo-handle of this process; no IDs resets the default sets.
    unsafe {
        SetProcessDefaultCpuSets(GetCurrentProcess(), if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32);
    }
}

/// The CPU set IDs of the highest efficiency class, empty when every core is of one class.
fn performance_cores() -> Vec<u32> {
    let process = std::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: a size query, then a read into a buffer of that size; the records are read unaligned.
    unsafe {
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut length, process, 0);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        if GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), length, &mut length, process, 0) == 0 {
            return Vec::new();
        }
        let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length as usize);
        let mut ids = Vec::new();
        let mut best = 0u8;
        let mut mixed = false;
        let mut offset = 0usize;
        while offset + size_of::<u32>() * 2 <= bytes.len() {
            let info = std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<SYSTEM_CPU_SET_INFORMATION>());
            if info.Size == 0 {
                break;
            }
            if info.Type == CpuSetInformation {
                let set = info.Anonymous.CpuSet;
                if !ids.is_empty() && set.EfficiencyClass != best {
                    mixed = true;
                }
                if ids.is_empty() || set.EfficiencyClass > best {
                    best = set.EfficiencyClass;
                    ids.clear();
                }
                if set.EfficiencyClass == best {
                    ids.push(set.Id);
                }
            }
            offset += info.Size as usize;
        }
        if mixed { ids } else { Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn performance_cores_are_some_or_none_of_the_cpu_sets() {
        let ids = performance_cores();
        assert!(ids.len() < 4096);
        set_speed_throttling(false);
        set_performance_cores_only(true);
        set_performance_cores_only(false);
        set_speed_throttling(true);
    }
}
