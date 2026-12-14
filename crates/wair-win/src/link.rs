//! Paired AirPods (devices with a present AAP service devnode) and their ACL link state
//! (`BluetoothLink.cs`), driven by HCI events, radio arrival and removal and devnode
//! notifications, without polling.
//!
//! Notifications arrive on configuration-manager threads; the blocking work they start (device
//! queries, registrations) runs in order on one worker thread. The listener runs on either.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use wair_core::connection::LinkDevice;
use windows_sys::Win32::Devices::Bluetooth::GUID_BLUETOOTH_HCI_EVENT;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICECUSTOMEVENT, CM_NOTIFY_ACTION_DEVICEINSTANCEENUMERATED, CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED,
    CM_NOTIFY_ACTION_DEVICEINSTANCESTARTED, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL, CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES, CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
    CM_NOTIFY_FILTER_TYPE_DEVICEINSTANCE, CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CM_Unregister_Notification,
    CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::core::GUID;

use crate::bluetooth::{self, AAP_SERVICE_PREFIX, RADIO_INTERFACE, guid_eq};

/// What the link reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    /// The ACL link of a listed pair went up or down.
    Changed(u64, bool),
    /// A pair was paired or unpaired (its first AAP service devnode appeared or its last one went).
    DevicesChanged,
    /// A radio arrived (plugged in or switched back on): the BLE scan needs a restart.
    RadioArrived,
}

// CM_NOTIFY_EVENT_DATA (x64): EventGuid/ClassGuid @8, SymbolicLink @24 (interface), NameOffset @24,
// DataSize @28, Data @32 (handle), InstanceId @8 (instance).
const GUID_OFFSET: usize = 8;
const SYMBOLIC_LINK_OFFSET: usize = 24;
const DATA_SIZE_OFFSET: usize = 28;
const DATA_OFFSET: usize = 32;
const INSTANCE_ID_OFFSET: usize = 8;

/// A registration, unregistered by its owner.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Notify(HCMNOTIFICATION);

// SAFETY: a registration handle is an opaque token usable from any thread; it is only passed
// to CM_Unregister_Notification, once, by its owner.
unsafe impl Send for Notify {}
unsafe impl Sync for Notify {}

impl Notify {
    fn unregister(self) {
        // SAFETY: registered and not yet unregistered; waits for running callbacks.
        unsafe { CM_Unregister_Notification(self.0) };
    }
}

struct Entry {
    /// Present AAP service devnodes of the pair (one per radio it is paired on), uppercase.
    instance_ids: HashSet<String>,
    name: String,
    product_id: u16,
    up: bool,
}

#[derive(Default)]
struct State {
    devices: HashMap<u64, Entry>,
    radios: HashMap<String, Notify>,
    disposed: bool,
}

enum Work {
    AddRadio(String),
    RemoveRadio(Notify),
    AddDevice(String),
    RemoveDevice(String),
}

type Listener = Box<dyn Fn(LinkEvent) + Send + Sync>;

struct Inner {
    state: Mutex<State>,
    listener: Listener,
    work: Mutex<Option<Sender<Work>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

fn mac(a: u64) -> String { wair_core::mac::format(a) }

pub struct BluetoothLink {
    inner: Arc<Inner>,
    notifies: Vec<Notify>,
    worker: Option<JoinHandle<()>>,
}

impl BluetoothLink {
    /// Registers the notifications first, then reads the initial state (raising no events for it).
    pub fn start(listener: impl Fn(LinkEvent) + Send + Sync + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<Work>();
        let inner = Arc::new(Inner { state: Mutex::default(), listener: Box::new(listener), work: Mutex::new(Some(tx)) });
        let worker = {
            let inner = inner.clone();
            thread::Builder::new()
                .name("bt-link".into())
                .spawn(move || {
                    for w in rx {
                        match w {
                            Work::AddRadio(path) => {
                                inner.add_radio(path);
                                inner.emit(LinkEvent::RadioArrived);
                            }
                            Work::RemoveRadio(n) => inner.remove_radio(n),
                            Work::AddDevice(id) => inner.add_device(&id, true),
                            Work::RemoveDevice(id) => inner.remove_device(&id),
                        }
                    }
                })
                .expect("spawn")
        };
        let context = Arc::as_ptr(&inner).cast::<c_void>();
        let mut class = CM_NOTIFY_FILTER { cbSize: size_of::<CM_NOTIFY_FILTER>() as u32, FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, ..Default::default() };
        class.u.DeviceInterface.ClassGuid = RADIO_INTERFACE;
        let instances = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINSTANCE,
            ..Default::default()
        };
        let notifies: Vec<Notify> = [register(&class, context), register(&instances, context)].into_iter().flatten().collect();
        for path in bluetooth::interfaces(&RADIO_INTERFACE) {
            inner.add_radio(path);
        }
        for id in bluetooth::device_ids(AAP_SERVICE_PREFIX, true) {
            inner.add_device(&id, false);
        }
        log::info!("link start: {} notifications, {} pairs", notifies.len(), lock(&inner.state).devices.len());
        Self { inner, notifies, worker: Some(worker) }
    }

    pub fn is_up(&self, address: u64) -> bool { lock(&self.inner.state).devices.get(&address).is_some_and(|e| e.up) }

    /// The pair has a present AAP service devnode.
    pub fn is_listed(&self, address: u64) -> bool { lock(&self.inner.state).devices.contains_key(&address) }

    /// 0 when not listed or not in the Device ID record.
    pub fn product_id(&self, address: u64) -> u16 { lock(&self.inner.state).devices.get(&address).map_or(0, |e| e.product_id) }

    pub fn snapshot(&self) -> Vec<LinkDevice> {
        let mut list: Vec<LinkDevice> = lock(&self.inner.state)
            .devices
            .iter()
            .map(|(a, e)| LinkDevice { address: *a, name: e.name.clone(), up: e.up, product_id: e.product_id })
            .collect();
        list.sort_by_key(|d| d.address);
        list
    }

    /// Reads the connected flag again (after an AAP open failed with 1167: an HCI disconnect can be
    /// lost over sleep).
    pub fn recheck(&self, address: u64) {
        let up = {
            let mut s = lock(&self.inner.state);
            let Some(entry) = s.devices.get_mut(&address) else { return };
            let up = query(address).0;
            if entry.up == up {
                return;
            }
            entry.up = up;
            up
        };
        log::info!("link recheck {}: actually {}", mac(address), if up { "up" } else { "down" });
        (self.inner.listener)(LinkEvent::Changed(address, up));
    }
}

impl Drop for BluetoothLink {
    fn drop(&mut self) {
        let radios: Vec<Notify> = {
            let mut s = lock(&self.inner.state);
            s.disposed = true;
            s.radios.drain().map(|(_, n)| n).collect()
        };
        // Unregistering waits for running callbacks, so none uses the context afterwards.
        for n in self.notifies.drain(..).chain(radios) {
            n.unregister();
        }
        lock(&self.inner.work).take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn register(filter: &CM_NOTIFY_FILTER, context: *const c_void) -> Option<Notify> {
    let mut notify: HCMNOTIFICATION = ptr::null_mut();
    // SAFETY: the filter outlives the call; the context outlives the registration (see Drop).
    let r = unsafe { CM_Register_Notification(filter, context, Some(on_notify), &mut notify) };
    (r == CR_SUCCESS).then_some(Notify(notify))
}

/// Registers for the custom events (HCI link changes) of the radio at `path`.
fn register_radio(path: &str, context: *const c_void) -> Option<Notify> {
    let handle = bluetooth::open_device(path)?;
    let mut filter = CM_NOTIFY_FILTER { cbSize: size_of::<CM_NOTIFY_FILTER>() as u32, FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, ..Default::default() };
    filter.u.DeviceHandle.hTarget = handle.0;
    // The handle may be closed once registration returns.
    register(&filter, context)
}

/// Whether the pair's link is up, and its name, from the radio that has it paired.
fn query(address: u64) -> (bool, String) {
    bluetooth::find_paired(address).map_or((false, String::new()), |d| (d.connected(), d.name()))
}

/// A NUL-terminated UTF-16 string at `offset`, within `size` bytes.
///
/// SAFETY: `data` points to `size` readable bytes.
unsafe fn wide_at(data: *const u8, size: usize, offset: usize) -> String {
    let mut chars = Vec::new();
    let mut at = offset;
    while at + 2 <= size {
        // SAFETY: within `size`.
        let c = unsafe { ptr::read_unaligned(data.add(at).cast::<u16>()) };
        if c == 0 {
            break;
        }
        chars.push(c);
        at += 2;
    }
    String::from_utf16_lossy(&chars)
}

unsafe extern "system" fn on_notify(
    notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    size: u32,
) -> u32 {
    let run = std::panic::catch_unwind(|| {
        // SAFETY: the context is the Inner kept alive until every registration is gone.
        let inner = unsafe { &*context.cast::<Inner>() };
        // SAFETY: Windows passes `size` readable bytes.
        unsafe { inner.on_notify(Notify(notify), action, data.cast::<u8>(), size as usize) };
    });
    if run.is_err() {
        log::error!("device notification failed");
    }
    0
}

impl Inner {
    fn emit(&self, e: LinkEvent) { (self.listener)(e) }

    fn queue(&self, w: Work) {
        if let Some(tx) = lock(&self.work).as_ref() {
            let _ = tx.send(w);
        }
    }

    /// SAFETY: `data` points to `size` readable bytes of a CM_NOTIFY_EVENT_DATA.
    unsafe fn on_notify(&self, notify: Notify, action: CM_NOTIFY_ACTION, data: *const u8, size: usize) {
        // SAFETY (all reads): bounded by `size`.
        let guid_at = |offset: usize| (offset + 16 <= size).then(|| unsafe { ptr::read_unaligned(data.add(offset).cast::<GUID>()) });
        match action {
            CM_NOTIFY_ACTION_DEVICECUSTOMEVENT => {
                if size < DATA_OFFSET + 10 || !guid_at(GUID_OFFSET).is_some_and(|g| guid_eq(&g, &GUID_BLUETOOTH_HCI_EVENT)) {
                    return;
                }
                // SAFETY: within `size`.
                let data_size = unsafe { ptr::read_unaligned(data.add(DATA_SIZE_OFFSET).cast::<u32>()) };
                if data_size < 10 {
                    return;
                }
                // BTH_HCI_EVENT_INFO: address u64 @0, connection type @8 (1 = ACL), connected @9.
                let hci = unsafe { data.add(DATA_OFFSET) };
                let (address, kind, connected) =
                    unsafe { (ptr::read_unaligned(hci.cast::<u64>()), *hci.add(8), *hci.add(9)) };
                if kind == 1 {
                    self.on_acl(address, connected != 0);
                }
            }
            CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => {
                if guid_at(GUID_OFFSET).is_some_and(|g| guid_eq(&g, &RADIO_INTERFACE)) {
                    // SAFETY: within `size`.
                    let path = unsafe { wide_at(data, size, SYMBOLIC_LINK_OFFSET) };
                    // Device queries and registrations block: kept off the notification thread.
                    self.queue(Work::AddRadio(path));
                }
            }
            CM_NOTIFY_ACTION_DEVICEINSTANCEENUMERATED | CM_NOTIFY_ACTION_DEVICEINSTANCESTARTED | CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED => {
                // Raised for every device in the system: only AAP service devnodes count.
                // SAFETY: within `size`.
                let id = unsafe { wide_at(data, size, INSTANCE_ID_OFFSET) };
                if !id.to_ascii_uppercase().starts_with(&AAP_SERVICE_PREFIX.to_ascii_uppercase()) {
                    return;
                }
                self.queue(if action == CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED { Work::RemoveDevice(id) } else { Work::AddDevice(id) });
            }
            CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE => self.queue(Work::RemoveRadio(notify)),
            _ => {}
        }
    }

    fn on_acl(&self, address: u64, connected: bool) {
        {
            let mut s = lock(&self.state);
            match s.devices.get_mut(&address) {
                Some(e) if e.up != connected => e.up = connected,
                other => {
                    log::info!(
                        "HCI ACL {} {} ({})",
                        mac(address),
                        if connected { "up" } else { "down" },
                        if other.is_none() { "not an AAP service device" } else { "no change" }
                    );
                    return;
                }
            }
        }
        log::info!("HCI ACL {} {}", mac(address), if connected { "up" } else { "down" });
        self.emit(LinkEvent::Changed(address, connected));
    }

    /// Links that came up before the radio's HCI registration raised no event, so they are read here.
    fn add_radio(self: &Arc<Self>, path: String) {
        let mut up = Vec::new();
        {
            let mut s = lock(&self.state);
            if s.disposed || s.radios.contains_key(&path) {
                return;
            }
            let notify = register_radio(&path, Arc::as_ptr(self).cast());
            if let Some(n) = notify {
                s.radios.insert(path.clone(), n);
            }
            for (a, e) in s.devices.iter_mut() {
                if !e.up && query(*a).0 {
                    e.up = true;
                    up.push(*a);
                }
            }
            log::info!("radio added, HCI notify registered={}, links found up: {}", notify.is_some(), up.len());
        }
        for a in up {
            self.emit(LinkEvent::Changed(a, true));
        }
    }

    fn remove_radio(&self, notify: Notify) {
        let mut down = Vec::new();
        {
            let mut s = lock(&self.state);
            let Some(path) = s.radios.iter().find(|(_, n)| **n == notify).map(|(p, _)| p.clone()) else { return };
            if s.disposed {
                return;
            }
            s.radios.remove(&path);
            for (a, e) in s.devices.iter_mut() {
                if e.up && !query(*a).0 {
                    e.up = false;
                    down.push(*a);
                }
            }
            log::info!("radio removed, links now down: {}", down.len());
        }
        notify.unregister();
        for a in down {
            self.emit(LinkEvent::Changed(a, false));
        }
    }

    fn add_device(&self, instance_id: &str, raise_events: bool) {
        let Some(address) = bluetooth::service_address(instance_id) else {
            log::warn!("AAP service device without an address");
            return;
        };
        let id = instance_id.to_ascii_uppercase();
        let up;
        // Queried under the lock: an HCI event racing with startup waits and applies after the insert.
        {
            let mut s = lock(&self.state);
            if s.disposed {
                return;
            }
            if let Some(known) = s.devices.get_mut(&address) {
                // Another radio's devnode of a listed pair, or the start after the enumeration.
                known.instance_ids.insert(id);
                return;
            }
            let (u, name) = query(address);
            up = u;
            let product_id = bluetooth::apple_product_id(instance_id);
            s.devices.insert(address, Entry { instance_ids: HashSet::from([id]), name, product_id, up });
            log::info!("AAP service device {} {}, link {}", if raise_events { "added" } else { "present" }, mac(address), if up { "up" } else { "down" });
        }
        if raise_events {
            self.emit(LinkEvent::DevicesChanged);
            if up {
                self.emit(LinkEvent::Changed(address, true));
            }
        }
    }

    /// A pair is dropped only when its last devnode (one per radio) is gone.
    fn remove_device(&self, instance_id: &str) {
        let Some(address) = bluetooth::service_address(instance_id) else { return };
        let id = instance_id.to_ascii_uppercase();
        let was_up = {
            let mut s = lock(&self.state);
            let Some(e) = s.devices.get_mut(&address) else { return };
            if !e.instance_ids.remove(&id) || !e.instance_ids.is_empty() {
                return;
            }
            s.devices.remove(&address).is_some_and(|e| e.up)
        };
        log::info!("AAP service device removed {}, link was {}", mac(address), if was_up { "up" } else { "down" });
        self.emit(LinkEvent::DevicesChanged);
        if was_up {
            self.emit(LinkEvent::Changed(address, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts the link on this PC, lists the paired AirPods, and stops. Read-only.
    #[test]
    #[ignore = "reads this PC's Bluetooth devices"]
    fn live_link_lists_paired_airpods() {
        let link = BluetoothLink::start(|e| println!("event: {e:?}"));
        for d in link.snapshot() {
            println!("pair: product {:#06X}, up={}, listed={}", d.product_id, d.up, link.is_listed(d.address));
            assert!(link.is_listed(d.address));
            assert_eq!(link.is_up(d.address), d.up);
        }
        drop(link);
    }
}
