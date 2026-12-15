//! Finds the Bluetooth adapter and switches it between the in-box WinUSB driver and its native driver
//! (`RadioDriver.cs`). The adapter taken over is stored in the registry, as Windows no longer lists
//! it as a radio once it runs on WinUSB.

// Called by the engine, radio link and mic device, which are ported after this module.

use std::ffi::c_void;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Child, CM_Get_DevNode_Registry_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_IDW,
    CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
    CM_Get_Device_Interface_PropertyW, CM_Get_Parent, CM_Get_Sibling, CM_Locate_DevNodeW,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_Register_Notification,
    CM_Set_DevNode_Registry_PropertyW, CM_Uninstall_DevNode, CM_Unregister_Notification,
    DiInstallDevice, HCMNOTIFICATION, HDEVINFO, SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W,
    SP_DRVINFO_DATA_V2_W, SetupDiBuildDriverInfoList, SetupDiCallClassInstaller,
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiEnumDriverInfoW,
    SetupDiGetDeviceInstallParamsW, SetupDiGetSelectedDriverW, SetupDiOpenDeviceInfoW,
    SetupDiSetDeviceInstallParamsW, SetupDiSetDeviceRegistryPropertyW, SetupDiSetSelectedDriverW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DEVPROPKEY, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::core::GUID;

use crate::registry::{Key, from_wide, wide};

/// The service's state key below HKLM.
pub(crate) const STATE_KEY: &str = r"SOFTWARE\WPods\Service";
const ENUM_KEY: &str = r"SYSTEM\CurrentControlSet\Enum";
const RADIO_INTERFACE: GUID = GUID::from_u128(0x0850302A_B344_4FDA_9BE9_90576B8D46F0);
const USB_DEVICE_CLASS: GUID = GUID::from_u128(0x88bae032_5a81_49f0_bc3d_a4ff138216d6);
const USB_DEVICE_CLASS_TEXT: &str = "{88bae032-5a81-49f0-bc3d-a4ff138216d6}";
const HUB_INTERFACE: GUID = GUID::from_u128(0xf18a0e88_c30c_11d0_8815_00a0c906bed8);
const USB_DEVICE_INTERFACE: &str = "{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
const AAP_PREFIX: &str = r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}";
/// WinUSB interface for a combined device's function, as the hub publishes `USB_DEVICE_INTERFACE`
/// only for whole devices.
const FUNCTION_INTERFACE: &str = "{7b3c9a52-6e1d-4f0b-9c2a-5d8e1f4a6b37}";
const PAIRED_DEVICES_KEY: &str = r"SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices";

const CM_LOCATE_DEVNODE_PHANTOM: u32 = 1;
const CM_DRP_SERVICE: u32 = 5;
const CM_DRP_CONFIGFLAGS: u32 = 0x0B;
const CM_DRP_ADDRESS: u32 = 0x1D;

/// Find's reason when no adapter can be taken over: only adapters not connected over USB (UART, SDIO).
pub(crate) const NOT_USB: &str = "not-usb";

/// Find's reason when there is no Bluetooth adapter at all.
pub(crate) const NO_ADAPTER: &str = "none";

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn find_ci(s: &str, needle: &str) -> Option<usize> {
    s.to_ascii_uppercase().find(&needle.to_ascii_uppercase())
}

fn open_state() -> Option<Key> {
    Key::open(STATE_KEY).ok().flatten()
}

/// The adapter taken over (`RadioInstanceId`), if any.
pub(crate) fn stored_instance() -> Option<String> {
    open_state()?.string("RadioInstanceId")
}

/// Stores (or with `None` forgets) the adapter taken over.
pub(crate) fn set_stored_instance(value: Option<&str>) -> io::Result<()> {
    let key = Key::create(STATE_KEY)?;
    match value {
        None => key.delete_value("RadioInstanceId"),
        Some(v) => key.set_string("RadioInstanceId", v),
    }
}

/// Every adapter instance wair-pods bound to WinUSB, so each one gets its native driver back.
pub(crate) fn bound_instances() -> Vec<String> {
    open_state()
        .and_then(|k| k.multi_string("BoundInstances"))
        .unwrap_or_default()
}

/// Adds an instance to `bound_instances`.
pub(crate) fn remember_bound(instance_id: &str) -> io::Result<()> {
    let mut bound = bound_instances();
    if bound.iter().any(|b| b.eq_ignore_ascii_case(instance_id)) {
        return Ok(());
    }
    bound.push(instance_id.to_owned());
    Key::create(STATE_KEY)?.set_multi_string("BoundInstances", &bound)
}

/// The instance has WinUSB as its driver, also while it is unplugged (read from its registry entry).
pub(crate) fn bound_to_win_usb(instance_id: &str) -> bool {
    Key::open(&format!(r"{ENUM_KEY}\{instance_id}"))
        .ok()
        .flatten()
        .and_then(|k| k.string("Service"))
        .is_some_and(|s| s.eq_ignore_ascii_case("WinUSB"))
}

/// WinUSB device path of a USB device instance (or of a combined device's function).
pub(crate) fn device_path(instance_id: &str) -> String {
    format!(
        r"\\?\{}#{}",
        instance_id.replace('\\', "#"),
        if is_function(instance_id) {
            FUNCTION_INTERFACE
        } else {
            USB_DEVICE_INTERFACE
        }
    )
}

fn locate(instance_id: &str, flags: u32) -> Option<u32> {
    let id = wide(instance_id);
    let mut dev = 0u32;
    // SAFETY: `id` is NUL-terminated; `dev` receives the devnode.
    (unsafe { CM_Locate_DevNodeW(&mut dev, id.as_ptr(), flags) } == 0).then_some(dev)
}

/// (status flags, problem code) of a devnode.
fn devnode_status(dev: u32) -> Option<(u32, u32)> {
    let (mut status, mut problem) = (0u32, 0u32);
    // SAFETY: both outputs are valid.
    (unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev, 0) } == 0)
        .then_some((status, problem))
}

pub(crate) fn is_present(instance_id: &str) -> bool {
    locate(instance_id, 0).is_some()
}

/// Turned off in Device Manager (CM_PROB_DISABLED).
pub(crate) fn is_disabled(instance_id: &str) -> bool {
    locate(instance_id, 0)
        .and_then(devnode_status)
        .is_some_and(|(_, problem)| problem == 22)
}

pub(crate) fn is_on_win_usb(instance_id: &str) -> bool {
    service_of_instance(instance_id).is_some_and(|s| s.eq_ignore_ascii_case("WinUSB"))
}

/// New driver installed but not running (DN_NEED_RESTART), as something still has the adapter open.
pub(crate) fn needs_restart(instance_id: &str) -> bool {
    locate(instance_id, 0)
        .and_then(devnode_status)
        .is_some_and(|(status, _)| status & 0x0000_0100 != 0)
}

/// The instance's devnode status flags and problem code, for logs.
pub(crate) fn describe_state(instance_id: &str) -> String {
    let Some(dev) = locate(instance_id, 0) else {
        return "not present".into();
    };
    let Some((status, problem)) = devnode_status(dev) else {
        return "status unreadable".into();
    };
    format!(
        "devnode status 0x{status:08X}, problem {problem}, service {}",
        service_of(dev).unwrap_or_else(|| "none".into())
    )
}

/// The stored adapter if present, else a USB Bluetooth radio that is not a usbip-win2 device,
/// preferring the one the AirPods are paired on. `Err` with `NOT_USB` or `NO_ADAPTER` when there is none.
pub(crate) fn find() -> Result<String, &'static str> {
    if let Some(stored) = stored_instance()
        && is_present(&stored)
    {
        return Ok(stored);
    }
    // A previously bound adapter that is back runs on WinUSB, so Windows does not list it as a radio.
    for bound in bound_instances() {
        if is_present(&bound) && is_on_win_usb(&bound) {
            return Ok(bound);
        }
    }
    let mut candidates = Vec::new();
    let mut reason = NO_ADAPTER;
    for path in interfaces(&RADIO_INTERFACE, None) {
        let Some(id) = interface_instance(&path) else {
            continue;
        };
        if !starts_with_ci(&id, r"USB\VID_") {
            log::info!(target: "radio", "adapter {id} is not connected over USB");
            reason = NOT_USB;
            continue;
        }
        if is_virtual(&id) {
            continue;
        }
        candidates.push(id);
    }
    if candidates.is_empty() {
        return Err(reason);
    }
    // Whole USB devices first; a combined device's Bluetooth function only when there is no other.
    candidates.sort_by_key(|id| is_function(id));
    for id in &candidates {
        if has_descendant(id, AAP_PREFIX, 3) {
            return Ok(id.clone());
        }
    }
    Ok(candidates.swap_remove(0))
}

/// The adapter is one function of a combined (composite) USB device: `USB\VID_x&PID_y&MI_nn\...`.
pub(crate) fn is_function(instance_id: &str) -> bool {
    find_ci(instance_id, "&MI_").is_some()
}

/// Re-plugs the adapter by cycling its hub port, so it starts on its installed driver even while
/// something has it open. False when the hub refused.
pub(crate) fn cycle_port(instance_id: &str) -> bool {
    const IOCTL_USB_HUB_CYCLE_PORT: u32 = 0x0022_0444;
    let Some(mut dev) = locate(instance_id, 0) else {
        return false;
    };
    // A function sits below its combined device (usbccgp), which owns the hub port: the whole device
    // is re-plugged.
    if is_function(instance_id)
        && let Some(composite) = parent(dev)
    {
        dev = composite;
    }
    let Some(hub) = parent(dev) else {
        return false;
    };
    let Some(hub_id) = instance_id_of(hub) else {
        return false;
    };
    let mut port = 0u32;
    let mut size = 4u32;
    // SAFETY: CM_DRP_ADDRESS (the hub port) is a DWORD; `port` holds `size` bytes.
    let cr = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            dev,
            CM_DRP_ADDRESS,
            ptr::null_mut(),
            (&raw mut port).cast(),
            &mut size,
            0,
        )
    };
    if cr != 0 || port == 0 {
        return false;
    }
    for path in interfaces(&HUB_INTERFACE, Some(&hub_id)) {
        let name = wide(&path);
        // SAFETY: `name` is NUL-terminated; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                0x4000_0000, // GENERIC_WRITE
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // USB_CYCLE_PORT_PARAMS: ConnectionIndex, StatusReturned.
        let mut p = [port, 0u32];
        let mut returned = 0u32;
        // SAFETY: `p` is 8 bytes, used as both input and output; synchronous.
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_USB_HUB_CYCLE_PORT,
                p.as_ptr().cast(),
                8,
                p.as_mut_ptr().cast(),
                8,
                &mut returned,
                ptr::null_mut(),
            )
        } != 0;
        // SAFETY: reads the last error before any other call.
        let error = unsafe { GetLastError() };
        // SAFETY: closes the handle opened above.
        unsafe { CloseHandle(handle) };
        log::info!(
            "radio: re-plugged {instance_id} (hub {hub_id} port {port}): {}",
            if ok {
                "ok".to_owned()
            } else {
                format!("Win32 error {error}")
            }
        );
        return ok;
    }
    false
}

/// Every device instance id below `HKLM\SYSTEM\CurrentControlSet\Enum` (enumerator\device\instance).
fn all_instances(root: &Key) -> Vec<String> {
    let mut all = Vec::new();
    for enumerator in root.subkey_names().unwrap_or_default() {
        let Some(e) = root.open_sub(&enumerator).ok().flatten() else {
            continue;
        };
        for device in e.subkey_names().unwrap_or_default() {
            let Some(d) = e.open_sub(&device).ok().flatten() else {
                continue;
            };
            for instance in d.subkey_names().unwrap_or_default() {
                all.push(format!(r"{enumerator}\{device}\{instance}"));
            }
        }
    }
    all
}

/// The nodes below `id` to forget, children first so a parent comes after its subtree; `take` marks
/// a subtree to forget, else only audio profile nodes (and what is below them) are taken. Children
/// are found through their parent's `ParentIdPrefix`.
fn collect_subtree(
    all: &[String],
    parent_id_prefix: &dyn Fn(&str) -> Option<String>,
    id: &str,
    take: bool,
    found: &mut Vec<String>,
) {
    let Some(prefix) = parent_id_prefix(id) else {
        return;
    };
    let wanted = format!("{prefix}&");
    for child in all {
        let instance = &child[child.rfind('\\').map_or(0, |i| i + 1)..];
        if starts_with_ci(instance, &wanted) {
            let take_child = take || is_audio_profile(child);
            collect_subtree(all, parent_id_prefix, child, take_child, found);
            if take_child {
                found.push(child.clone());
            }
        }
    }
}

/// The nodes `forget_hidden_subtree` considers, present or not (read-only).
fn subtree(instance_id: &str, include_root: bool, audio_only: bool) -> Vec<String> {
    let Some(root) = Key::open(ENUM_KEY).ok().flatten() else {
        return Vec::new();
    };
    let all = all_instances(&root);
    let prefix_of = |id: &str| {
        root.open_sub(id)
            .ok()
            .flatten()
            .and_then(|k| k.string("ParentIdPrefix"))
    };
    let mut found = Vec::new();
    collect_subtree(&all, &prefix_of, instance_id, !audio_only, &mut found);
    if include_root {
        found.push(instance_id.to_owned());
    }
    found
}

/// Forgets non-present nodes below `instance_id`, as Windows numbers a new device ("2- AirPods Pro")
/// while a node of the same name exists. `audio_only` keeps device, HID and LE nodes, whose removal
/// can unpair them. Present nodes are never touched; returns how many were removed.
pub(crate) fn forget_hidden_subtree(
    instance_id: &str,
    include_root: bool,
    audio_only: bool,
) -> usize {
    let mut removed = 0;
    for id in subtree(instance_id, include_root, audio_only) {
        // Hidden only: a normal locate fails, a phantom locate succeeds.
        if locate(&id, 0).is_none()
            && let Some(dev) = locate(&id, CM_LOCATE_DEVNODE_PHANTOM)
            // SAFETY: uninstalls a phantom devnode.
            && unsafe { CM_Uninstall_DevNode(dev, 0) } == 0
        {
            removed += 1;
        }
    }
    removed
}

/// The Device ID Windows puts in an LE device's node name
/// (`..._Dev_VID&<source><vid>_PID&<pid>_REV&<rev>_<address>`).
#[derive(Debug, PartialEq, Eq)]
struct LeDeviceId<'a> {
    source: u32,
    vid: u32,
    pid: u32,
    rev: u32,
    address: &'a str,
}

/// Matches `_Dev_VID&(?<source>[0-9a-f]{2})(?<vid>[0-9a-f]{4})_PID&(?<pid>[0-9a-f]{4})_REV&(?<rev>[0-9a-f]{4})_(?<address>[0-9a-f]{12})$`,
/// case-insensitive.
fn le_device_id(name: &str) -> Option<LeDeviceId<'_>> {
    const LENGTH: usize = 46;
    if name.len() < LENGTH || !name.is_char_boundary(name.len() - LENGTH) {
        return None;
    }
    let tail = &name[name.len() - LENGTH..];
    let hex = |s: &str| {
        (s.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(s, 16).ok())
            .flatten()
    };
    let literal = |at: usize, text: &str| tail[at..at + text.len()].eq_ignore_ascii_case(text);
    if !(literal(0, "_Dev_VID&")
        && literal(15, "_PID&")
        && literal(24, "_REV&")
        && literal(33, "_"))
    {
        return None;
    }
    let address = &tail[34..];
    if !address.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(LeDeviceId {
        source: hex(&tail[9..11])?,
        vid: hex(&tail[11..15])?,
        pid: hex(&tail[20..24])?,
        rev: hex(&tail[29..33])?,
        address,
    })
}

/// Copies the Device ID of LE devices paired on the virtual adapter from their node names into the
/// pairing, where Windows stores it only for the native adapter; without it their HID part fails to
/// start. Returns how many.
pub(crate) fn carry_le_device_ids() -> io::Result<usize> {
    let services = Key::open(&format!(r"{ENUM_KEY}\BTHLEDevice"))?;
    let paired = Key::open_writable(PAIRED_DEVICES_KEY)?;
    let (Some(services), Some(paired)) = (services, paired) else {
        return Ok(0);
    };
    let mut carried = 0;
    for name in services.subkey_names()? {
        let Some(m) = le_device_id(&name) else {
            continue;
        };
        let Some(device) = paired.open_sub_writable(m.address)? else {
            continue;
        };
        if device.value("VID")?.is_some() {
            continue;
        }
        device.set_dword("VIDType", m.source)?;
        device.set_dword("VID", m.vid)?;
        device.set_dword("PID", m.pid)?;
        device.set_dword("Version", m.rev)?;
        carried += 1;
    }
    Ok(carried)
}

/// `BTHLE\DEV_...` or `BTHENUM\DEV_...`: a Bluetooth device node.
fn is_bluetooth_device(id: &str) -> bool {
    starts_with_ci(id, r"BTHLE\DEV_") || starts_with_ci(id, r"BTHENUM\DEV_")
}

/// Forgets the hidden twins on the other adapter of a device removed in Settings, which would keep
/// its pairing alive. Ignores devices that are only not present; returns how many nodes were forgotten.
pub(crate) fn forget_twins_of_removed(removed_id: &str) -> usize {
    let Some(slash) = removed_id.rfind('\\') else {
        return 0;
    };
    let device = &removed_id[..slash];
    if !is_bluetooth_device(device) {
        return 0;
    }
    let Some(instances) = Key::open(&format!(r"{ENUM_KEY}\{device}")).ok().flatten() else {
        return 0;
    };
    if instances
        .open_sub(&removed_id[slash + 1..])
        .ok()
        .flatten()
        .is_some()
    {
        return 0;
    }
    let mut forgotten = 0;
    for instance in instances.subkey_names().unwrap_or_default() {
        let twin = format!(r"{device}\{instance}");
        if !is_present(&twin) {
            forgotten += forget_hidden_subtree(&twin, true, false);
        }
    }
    forgotten
}

/// A Configuration Manager notification; unregistered on drop (which waits for running callbacks).
pub(crate) struct DeviceWatch {
    notify: HCMNOTIFICATION,
    context: *mut c_void,
    free: unsafe fn(*mut c_void),
}

// SAFETY: the notification handle and the context (Send + Sync callbacks) may move between threads.
unsafe impl Send for DeviceWatch {}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        if !self.notify.is_null() {
            // SAFETY: registered by CM_Register_Notification; never called from its own callback.
            unsafe { CM_Unregister_Notification(self.notify) };
        }
        // SAFETY: no callback can run any more; the context was boxed by `register`.
        unsafe { (self.free)(self.context) };
    }
}

unsafe fn free_box<T>(p: *mut c_void) {
    // SAFETY: `p` came from Box::<T>::into_raw in `register`.
    drop(unsafe { Box::from_raw(p.cast::<T>()) });
}

type Callback = unsafe extern "system" fn(
    HCMNOTIFICATION,
    *const c_void,
    i32,
    *const CM_NOTIFY_EVENT_DATA,
    u32,
) -> u32;

fn register<T>(
    filter: &CM_NOTIFY_FILTER,
    context: T,
    callback: Callback,
    what: &str,
) -> DeviceWatch {
    let context = Box::into_raw(Box::new(context)).cast::<c_void>();
    let mut notify: HCMNOTIFICATION = ptr::null_mut();
    // SAFETY: the filter is initialized; the context stays alive until the watch is dropped.
    let cr = unsafe { CM_Register_Notification(filter, context, Some(callback), &mut notify) };
    if cr != 0 {
        log::warn!(target: "radio", "{what} not watched: CONFIGRET {cr}");
        notify = ptr::null_mut();
    }
    DeviceWatch {
        notify,
        context,
        free: free_box::<T>,
    }
}

type RemovedCallback = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;

/// Calls `on_removed` on its own thread for every Bluetooth device node Windows removes; an error it
/// returns is logged.
pub(crate) fn watch_removed_bluetooth_devices(
    on_removed: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
) -> DeviceWatch {
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: 0x2,    // CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES
        FilterType: 2, // CM_NOTIFY_FILTER_TYPE_DEVICEINSTANCE
        ..Default::default()
    };
    let callback: RemovedCallback = Arc::new(on_removed);
    register(
        &filter,
        callback,
        on_instance_notify,
        "removed Bluetooth devices",
    )
}

unsafe extern "system" fn on_instance_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: i32,
    data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED; CM_NOTIFY_EVENT_DATA has the instance id at offset 8.
    if action == 9 {
        // SAFETY: Windows passes a NUL-terminated instance id there for this action.
        let id = unsafe { wide_at(data.cast::<u8>().add(8).cast::<u16>()) };
        if is_bluetooth_device(&id) {
            // SAFETY: the context is the RemovedCallback boxed by `register`, alive while registered.
            let callback = unsafe { &*context.cast::<RemovedCallback>() }.clone();
            std::thread::spawn(move || {
                if let Err(e) = callback(&id) {
                    log::warn!(target: "radio", "removed device {id}: {e}");
                }
            });
        }
    }
    0
}

/// A NUL-terminated UTF-16 string.
unsafe fn wide_at(p: *const u16) -> String {
    let mut n = 0;
    // SAFETY: the caller guarantees a terminating NUL.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` characters were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// Classic Bluetooth audio profiles: Windows creates one node per profile of a paired device,
/// `BTHENUM\{<16-bit UUID>-0000-1000-8000-00805f9b34fb}_...`, and the audio endpoints below them.
const AUDIO_PROFILES: [&str; 10] = [
    "0000110a", "0000110b", // A2DP source, sink
    "0000110c", "0000110e", "0000110f", // AVRCP target, remote control, controller
    "0000111e", "0000111f", // Hands-Free, Hands-Free gateway
    "00001108", "00001112", "00001131", // Headset, headset gateway, headset HS
];

fn is_audio_profile(instance_id: &str) -> bool {
    if !starts_with_ci(instance_id, r"BTHENUM\{") || instance_id.len() < 17 {
        return false;
    }
    let Some(uuid) = instance_id.get(9..17) else {
        return false;
    };
    AUDIO_PROFILES.iter().any(|p| uuid.eq_ignore_ascii_case(p))
}

/// The registry key of the adapter's USB model (for a function, the whole device's), below Enum.
fn model_of(instance_id: &str) -> &str {
    let device = &instance_id[..instance_id.rfind('\\').unwrap_or(instance_id.len())];
    match find_ci(device, "&MI_") {
        Some(function) => &device[..function],
        None => device,
    }
}

/// Other nodes of the adapter's USB model (for a function, the whole device's), e.g. the virtual adapter's.
pub(crate) fn other_instances(instance_id: &str) -> Vec<String> {
    let device = model_of(instance_id);
    let Some(key) = Key::open(&format!(r"{ENUM_KEY}\{device}")).ok().flatten() else {
        return Vec::new();
    };
    key.subkey_names()
        .unwrap_or_default()
        .into_iter()
        .map(|instance| format!(r"{device}\{instance}"))
        .filter(|id| !id.eq_ignore_ascii_case(instance_id))
        .collect()
}

/// Binds the in-box WinUSB driver. Returns whether Windows asked for a restart.
pub(crate) fn bind_win_usb(instance_id: &str) -> io::Result<bool> {
    log::info!(target: "radio", "binding WinUSB to {instance_id}");
    if is_function(instance_id) {
        let key = Key::create(&format!(r"{ENUM_KEY}\{instance_id}\Device Parameters"))?;
        key.set_multi_string("DeviceInterfaceGUIDs", &[FUNCTION_INTERFACE.to_owned()])?;
    }
    install(instance_id, true)
}

/// Installs the best-ranked compatible (native) driver again. Returns whether Windows asked for a restart.
pub(crate) fn restore_native(instance_id: &str) -> io::Result<bool> {
    log::info!(target: "radio", "restoring the native driver on {instance_id}");
    install(instance_id, false)
}

/// Sets CONFIGFLAG_REINSTALL on an unplugged instance, so Windows installs its native driver on re-plug.
pub(crate) fn mark_for_reinstall(instance_id: &str) -> bool {
    const CONFIGFLAG_REINSTALL: u32 = 0x20;
    let Some(dev) = locate(instance_id, CM_LOCATE_DEVNODE_PHANTOM) else {
        return false;
    };
    let mut flags = 0u32;
    let mut size = 4u32;
    // No ConfigFlags value yet reads as 0.
    // SAFETY: ConfigFlags is a DWORD; `flags` holds `size` bytes.
    unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            dev,
            CM_DRP_CONFIGFLAGS,
            ptr::null_mut(),
            (&raw mut flags).cast(),
            &mut size,
            0,
        )
    };
    flags |= CONFIGFLAG_REINSTALL;
    // SAFETY: writes the DWORD back.
    unsafe {
        CM_Set_DevNode_Registry_PropertyW(dev, CM_DRP_CONFIGFLAGS, (&raw const flags).cast(), 4, 0)
            == 0
    }
}

/// A device information set, destroyed on drop.
struct DevInfoSet(HDEVINFO);

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        // SAFETY: created by SetupDiCreateDeviceInfoList, destroyed once.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn win32<T>(ok: bool, value: T) -> io::Result<T> {
    if ok {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn install(instance_id: &str, win_usb: bool) -> io::Result<bool> {
    const SPDIT_CLASSDRIVER: u32 = 1;
    const SPDIT_COMPATDRIVER: u32 = 2;
    const DI_ENUMSINGLEINF: u32 = 0x0001_0000;
    const DI_FLAGSEX_ALLOWEXCLUDEDDRVS: u32 = 0x0000_0800;
    const SPDRP_CLASSGUID: u32 = 0x8;
    const DIF_SELECTBESTCOMPATDRV: u32 = 0x17;
    // SAFETY: no class filter or window.
    let set = unsafe { SetupDiCreateDeviceInfoList(ptr::null(), ptr::null_mut()) };
    if set == -1 {
        return Err(io::Error::last_os_error());
    }
    let set = DevInfoSet(set);
    let id = wide(instance_id);
    let mut dev = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: `id` is NUL-terminated; `dev` is sized.
    win32(
        unsafe { SetupDiOpenDeviceInfoW(set.0, id.as_ptr(), ptr::null_mut(), 0, &mut dev) } != 0,
        (),
    )?;
    // SAFETY: SP_DEVINSTALL_PARAMS_W is plain data.
    let mut p: SP_DEVINSTALL_PARAMS_W = unsafe { std::mem::zeroed() };
    p.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
    // SAFETY: `p` is sized.
    win32(
        unsafe { SetupDiGetDeviceInstallParamsW(set.0, &dev, &mut p) } != 0,
        (),
    )?;
    let mut kind = SPDIT_COMPATDRIVER;
    if win_usb {
        p.Flags |= DI_ENUMSINGLEINF;
        p.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "%SystemRoot%".into());
        let path: Vec<u16> = format!(r"{root}\INF\winusb.inf").encode_utf16().collect();
        p.DriverPath = [0; 260];
        for (dst, src) in p.DriverPath.iter_mut().zip(path) {
            *dst = src;
        }
        kind = SPDIT_CLASSDRIVER;
        // WinUSB is a class driver of setup class USBDevice; the adapter is class Bluetooth. Switch the
        // class first, as Device Manager's "pick from a list" does. The native driver brings its own
        // class back.
        let guid: Vec<u8> = wide(USB_DEVICE_CLASS_TEXT)
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        // SAFETY: the buffer is the class GUID as a NUL-terminated string.
        win32(
            unsafe {
                SetupDiSetDeviceRegistryPropertyW(
                    set.0,
                    &mut dev,
                    SPDRP_CLASSGUID,
                    guid.as_ptr(),
                    guid.len() as u32,
                )
            } != 0,
            (),
        )?;
        dev.ClassGuid = USB_DEVICE_CLASS;
    }
    // SAFETY: `p` and `dev` are initialized.
    win32(
        unsafe { SetupDiSetDeviceInstallParamsW(set.0, &dev, &p) } != 0,
        (),
    )?;
    // SAFETY: as above.
    win32(
        unsafe { SetupDiBuildDriverInfoList(set.0, &mut dev, kind) } != 0,
        (),
    )?;
    let new_info = || {
        // SAFETY: SP_DRVINFO_DATA_V2_W is plain data.
        let mut d: SP_DRVINFO_DATA_V2_W = unsafe { std::mem::zeroed() };
        d.cbSize = size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
        d
    };
    if win_usb {
        let mut pick = None;
        for i in 0.. {
            let mut di = new_info();
            // SAFETY: `di` is sized.
            if unsafe { SetupDiEnumDriverInfoW(set.0, &dev, kind, i, &mut di) } == 0 {
                break;
            }
            if find_ci(&from_wide(&di.Description), "WinUsb").is_some() {
                pick = Some(di);
                break;
            }
        }
        let Some(mut selected) = pick else {
            return Err(io::Error::other(
                "winusb.inf offers no WinUsb Device driver",
            ));
        };
        // SAFETY: `selected` came from SetupDiEnumDriverInfoW for this device.
        win32(
            unsafe { SetupDiSetSelectedDriverW(set.0, &mut dev, &mut selected) } != 0,
            (),
        )?;
    } else {
        // SAFETY: `dev` is in `set`.
        win32(
            unsafe { SetupDiCallClassInstaller(DIF_SELECTBESTCOMPATDRV, set.0, &dev) } != 0,
            (),
        )?;
    }
    let mut chosen = new_info();
    // SAFETY: `chosen` is sized.
    win32(
        unsafe { SetupDiGetSelectedDriverW(set.0, &dev, &mut chosen) } != 0,
        (),
    )?;
    let mut reboot = 0;
    // SAFETY: `dev` and `chosen` belong to `set`.
    win32(
        unsafe { DiInstallDevice(ptr::null_mut(), set.0, &dev, &chosen, 0, &mut reboot) } != 0,
        (),
    )?;
    log::info!(
        "radio: installed \"{}\" on {instance_id}, restart needed: {}",
        from_wide(&chosen.Description),
        reboot != 0
    );
    Ok(reboot != 0)
}

/// usbip-win2's virtual devices hang under its UDE host controller (service usbip2_ude).
fn is_virtual(instance_id: &str) -> bool {
    let Some(mut dev) = locate(instance_id, 0) else {
        return false;
    };
    for _ in 0..4 {
        let Some(p) = parent(dev) else {
            break;
        };
        if service_of(p).is_some_and(|s| s.eq_ignore_ascii_case("usbip2_ude")) {
            return true;
        }
        dev = p;
    }
    false
}

fn has_descendant(instance_id: &str, prefix: &str, depth: u32) -> bool {
    fn walk(node: u32, left: u32, prefix: &str) -> bool {
        let mut child = 0u32;
        // SAFETY: `child` receives the first child.
        if left == 0 || unsafe { CM_Get_Child(&mut child, node, 0) } != 0 {
            return false;
        }
        loop {
            if instance_id_of(child).is_some_and(|id| starts_with_ci(&id, prefix))
                || walk(child, left - 1, prefix)
            {
                return true;
            }
            let mut sibling = 0u32;
            // SAFETY: `sibling` receives the next sibling.
            if unsafe { CM_Get_Sibling(&mut sibling, child, 0) } != 0 {
                return false;
            }
            child = sibling;
        }
    }
    locate(instance_id, 0).is_some_and(|dev| walk(dev, depth, prefix))
}

fn parent(dev: u32) -> Option<u32> {
    let mut p = 0u32;
    // SAFETY: `p` receives the parent devnode.
    (unsafe { CM_Get_Parent(&mut p, dev, 0) } == 0).then_some(p)
}

fn service_of_instance(instance_id: &str) -> Option<String> {
    locate(instance_id, 0).and_then(service_of)
}

fn service_of(dev: u32) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds `size` bytes.
    let cr = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            dev,
            CM_DRP_SERVICE,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
            0,
        )
    };
    (cr == 0).then(|| from_wide(&buf))
}

fn instance_id_of(dev: u32) -> Option<String> {
    let mut buf = [0u16; 201];
    // SAFETY: `buf` holds 201 characters.
    (unsafe { CM_Get_Device_IDW(dev, buf.as_mut_ptr(), 201, 0) } == 0).then(|| from_wide(&buf))
}

/// The device instance id behind a device interface path.
fn interface_instance(path: &str) -> Option<String> {
    let key = DEVPROPKEY {
        fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57),
        pid: 256,
    };
    let path = wide(path);
    let mut id = [0u16; 201];
    let mut size = (id.len() * 2) as u32;
    let mut kind = 0u32;
    // SAFETY: `path` is NUL-terminated; `id` holds `size` bytes.
    let cr = unsafe {
        CM_Get_Device_Interface_PropertyW(
            path.as_ptr(),
            &key,
            &mut kind,
            id.as_mut_ptr().cast(),
            &mut size,
            0,
        )
    };
    // DEVPROP_TYPE_STRING.
    (cr == 0 && kind == 0x12).then(|| from_wide(&id))
}

/// Present device interfaces of a class, optionally of one device.
fn interfaces(class: &GUID, device_id: Option<&str>) -> Vec<String> {
    let id = device_id.map(wide);
    let id_ptr = id.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    let mut length = 0u32;
    // SAFETY: `id_ptr` is null or NUL-terminated.
    if unsafe { CM_Get_Device_Interface_List_SizeW(&mut length, class, id_ptr, 0) } != 0
        || length <= 1
    {
        return Vec::new();
    }
    let mut buffer = vec![0u16; length as usize];
    // SAFETY: `buffer` holds `length` characters.
    if unsafe { CM_Get_Device_Interface_ListW(class, id_ptr, buffer.as_mut_ptr(), length, 0) } != 0
    {
        return Vec::new();
    }
    split_multi(&buffer)
}

/// A list of NUL-terminated strings (ending in an empty one).
fn split_multi(buffer: &[u16]) -> Vec<String> {
    buffer
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

type RemovalContext = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// Runs `on_remove` once when Windows wants to remove the device behind `handle`. It must close the
/// handle before returning, or Windows refuses the removal; drop the watch only after that.
pub(crate) fn watch_removal(
    handle: HANDLE,
    on_remove: impl FnOnce() + Send + 'static,
) -> DeviceWatch {
    let mut filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        FilterType: 1, // CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE
        ..Default::default()
    };
    filter.u.DeviceHandle.hTarget = handle;
    let context: RemovalContext = Mutex::new(Some(Box::new(on_remove)));
    register(
        &filter,
        context,
        on_removal_notify,
        "removal of the adapter",
    )
}

unsafe extern "system" fn on_removal_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: i32,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // CM_NOTIFY_ACTION_DEVICEQUERYREMOVE (2) or DEVICEREMOVEPENDING (4, already unplugged).
    if action == 2 || action == 4 {
        // SAFETY: the context is the RemovalContext boxed by `register`, alive while registered.
        let context = unsafe { &*context.cast::<RemovalContext>() };
        let fire = context.lock().map(|mut f| f.take()).unwrap_or(None);
        if let Some(fire) = fire
            && catch_unwind(AssertUnwindSafe(fire)).is_err()
        {
            log::error!(target: "radio", "letting the adapter go failed");
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn functions_and_paths() {
        assert!(is_function(r"USB\VID_0E8D&PID_0616&MI_00\7&1234&0&0000"));
        assert!(is_function(r"usb\vid_05ac&pid_8290&mi_02\x"));
        assert!(!is_function(r"USB\VID_8087&PID_0026\5&ABC&0&10"));
        assert_eq!(
            device_path(r"USB\VID_8087&PID_0026\5&ABC&0&10"),
            r"\\?\USB#VID_8087&PID_0026#5&ABC&0&10#{a5dcbf10-6530-11d2-901f-00c04fb951ed}"
        );
        assert_eq!(
            device_path(r"USB\VID_0E8D&PID_0616&MI_00\7&1234&0&0000"),
            r"\\?\USB#VID_0E8D&PID_0616&MI_00#7&1234&0&0000#{7b3c9a52-6e1d-4f0b-9c2a-5d8e1f4a6b37}"
        );
    }

    #[test]
    fn usb_model_keys() {
        assert_eq!(
            model_of(r"USB\VID_8087&PID_0026\5&ABC&0&10"),
            r"USB\VID_8087&PID_0026"
        );
        assert_eq!(
            model_of(r"USB\VID_0E8D&PID_0616&MI_00\7&1234&0&0000"),
            r"USB\VID_0E8D&PID_0616"
        );
        assert_eq!(
            model_of(r"USB\VID_0E8D&PID_0616&mi_00\7&1234"),
            r"USB\VID_0E8D&PID_0616"
        );
    }

    #[test]
    fn audio_profiles() {
        assert!(is_audio_profile(
            r"BTHENUM\{0000110b-0000-1000-8000-00805f9b34fb}_VID&0001004c_PID&2014\8&1&0"
        ));
        assert!(is_audio_profile(
            r"bthenum\{0000111E-0000-1000-8000-00805f9b34fb}_x\y"
        ));
        assert!(!is_audio_profile(
            r"BTHENUM\{00001124-0000-1000-8000-00805f9b34fb}_x\y"
        ));
        assert!(!is_audio_profile(
            r"BTHENUM\DEV_001122334455\8&1&0&BLUETOOTHDEVICE_001122334455"
        ));
        assert!(!is_audio_profile(r"BTHENUM\{0000"));
        assert!(!is_audio_profile(
            r"BTHLE\{0000110b-0000-1000-8000-00805f9b34fb}"
        ));
    }

    #[test]
    fn le_device_ids() {
        let name =
            "{00001812-0000-1000-8000-00805f9b34fb}_Dev_VID&02046d_PID&b023_REV&0007_d1a2b3c4d5e6";
        assert_eq!(
            le_device_id(name),
            Some(LeDeviceId {
                source: 2,
                vid: 0x046d,
                pid: 0xb023,
                rev: 7,
                address: "d1a2b3c4d5e6"
            })
        );
        assert_eq!(
            le_device_id("x_dev_vid&01004C_pid&2014_rev&0100_A1B2C3D4E5F6")
                .map(|m| (m.source, m.vid, m.address)),
            Some((1, 0x004C, "A1B2C3D4E5F6"))
        );
        assert_eq!(
            le_device_id("_Dev_VID&02046d_PID&b023_REV&0007_d1a2b3c4d5e"),
            None
        );
        assert_eq!(
            le_device_id("_Dev_VID&02046d_PID&b023_REV&0007_d1a2b3c4d5eg"),
            None
        );
        assert_eq!(
            le_device_id("_Dev_VID&02046d_PID&b023_REX&0007_d1a2b3c4d5e6"),
            None
        );
        assert_eq!(
            le_device_id("_Dev_VID&02046d_PID&b023_REV&0007_d1a2b3c4d5e6\\"),
            None
        );
    }

    #[test]
    fn bluetooth_device_nodes() {
        assert!(is_bluetooth_device(r"BTHLE\DEV_A1B2C3D4E5F6"));
        assert!(is_bluetooth_device(r"bthenum\dev_a1b2c3d4e5f6"));
        assert!(!is_bluetooth_device(
            r"BTHENUM\{0000110b-0000-1000-8000-00805f9b34fb}_x"
        ));
        assert_eq!(forget_twins_of_removed(r"USB\VID_1\x"), 0);
        assert_eq!(forget_twins_of_removed("no-slash"), 0);
    }

    #[test]
    fn subtree_collection() {
        // Adapter (prefix 6&a) -> device node (7&b) -> profiles: A2DP sink (prefix 8&c, with an endpoint
        // below it) and HID; an unrelated node.
        let all: Vec<String> = [
            r"USB\VID_1&PID_2\ADAPTER",
            r"BTHENUM\DEV_X\6&a&0&BLUETOOTHDEVICE_X",
            r"BTHENUM\{0000110b-0000-1000-8000-00805f9b34fb}_X\7&b&0&X_C00000000",
            r"BTHENUM\{00001124-0000-1000-8000-00805f9b34fb}_X\7&b&1&X_C00000000",
            r"SWD\MMDEVAPI\8&c&0",
            r"BTHENUM\DEV_Y\9&z&0",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let prefixes: HashMap<&str, &str> = HashMap::from([
            (r"USB\VID_1&PID_2\ADAPTER", "6&a"),
            (r"BTHENUM\DEV_X\6&a&0&BLUETOOTHDEVICE_X", "7&b"),
            (
                r"BTHENUM\{0000110b-0000-1000-8000-00805f9b34fb}_X\7&b&0&X_C00000000",
                "8&c",
            ),
        ]);
        let prefix_of = |id: &str| prefixes.get(id).map(|p| p.to_string());
        let mut audio = Vec::new();
        collect_subtree(
            &all,
            &prefix_of,
            r"USB\VID_1&PID_2\ADAPTER",
            false,
            &mut audio,
        );
        assert_eq!(audio, vec![all[4].clone(), all[2].clone()]);
        let mut everything = Vec::new();
        collect_subtree(
            &all,
            &prefix_of,
            r"USB\VID_1&PID_2\ADAPTER",
            true,
            &mut everything,
        );
        assert_eq!(
            everything,
            vec![
                all[4].clone(),
                all[2].clone(),
                all[3].clone(),
                all[1].clone()
            ]
        );
        let mut none = Vec::new();
        collect_subtree(&all, &prefix_of, r"BTHENUM\DEV_Y\9&z&0", true, &mut none);
        assert!(none.is_empty());
    }

    #[test]
    fn multi_strings() {
        let b: Vec<u16> = "a\0bc\0\0".encode_utf16().collect();
        assert_eq!(split_multi(&b), vec!["a".to_string(), "bc".to_string()]);
        assert!(split_multi(&[0]).is_empty());
    }

    #[test]
    fn notify_filter_size() {
        assert_eq!(size_of::<CM_NOTIFY_FILTER>(), 416);
    }

    /// Masks the instance part (which may be a serial number) of an instance id.
    fn mask(id: &str) -> String {
        match id.rfind('\\') {
            Some(i) => format!(r"{}\<masked>", &id[..i]),
            None => "<masked>".into(),
        }
    }

    /// Read-only look at this machine's adapter: nothing is installed, switched, cycled or written.
    #[test]
    #[ignore = "reads this machine's devices and registry"]
    fn live_read_adapter_state() {
        let radios: Vec<String> = interfaces(&RADIO_INTERFACE, None)
            .iter()
            .filter_map(|p| interface_instance(p))
            .collect();
        println!("radio interfaces: {}", radios.len());
        for id in &radios {
            println!(
                "  radio {}: function {}, virtual {}, on WinUSB {}, AAP device below {}",
                mask(id),
                is_function(id),
                is_virtual(id),
                is_on_win_usb(id),
                has_descendant(id, AAP_PREFIX, 3)
            );
        }
        println!("stored instance: {:?}", stored_instance().map(|s| mask(&s)));
        println!(
            "bound instances: {:?}",
            bound_instances()
                .iter()
                .map(|s| mask(s))
                .collect::<Vec<_>>()
        );
        match find() {
            Ok(id) => {
                println!("find: {}", mask(&id));
                println!(
                    "  present {}, disabled {}, on WinUSB {}, bound to WinUSB {}, needs restart {}",
                    is_present(&id),
                    is_disabled(&id),
                    is_on_win_usb(&id),
                    bound_to_win_usb(&id),
                    needs_restart(&id)
                );
                let state = describe_state(&id);
                println!("  state: {state}");
                println!(
                    "  device path ends with {}",
                    &device_path(&id)[device_path(&id).rfind('#').unwrap()..]
                );
                println!(
                    "  other instances of the model: {}",
                    other_instances(&id).len()
                );
                let nodes = subtree(&id, false, true);
                let hidden = nodes.iter().filter(|n| !is_present(n)).count();
                println!(
                    "  audio nodes below: {}, of which not present: {hidden}",
                    nodes.len()
                );
            }
            Err(reason) => println!("find: none ({reason})"),
        }
    }
}
