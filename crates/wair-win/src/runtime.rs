//! The app's core on Windows, wired together: the Bluetooth link, the connection manager, the
//! nearby logic and the BLE scan. The app gets one stream of [`AppEvent`]s.
//!
//! Wiring (as the C# app does it): link changes go to the manager; the manager's link and device
//! changes go to the nearby logic; a case opening goes back to the manager; a radio arriving or a
//! link coming up restarts the scan, which stops on its own when the radio goes off; a new default
//! sound output that is a linked pair takes the session (`DefaultOutputWatcher.cs`).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use wair_core::connection::{ConnectionManager, KnownDevice, ManagerEvent, Platform};
use wair_core::glance::{Glance, Glimpse};
use wair_core::nearby::{Nearby, NearbyEvent, NearbyHost, OfferState};
use wair_core::profile::Profile;
use wair_core::proximity::BlockCipher;
use wair_core::session::Timings;
use wair_core::settings::ProximityKeys;

use crate::aes::Aes128;
use crate::{audio, bluetooth};
use crate::ble::BleScanner;
use crate::default_output::DefaultOutputWatcher;
use crate::link::LinkEvent;
use crate::platform::WinPlatform;

#[derive(Debug)]
pub enum AppEvent<'a> {
    Manager(ManagerEvent<'a>),
    Nearby(NearbyEvent<'a>),
    /// Every proximity advert of a known model, read without keys (see [`Runtime::glance`]).
    Glimpse(&'a Glimpse),
}

/// Background work that must not run on the thread that raised it.
enum Chore {
    RestartScan,
    RefreshNearby,
}

/// How a user Connect ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connected {
    Yes,
    /// Cancelled, or another Connect of the pair is under way: nothing to tell the user.
    Quiet,
    /// No link or no attach within the budget.
    Failed,
    /// The link came up and closed again at once (issue #37: often an authentication failure
    /// that pairing again fixes).
    Dropped,
    /// The pair's link is down and the PC has no Bluetooth radio on.
    BluetoothOff,
}

/// User connects in progress; `epoch` moves on every link change and attach.
#[derive(Default)]
struct Connects {
    connecting: HashSet<u64>,
    cancelled: HashSet<u64>,
    /// When the link of a pair being connected came up.
    came_up: HashMap<u64, Instant>,
    /// Pairs being connected whose link closed within [`DROP_WINDOW`] of coming up.
    dropped: HashSet<u64>,
    epoch: u64,
}

#[derive(Default)]
struct Parts {
    manager: OnceLock<Weak<ConnectionManager>>,
    nearby: OnceLock<Weak<Nearby>>,
    chores: Mutex<Option<Sender<Chore>>>,
    connects: Mutex<Connects>,
    moved: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The whole budget of a user Connect: link up and attach.
const LINK_WAIT: Duration = Duration::from_secs(10);
/// Windows is asked again when the link is not up this long after the first request.
const PAGE_RETRY_AFTER: Duration = Duration::from_secs(6);
/// A link that closes this soon after coming up during a Connect was dropped, not lost.
const DROP_WINDOW: Duration = Duration::from_secs(3);
/// A Connect right after a Disconnect waits this long for Windows to finish dropping the link.
const DISCONNECT_WAIT: Duration = Duration::from_secs(8);

impl Parts {
    fn manager(&self) -> Option<Arc<ConnectionManager>> { self.manager.get().and_then(Weak::upgrade) }
    fn nearby(&self) -> Option<Arc<Nearby>> { self.nearby.get().and_then(Weak::upgrade) }

    fn chore(&self, c: Chore) {
        if let Some(tx) = lock(&self.chores).as_ref() {
            let _ = tx.send(c);
        }
    }

    /// A link changed or a session attached: connects waiting for one look again.
    fn moved(&self) {
        lock(&self.connects).epoch += 1;
        self.moved.notify_all();
    }

    /// A pair's link changed: noted for a Connect of it under way.
    fn link_moved(&self, address: u64, up: bool) {
        {
            let mut c = lock(&self.connects);
            if c.connecting.contains(&address) {
                if up {
                    c.came_up.insert(address, Instant::now());
                } else if c.came_up.remove(&address).is_some_and(|t| t.elapsed() < DROP_WINDOW) {
                    log::info!("connect {}: the link closed right after it came up", wair_core::mac::format(address));
                    c.dropped.insert(address);
                }
            }
        }
        self.moved();
    }

    /// Waits until `done` holds, the deadline passes or the connect is cancelled; `done` runs
    /// again after every link change and attach. False when it never held.
    fn wait_for(&self, address: u64, deadline: Instant, done: impl Fn() -> bool) -> bool {
        loop {
            let seen = lock(&self.connects).epoch;
            if done() {
                return true;
            }
            let mut c = lock(&self.connects);
            while c.epoch == seen {
                let now = Instant::now();
                if now >= deadline || c.cancelled.contains(&address) {
                    return false;
                }
                c = self.moved.wait_timeout(c, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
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

/// An AirPods proximity advert: address, kind (1 random), RSSI, Apple's data after the company ID.
type OnAdvert = dyn Fn(u64, u8, i16, &[u8]) + Send + Sync;

pub struct Runtime {
    pub manager: Arc<ConnectionManager>,
    pub nearby: Arc<Nearby>,
    /// Nearby pairs as their adverts show them in the clear, for pairs without keys.
    pub glance: Arc<Mutex<Glance>>,
    scanner: Arc<BleScanner>,
    /// What an advert does, from Windows' watcher or from the service.
    on_advert: Arc<OnAdvert>,
    stopped: AtomicBool,
    output: Mutex<Option<DefaultOutputWatcher>>,
    parts: Arc<Parts>,
    chores: Mutex<Option<thread::JoinHandle<()>>>,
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
                    p.link_moved(*a, *up);
                }
                // The nearby refresh reads the manager's devices: not from its own listener.
                ManagerEvent::DevicesChanged => p.chore(Chore::RefreshNearby),
                ManagerEvent::Attached(a) => {
                    if let Some(n) = p.nearby() {
                        n.attached(*a);
                    }
                    p.moved();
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

        let (p, g, l) = (parts.clone(), Arc::new(Mutex::new(Glance::default())), listener.clone());
        let glance = g.clone();
        let on_advert: Arc<OnAdvert> = Arc::new(move |address, kind, rssi, data| {
            if let Some(n) = p.nearby() {
                n.advert(address, kind, rssi, data);
            }
            let seen = lock(&g).advert(address, kind, rssi, data, Instant::now());
            if let Some(seen) = seen {
                l(AppEvent::Glimpse(&seen));
            }
        });
        let a = on_advert.clone();
        let scanner = Arc::new(BleScanner::start(move |address, kind, rssi, data| a(address, kind, rssi, data)));

        let (tx, rx) = mpsc::channel();
        *lock(&parts.chores) = Some(tx);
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

        Self {
            manager,
            nearby,
            glance,
            scanner,
            on_advert,
            stopped: AtomicBool::new(false),
            output: Mutex::new(Some(output)),
            parts,
            chores: Mutex::new(Some(chores)),
        }
    }

    /// An advert the service heard: handled as one from Windows' own watcher, which may hear none.
    pub fn advert(&self, address: u64, kind: u8, rssi: i16, data: &[u8]) {
        if !self.stopped.load(Ordering::SeqCst) {
            (self.on_advert)(address, kind, rssi, data);
        }
    }

    /// The pair is being connected by the user.
    pub fn is_connecting(&self, address: u64) -> bool { lock(&self.parts.connects).connecting.contains(&address) }

    /// The user's Connect: the only path besides the nearby offer that pages the AirPods. Through
    /// the pair's nearby offer when there is one; otherwise asks Windows for the audio link (again
    /// after 6 s), then attaches, all within 10 s. An attach the manager makes on its own counts.
    /// Without `attach` (an adapter AAP cannot use) the link alone is the goal. Blocks.
    pub fn connect(&self, address: u64, attach: bool) -> Connected {
        let p = &self.parts;
        let mac = wair_core::mac::format(address);
        {
            let mut c = lock(&p.connects);
            if !c.connecting.insert(address) {
                log::info!("connect {mac}: already connecting");
                return Connected::Quiet;
            }
            c.cancelled.remove(&address);
            c.came_up.remove(&address);
            c.dropped.remove(&address);
        }
        let attached = || self.manager.session().is_some_and(|s| s.address() == address);
        let link_up = || self.manager.devices().iter().any(|d| d.address == address && d.link_up);

        // Right after a Disconnect, Windows may still be dropping the link; joining it would end disconnected.
        if self.manager.disconnecting() == Some(address) {
            log::info!("connect {mac}: waiting for the disconnect still under way");
            let deadline = Instant::now() + DISCONNECT_WAIT;
            while self.manager.disconnecting() == Some(address) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
        }

        let offered = attach && self.nearby.offers().iter().any(|o| o.address == address && matches!(o.state, OfferState::Offer | OfferState::Failed));
        let result = if offered {
            log::info!("connect {mac}: through the nearby offer");
            self.nearby.connect(address);
            if attached() { Connected::Yes } else { Connected::Failed }
        } else if !link_up() && bluetooth::interfaces(&bluetooth::RADIO_INTERFACE).is_empty() {
            Connected::BluetoothOff
        } else {
            let deadline = Instant::now() + LINK_WAIT;
            let mut ok = true;
            if !link_up() {
                log::info!("connect {mac}: link down, asking Windows to connect audio");
                if let Err(e) = audio::connect(address) {
                    log::info!("connect {mac}: audio connect refused: {e}");
                }
                if !p.wait_for(address, (Instant::now() + PAGE_RETRY_AFTER).min(deadline), link_up) {
                    if !lock(&p.connects).cancelled.contains(&address) {
                        log::info!("connect {mac}: no link after 6 s, asking again");
                        if let Err(e) = audio::connect(address) {
                            log::info!("connect {mac}: audio connect refused: {e}");
                        }
                    }
                    ok = p.wait_for(address, deadline, link_up);
                }
            }
            if !attach {
                // The link alone: no session to wait for. The manager's hold from a Disconnect goes.
                self.manager.release(address);
                if ok || link_up() { Connected::Yes } else { Connected::Failed }
            } else {
                // The manager may still be attaching the pair on its own after the link came up.
                ok = ok && (attached() || self.manager.connect(address) || p.wait_for(address, deadline, attached));
                if ok || attached() { Connected::Yes } else { Connected::Failed }
            }
        };

        let (cancelled, dropped) = {
            let mut c = lock(&p.connects);
            c.connecting.remove(&address);
            c.came_up.remove(&address);
            (c.cancelled.remove(&address), c.dropped.remove(&address))
        };
        let result = if result == Connected::Failed && dropped && !link_up() { Connected::Dropped } else { result };
        log::info!("connect {mac}: {result:?}, cancelled {cancelled}");
        if cancelled && result != Connected::Yes { Connected::Quiet } else { result }
    }

    /// Stops waiting for the user's Connect of the pair.
    pub fn cancel_connect(&self, address: u64) {
        {
            let mut c = lock(&self.parts.connects);
            if !c.connecting.contains(&address) {
                return;
            }
            log::info!("connect {}: cancel requested", wair_core::mac::format(address));
            c.cancelled.insert(address);
        }
        self.parts.moved.notify_all();
        self.nearby.cancel_connect();
    }

    /// Stops the scan, the nearby logic and the manager, in that order.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        lock(&self.output).take();
        self.scanner.stop();
        lock(&self.parts.chores).take();
        if let Some(h) = lock(&self.chores).take() {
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
