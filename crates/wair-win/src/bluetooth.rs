//! Paired Bluetooth devices without paging (`Native.cs`, `HandsFree.cs`): finding a paired device
//! on any radio, its Hands-Free service, the device lists and install dates of the configuration
//! manager.

use std::io;
use std::mem::size_of;
use std::ptr;

use windows_sys::Win32::Devices::Bluetooth::{
    BLUETOOTH_DEVICE_INFO, BLUETOOTH_FIND_RADIO_PARAMS, BluetoothEnumerateInstalledServices, BluetoothFindFirstRadio,
    BluetoothFindNextRadio, BluetoothFindRadioClose, BluetoothGetDeviceInfo, BluetoothSetServiceState, GUID_BTHPORT_DEVICE_INTERFACE,
};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_PropertyW,
    CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_LOCATE_DEVNODE_PHANTOM, CM_Locate_DevNodeW, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_FirstInstallDate, DEVPKEY_Device_InstallDate, DEVPKEY_Device_InstanceId, DEVPROP_TYPE_FILETIME,
    DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::{CloseHandle, DEVPROPKEY, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::core::GUID;

use crate::wide;

/// The radios' device interface class.
pub const RADIO_INTERFACE: GUID = GUID_BTHPORT_DEVICE_INTERFACE;
/// AAP service devnodes: Windows makes one per paired AirPods and radio, driver or not. The
/// instance ID ends in "&" + address + "_C...".
pub const AAP_SERVICE_PREFIX: &str = r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}";
/// Hands-Free (HFP) service class.
const HANDS_FREE: GUID = GUID::from_u128(0x0000111E_0000_1000_8000_00805F9B34FB);

const ERROR_SUCCESS: u32 = 0;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_NOT_FOUND: u32 = 1168;
const E_INVALIDARG: u32 = 0x8007_0057;
const MAX_DEVICE_ID_LEN: usize = 200;

/// An owned kernel handle.
pub(crate) struct Handle(pub(crate) HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseHandle(self.0) };
    }
}

/// Opens a device by path for queries and notifications.
pub(crate) fn open_device(path: &str) -> Option<Handle> {
    let p = wide(path);
    // SAFETY: the path is NUL-terminated.
    let h = unsafe { CreateFileW(p.as_ptr(), FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE { None } else { Some(Handle(h)) }
}

fn device_info(address: u64) -> BLUETOOTH_DEVICE_INFO {
    let mut info = BLUETOOTH_DEVICE_INFO { dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32, ..Default::default() };
    info.Address.Anonymous.ullLong = address;
    info
}

/// A paired device as one radio knows it.
pub struct PairedDevice {
    radio: Handle,
    info: BLUETOOTH_DEVICE_INFO,
}

impl PairedDevice {
    pub fn connected(&self) -> bool { self.info.fConnected != 0 }

    pub fn name(&self) -> String {
        let n = &self.info.szName;
        String::from_utf16_lossy(&n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())])
    }
}

/// Finds a paired device on any radio, without paging.
pub fn find_paired(address: u64) -> Option<PairedDevice> {
    let params = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
    let mut radio: HANDLE = ptr::null_mut();
    // SAFETY: params and radio outlive the call; the find handle is closed below.
    let find = unsafe { BluetoothFindFirstRadio(&params, &mut radio) };
    if find.is_null() {
        return None;
    }
    let found = loop {
        let radio_handle = Handle(radio);
        let mut info = device_info(address);
        // SAFETY: the radio is open; info is sized.
        if unsafe { BluetoothGetDeviceInfo(radio_handle.0, &mut info) } == ERROR_SUCCESS {
            break Some(PairedDevice { radio: radio_handle, info });
        }
        drop(radio_handle);
        // SAFETY: the find handle is open.
        if unsafe { BluetoothFindNextRadio(find, &mut radio) } == 0 {
            break None;
        }
    };
    // SAFETY: the find handle is open.
    unsafe { BluetoothFindRadioClose(find) };
    found
}

/// Whether the device is connected through the radio at `radio_path`.
fn connected_through(radio_path: &str, address: u64) -> bool {
    let Some(radio) = open_device(radio_path) else { return false };
    let mut info = device_info(address);
    // SAFETY: the radio is open; info is sized.
    unsafe { BluetoothGetDeviceInfo(radio.0, &mut info) == ERROR_SUCCESS && info.fConnected != 0 }
}

// ---- Hands-Free ----

/// Turns the paired device's Hands-Free service on or off. `changing` runs just before Windows is
/// asked to change it (not when it already is in that state). Errors carry the Win32 code; 1168
/// when the device is not paired on any radio.
pub fn set_hands_free(address: u64, enabled: bool, changing: &mut dyn FnMut()) -> io::Result<()> {
    let device = find_paired(address).ok_or_else(|| io::Error::from_raw_os_error(ERROR_NOT_FOUND as i32))?;
    if hands_free_enabled(&device).ok() == Some(enabled) {
        return Ok(());
    }
    changing();
    // SAFETY: the radio is open; info and the GUID outlive the call.
    let result = unsafe { BluetoothSetServiceState(device.radio.0, &device.info, &HANDS_FREE, u32::from(enabled)) };
    // Windows may report the state already applied as E_INVALIDARG, or race the state query and
    // return ERROR_INVALID_PARAMETER; the requested state is confirmed before the latter counts as done.
    if result == ERROR_SUCCESS || result == E_INVALIDARG {
        return Ok(());
    }
    let now = hands_free_enabled(&device);
    if (result == ERROR_INVALID_PARAMETER || !enabled) && now.as_ref().ok() == Some(&enabled) {
        return Ok(());
    }
    log::warn!("hands-free {}: Windows answered {result:#X} (state query {now:?})", if enabled { "enable" } else { "disable" });
    Err(io::Error::from_raw_os_error(result as i32))
}

/// Whether Windows' Hands-Free service is on for the paired device; false when it is not paired
/// or the query fails.
pub fn hands_free_on(address: u64) -> bool { find_paired(address).is_some_and(|d| hands_free_enabled(&d) == Ok(true)) }

/// Whether Hands-Free is among the device's enabled services; the error is the Win32 code.
fn hands_free_enabled(device: &PairedDevice) -> Result<bool, u32> {
    let mut count = 0u32;
    // SAFETY: a count query with no buffer.
    let mut result = unsafe { BluetoothEnumerateInstalledServices(device.radio.0, &device.info, &mut count, ptr::null_mut()) };
    if result == ERROR_NOT_FOUND {
        return Ok(false);
    }
    if result != ERROR_SUCCESS && result != ERROR_MORE_DATA {
        return Err(result);
    }
    if count == 0 {
        return if result == ERROR_SUCCESS { Ok(false) } else { Err(result) };
    }
    for _ in 0..3 {
        let mut services = vec![GUID::from_u128(0); count as usize];
        let mut capacity = count;
        // SAFETY: the buffer holds `capacity` GUIDs.
        result = unsafe { BluetoothEnumerateInstalledServices(device.radio.0, &device.info, &mut capacity, services.as_mut_ptr()) };
        match result {
            ERROR_NOT_FOUND => return Ok(false),
            ERROR_MORE_DATA => count = capacity.max(count + 1),
            ERROR_SUCCESS => {
                return Ok(services[..capacity.min(count) as usize].iter().any(|g| guid_eq(g, &HANDS_FREE)));
            }
            e => return Err(e),
        }
    }
    Err(result)
}

pub(crate) fn guid_eq(a: &GUID, b: &GUID) -> bool { a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4 }

// ---- configuration manager lists ----

/// A NUL-separated, double-NUL-terminated list.
fn split_list(buffer: &[u16]) -> Vec<String> {
    buffer.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// The paths of present interfaces of a class.
pub fn interfaces(class: &GUID) -> Vec<String> {
    loop {
        let mut len = 0u32;
        // SAFETY: a size query.
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, class, ptr::null(), 0) } != CR_SUCCESS || len <= 1 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; len as usize];
        // SAFETY: the buffer holds `len` characters.
        match unsafe { CM_Get_Device_Interface_ListW(class, ptr::null(), buffer.as_mut_ptr(), len, 0) } {
            CR_SUCCESS => return split_list(&buffer),
            CR_BUFFER_SMALL => continue,
            _ => return Vec::new(),
        }
    }
}

/// BTHENUM instance IDs starting with `prefix` (ignoring case), present ones only or all.
pub fn device_ids(prefix: &str, present_only: bool) -> Vec<String> {
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | if present_only { CM_GETIDLIST_FILTER_PRESENT } else { 0 };
    let filter = wide("BTHENUM");
    let prefix = prefix.to_ascii_uppercase();
    loop {
        let mut len = 0u32;
        // SAFETY: a size query; the filter is NUL-terminated.
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, filter.as_ptr(), flags) } != CR_SUCCESS || len <= 1 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; len as usize];
        // SAFETY: the buffer holds `len` characters.
        match unsafe { CM_Get_Device_ID_ListW(filter.as_ptr(), buffer.as_mut_ptr(), len, flags) } {
            CR_SUCCESS => {
                return split_list(&buffer).into_iter().filter(|id| id.to_ascii_uppercase().starts_with(&prefix)).collect();
            }
            CR_BUFFER_SMALL => continue,
            _ => return Vec::new(),
        }
    }
}

fn locate(id: &str, phantom: bool) -> Option<u32> {
    let w = wide(id);
    let mut node = 0u32;
    // SAFETY: the ID is NUL-terminated.
    let r = unsafe { CM_Locate_DevNodeW(&mut node, w.as_ptr(), if phantom { CM_LOCATE_DEVNODE_PHANTOM } else { CM_LOCATE_DEVNODE_NORMAL }) };
    (r == CR_SUCCESS).then_some(node)
}

fn parent(node: u32) -> Option<u32> {
    let mut p = 0u32;
    // SAFETY: plain query.
    (unsafe { CM_Get_Parent(&mut p, node, 0) } == CR_SUCCESS).then_some(p)
}

fn filetime_property(node: u32, key: &DEVPROPKEY) -> Option<u64> {
    let mut value = 0u64;
    let mut kind = 0u32;
    let mut size = size_of::<u64>() as u32;
    // SAFETY: the buffer is 8 bytes and `size` says so.
    let r = unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, (&raw mut value).cast(), &mut size, 0) };
    (r == CR_SUCCESS && kind == DEVPROP_TYPE_FILETIME && size == 8).then_some(value)
}

fn install_date_of(node: u32) -> Option<u64> {
    filetime_property(node, &DEVPKEY_Device_FirstInstallDate).or_else(|| filetime_property(node, &DEVPKEY_Device_InstallDate))
}

/// The devnode behind an interface path.
fn interface_node(path: &str) -> Option<u32> {
    let p = wide(path);
    let mut id = [0u16; MAX_DEVICE_ID_LEN + 1];
    let mut kind = 0u32;
    let mut size = (id.len() * 2) as u32;
    // SAFETY: the buffer holds `size` bytes.
    let r = unsafe { CM_Get_Device_Interface_PropertyW(p.as_ptr(), &DEVPKEY_Device_InstanceId, &mut kind, id.as_mut_ptr().cast(), &mut size, 0) };
    if r != CR_SUCCESS || kind != DEVPROP_TYPE_STRING {
        return None;
    }
    let end = id.iter().position(|&c| c == 0).unwrap_or(id.len());
    locate(&String::from_utf16_lossy(&id[..end]), false)
}

fn entry_prefix(address: u64) -> String { format!(r"BTHENUM\DEV_{address:012X}\") }

/// Install date (FILETIME) of the device's present `BTHENUM\DEV_<MAC>` entry; re-pairing makes a
/// new entry and date. With entries on several radios, the one of the radio it is connected
/// through; `None` when none applies or it has no date.
pub fn install_date(address: u64) -> Option<u64> {
    let entries: Vec<u32> = device_ids(&entry_prefix(address), true).iter().filter_map(|id| locate(id, false)).collect();
    let entry = match entries.as_slice() {
        [] => return None,
        [one] => *one,
        _ => connected_entry(address, &entries)?,
    };
    install_date_of(entry)
}

/// The container ID of the pair's present `BTHENUM\DEV_<address>` devnode, shared by its audio
/// endpoints. Non-present entries from earlier pairings carry the same address and are skipped.
pub fn container_id(address: u64) -> Option<GUID> {
    device_ids(&entry_prefix(address), true).iter().find_map(|id| {
        let node = locate(id, false)?;
        let mut value = GUID::from_u128(0);
        let mut kind = 0u32;
        let mut size = size_of::<GUID>() as u32;
        // SAFETY: the buffer is one GUID and `size` says so.
        let r = unsafe { CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_ContainerId, &mut kind, (&raw mut value).cast(), &mut size, 0) };
        (r == CR_SUCCESS && kind == DEVPROP_TYPE_GUID).then_some(value)
    })
}

/// A container ID as the `windows` crate types it (`wair_audio::mixer::PairSource` takes this one).
pub type ContainerGuid = windows_core::GUID;

/// [`container_id`] as a [`ContainerGuid`].
pub fn container_guid(address: u64) -> Option<ContainerGuid> {
    container_id(address).map(|g| ContainerGuid::from_values(g.data1, g.data2, g.data3, g.data4))
}

/// Whether any of the device's entries, present or not (one per radio used), has install date `date`.
pub fn has_entry_dated(address: u64, date: u64) -> bool {
    device_ids(&entry_prefix(address), false).iter().filter_map(|id| locate(id, true)).any(|node| install_date_of(node) == Some(date))
}

/// The entry whose grandparent (entry, BTHBRB bus, radio) is the radio the device is connected through.
fn connected_entry(address: u64, entries: &[u32]) -> Option<u32> {
    for path in interfaces(&RADIO_INTERFACE) {
        if !connected_through(&path, address) {
            continue;
        }
        let Some(radio) = interface_node(&path) else { continue };
        if let Some(e) = entries.iter().find(|&&e| parent(e).and_then(parent) == Some(radio)) {
            return Some(*e);
        }
    }
    None
}

// ---- instance IDs ----

/// The address in an AAP service instance ID: "&" + 12 hex digits + "_C".
pub fn service_address(instance_id: &str) -> Option<u64> {
    let b = instance_id.as_bytes();
    (0..b.len().saturating_sub(14)).find_map(|i| {
        (b[i] == b'&' && b[i + 13] == b'_' && (b[i + 14] | 0x20) == b'c')
            .then(|| std::str::from_utf8(&b[i + 1..i + 13]).ok())
            .flatten()
            .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
            .and_then(|h| u64::from_str_radix(h, 16).ok())
    })
}

/// Windows names the service devnode after the Device ID record: "...}_VID&0001004c_PID&2024\..."
/// (VID source 0001 = Bluetooth SIG assigned, 004C = Apple). 0 for another vendor or no record.
pub fn apple_product_id(instance_id: &str) -> u16 {
    const MARKER: &str = "_VID&0001004C_PID&";
    let upper = instance_id.to_ascii_uppercase();
    upper
        .find(MARKER)
        .and_then(|at| upper.get(at + MARKER.len()..).map(|rest| &rest[..rest.len().min(4)]))
        .and_then(|h| u16::from_str_radix(h, 16).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}_VID&0001004c_PID&2024\7&1A2B3C4D&0&40DA5C668CB3_C00000000";

    #[test]
    fn reads_service_instance_ids() {
        assert_eq!(service_address(ID), Some(0x40DA_5C66_8CB3));
        assert_eq!(apple_product_id(ID), 0x2024);
        assert_eq!(apple_product_id(r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}_LOCALMFG&0002\7&1&0&40DA5C668CB3_C00000000"), 0);
        assert_eq!(service_address(r"BTHENUM\{74EC2172}\7&1A2B&0&40DA5C66ZZB3_C0"), None);
        assert_eq!(service_address("&40DA5C668CB3_"), None);
    }

    #[test]
    fn splits_lists() {
        let list: Vec<u16> = "a\0bc\0\0".encode_utf16().collect();
        assert_eq!(split_list(&list), ["a", "bc"]);
        assert!(split_list(&[0, 0]).is_empty());
    }

    /// Lists this PC's paired AirPods and their install dates. Read-only.
    #[test]
    #[ignore = "reads this PC's Bluetooth devices"]
    fn live_lists_paired_airpods() {
        let ids = device_ids(AAP_SERVICE_PREFIX, true);
        println!("radios: {}", interfaces(&RADIO_INTERFACE).len());
        println!("AAP service devices: {}", ids.len());
        for id in ids {
            let a = service_address(&id).expect("address in the instance ID");
            let paired = find_paired(a);
            println!(
                "pair: product {:#06X}, paired={}, connected={}, install date={:?}",
                apple_product_id(&id),
                paired.is_some(),
                paired.as_ref().is_some_and(PairedDevice::connected),
                install_date(a).map(wair_core::settings::pairing_date_text)
            );
            if let Some(date) = install_date(a) {
                assert!(has_entry_dated(a, date));
            }
        }
    }
}
