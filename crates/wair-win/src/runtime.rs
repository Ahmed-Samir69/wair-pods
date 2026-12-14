//! The app's core on Windows, wired together: the Bluetooth link, the connection manager, the
//! nearby logic and the BLE scan. The app gets one stream of [`AppEvent`]s.
//!
//! Wiring (as the C# app does it): link changes go to the manager; the manager's link and device
//! changes go to the nearby logic; a case opening goes back to the manager; a radio arriving or a
//! link coming up restarts the scan, which stops on its own when the radio goes off; a new default
//! sound output that is a linked pair takes the session (`DefaultOutputWatcher.cs`).

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;

use wair_core::connection::{ConnectionManager, KnownDevice, ManagerEvent, Platform};
use wair_core::nearby::{Nearby, NearbyEvent, NearbyHost};
use wair_core::profile::Profile;
use wair_core::proximity::BlockCipher;
use wair_core::session::Timings;
use wair_core::settings::ProximityKeys;

use crate::aes::Aes128;
use crate::audio;
use crate::ble::BleScanner;
use crate::default_output::DefaultOutputWatcher;
use crate::link::LinkEvent;
use crate::platform::WinPlatform;

#[derive(Debug)]
pub enum AppEvent<'a> {
    Manager(ManagerEvent<'a>),
    Nearby(NearbyEvent<'a>),
}

/// Background work that must not run on the thread that raised it.
enum Chore {
    RestartScan,
    RefreshNearby,
}

#[derive(Default)]
struct Parts {
    manager: OnceLock<Weak<ConnectionManager>>,
    nearby: OnceLock<Weak<Nearby>>,
    chores: Mutex<Option<Sender<Chore>>>,
}

impl Parts {
    fn manager(&self) -> Option<Arc<ConnectionManager>> { self.manager.get().and_then(Weak::upgrade) }
    fn nearby(&self) -> Option<Arc<Nearby>> { self.nearby.get().and_then(Weak::upgrade) }

    fn chore(&self, c: Chore) {
        if let Some(tx) = self.chores.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(c);
        }
    }
}

struct Host {
    parts: Arc<Parts>,
    profile: Arc<Profile>,
}

impl NearbyHost for Host {
    fn devices(&self) -> Vec<KnownDevice> { self.parts.manager().map(|m| m.devices()).unwrap_or_default() }
    fn keys(&self, address: u64) -> Option<ProximityKeys> { self.profile.keys(address) }
    fn cipher(&self, key: &[u8; 16]) -> Option<Box<dyn BlockCipher + Send>> {
        Aes128::new(key).ok().map(|c| Box::new(c) as Box<dyn BlockCipher + Send>)
    }
    fn connect_audio(&self, address: u64) -> std::io::Result<()> { audio::connect(address) }
    fn attach(&self, address: u64) -> bool { self.parts.manager().is_some_and(|m| m.connect(address)) }
    fn attached(&self) -> Option<u64> { self.parts.manager()?.session().map(|s| s.address()) }
}

pub struct Runtime {
    pub manager: Arc<ConnectionManager>,
    pub nearby: Arc<Nearby>,
    scanner: Arc<BleScanner>,
    output: Option<DefaultOutputWatcher>,
    parts: Arc<Parts>,
    chores: Option<thread::JoinHandle<()>>,
}

impl Runtime {
    /// Starts everything. `platform` may wrap Windows (the headless example guards Hands-Free).
    pub fn start(
        profile: Arc<Profile>,
        platform: impl FnOnce(WinPlatform) -> Arc<dyn Platform>,
        timings: Timings,
        listener: impl Fn(AppEvent) + Send + Sync + 'static,
    ) -> Self {
        let listener = Arc::new(listener);
        let parts = Arc::new(Parts::default());

        let p = parts.clone();
        let windows = WinPlatform::start(move |e| match e {
            LinkEvent::Changed(a, up) => {
                if let Some(m) = p.manager() {
                    m.link_changed(a, up);
                }
                // No radio-state event exists; a link coming up also means the radio is on.
                if up {
                    p.chore(Chore::RestartScan);
                }
            }
            LinkEvent::DevicesChanged => {
                if let Some(m) = p.manager() {
                    m.link_devices_changed();
                }
            }
            LinkEvent::RadioArrived => p.chore(Chore::RestartScan),
        });

        let (p, l) = (parts.clone(), listener.clone());
        let manager = Arc::new(ConnectionManager::start(profile.clone(), platform(windows), timings, move |e| {
            match &e {
                ManagerEvent::LinkChanged(a, up) => {
                    if let Some(n) = p.nearby() {
                        n.link_changed(*a, *up);
                    }
                }
                // The nearby refresh reads the manager's devices: not from its own listener.
                ManagerEvent::DevicesChanged => p.chore(Chore::RefreshNearby),
                ManagerEvent::Attached(a) => {
                    if let Some(n) = p.nearby() {
                        n.attached(*a);
                    }
                    // The attach may have brought the pair's keys.
                    p.chore(Chore::RefreshNearby);
                }
                _ => {}
            }
            l(AppEvent::Manager(e));
        }));
        parts.manager.set(Arc::downgrade(&manager)).ok();

        let (p, l) = (parts.clone(), listener.clone());
        let host = Arc::new(Host { parts: parts.clone(), profile });
        let nearby = Arc::new(Nearby::start(host, timings, move |e| {
            if let (NearbyEvent::CaseOpened(a), Some(m)) = (&e, p.manager()) {
                m.on_case_opened(*a);
            }
            l(AppEvent::Nearby(e));
        }));
        parts.nearby.set(Arc::downgrade(&nearby)).ok();

        let p = parts.clone();
        let scanner = Arc::new(BleScanner::start(move |address, kind, rssi, data| {
            if let Some(n) = p.nearby() {
                n.advert(address, kind, rssi, data);
            }
        }));

        let (tx, rx) = mpsc::channel();
        *parts.chores.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let (p, s) = (parts.clone(), Arc::downgrade(&scanner));
        let chores = thread::Builder::new()
            .name("runtime-chores".into())
            .spawn(move || {
                for c in rx {
                    match c {
                        Chore::RestartScan => {
                            if let Some(s) = s.upgrade() {
                                s.restart();
                            }
                        }
                        Chore::RefreshNearby => {
                            if let Some(n) = p.nearby() {
                                n.devices_changed();
                            }
                        }
                    }
                }
            })
            .expect("runtime thread");

        let p = parts.clone();
        let output = DefaultOutputWatcher::start(move || {
            if let Some(m) = p.manager() {
                follow_default_output(&m);
            }
        });

        Self { manager, nearby, scanner, output: Some(output), parts, chores: Some(chores) }
    }

    /// Stops the scan, the nearby logic and the manager, in that order.
    pub fn stop(&mut self) {
        self.output.take();
        self.scanner.stop();
        self.parts.chores.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = self.chores.take() {
            h.join().ok();
        }
        self.nearby.stop();
        self.manager.stop();
    }
}

/// With several pairs linked, the session goes to the one that is the default output. A default
/// output that is not a linked pair keeps the current session. Never pages.
fn follow_default_output(manager: &ConnectionManager) {
    let attached = manager.session().map(|s| s.address());
    let shown = |a: Option<u64>| a.map_or_else(|| "none".to_string(), wair_core::mac::format);
    for d in manager.devices().into_iter().filter(|d| d.link_up) {
        match audio::is_default_output(d.address) {
            Ok(true) if Some(d.address) == attached => {
                log::info!("follow: default output is the attached pair {}, nothing to do", shown(attached));
                return;
            }
            Ok(true) => {
                log::info!("follow: default output is {}, session {}: following", shown(Some(d.address)), shown(attached));
                manager.follow_default_output(d.address);
                return;
            }
            Ok(false) => {}
            Err(e) => log::warn!("follow: {}: default output check failed: {e}", shown(Some(d.address))),
        }
    }
    log::info!("follow: default output is not a linked pair, keeping session {}", shown(attached));
}

impl Drop for Runtime {
    fn drop(&mut self) { self.stop() }
}
