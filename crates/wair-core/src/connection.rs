//! The single AAP session and which pair it belongs to (`ConnectionManager.cs`). It never pages:
//! it attaches only pairs whose ACL link Windows reports up (last-used first), and retries while
//! the link stays up.
//!
//! Every attach and detach decision runs on one worker thread, from a queue of commands (link
//! changes, user requests, session ends, retry timers), so decisions never race. Windows is
//! reached through [`Platform`]. Listeners run on the worker, session or caller threads; they must
//! not block or call back into the manager.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::device::{Change, DeviceState, SessionStatus};
use crate::models;
use crate::profile::Profile;
use crate::session::{Event, Persist, Session, SessionEnd, SessionOptions, Timings, Transport};
use crate::settings::{Capabilities, DeviceModel, HostSettings, MicMode, StemModes};

/// A paired pair as Windows lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkDevice {
    pub address: u64,
    pub name: String,
    /// The ACL link is up.
    pub up: bool,
    /// From the pair's Device ID record, known before connecting; 0 when absent.
    pub product_id: u16,
}

/// What the manager needs from Windows.
pub trait Platform: Send + Sync + 'static {
    /// Paired pairs (those with an AAP service device).
    fn devices(&self) -> Vec<LinkDevice>;
    fn is_up(&self, address: u64) -> bool;
    fn is_listed(&self, address: u64) -> bool;
    fn product_id(&self, address: u64) -> u16;
    /// Reads the link again (after an open failed with 1167); a change comes back as
    /// [`ConnectionManager::link_changed`].
    fn recheck(&self, address: u64);
    /// Opens an AAP channel through the service; the error is a Win32 code.
    fn open_aap(&self, address: u64) -> Result<Arc<dyn Transport>, u32>;
    /// The pair is Windows' default sound output; `None` when unknown.
    fn is_default_output(&self, address: u64) -> Option<bool>;
    /// Asks Windows to drop the pair's audio link.
    fn disconnect_audio(&self, address: u64) -> io::Result<()>;
    /// Turns Windows' Hands-Free service for the pair on or off; `changing` runs just before a real
    /// change. Errors carry the Win32 code.
    fn set_hands_free(&self, address: u64, enabled: bool, changing: &mut dyn FnMut()) -> io::Result<()>;
    /// Whether Windows' Hands-Free service is on for the pair; false when it is not paired.
    fn hands_free_enabled(&self, address: u64) -> bool;
    /// Install date (FILETIME) of the pair's present Windows device entry.
    fn install_date(&self, address: u64) -> Option<u64>;
    /// Whether any of the pair's entries, present or not, has install date `date`.
    fn has_entry_dated(&self, address: u64, date: u64) -> bool;
}

/// Why a pair is not attached although nothing is trying to attach it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdleReason {
    /// Attached, link down, or attaching / retrying.
    #[default]
    None,
    /// The user pressed Disconnect: no auto-attach until the link drops or the user connects it.
    UserDisconnected,
    /// Every fast retry failed with the link up (slow retries go on), or 3 sessions in a row got no
    /// initial report. Tried again at once on the next link-up, case opening or user Connect.
    AttachGaveUp,
}

/// A paired pair for the device list. `capabilities` is the live set while attached, else every
/// capability any attach reported plus the model's.
#[derive(Clone, Debug, PartialEq)]
pub struct KnownDevice {
    pub address: u64,
    pub name: String,
    pub model_number: Option<String>,
    pub link_up: bool,
    pub has_keys: bool,
    pub attached: bool,
    pub capabilities: Capabilities,
    pub idle: IdleReason,
    pub stem_modes: StemModes,
}

/// What the manager tells the app.
#[derive(Debug)]
pub enum ManagerEvent<'a> {
    /// A session was opened (its first events may come just before this).
    Attached(u64),
    /// The session was closed (link down, user disconnect, switch or failure).
    Detached(u64),
    LinkChanged(u64, bool),
    /// [`ConnectionManager::devices`] changed.
    DevicesChanged,
    /// Applying the Hands-Free policy on attach failed.
    HandsFreeFailed(u64, &'a io::Error),
    /// The attach-time Hands-Free policy starts (`true`) or ends a real change in Windows.
    HandsFreeChanging(u64, bool),
    /// HD voice of a pair for the service: on attach and when the setting changes.
    HdVoiceChanged(u64, bool),
    /// An event of the attached session.
    Session(u64, Event<'a>),
}

type Listener = Arc<dyn Fn(ManagerEvent) + Send + Sync>;

// The AACP channel may refuse for 1-3 s after the link comes up while A2DP/AVRCP/HFP are set up,
// or longer with the buds in an open case; these retries cover about 15.5 s.
const RETRY_DELAYS_MS: [u64; 5] = [500, 1000, 2000, 4000, 8000];
/// After the fast retries, one attempt per 30 s while the link stays up.
const SLOW_RETRY_MS: u64 = 30_000;
/// Sessions in a row without an initial report before the pair is marked AttachGaveUp.
const NO_REPORT_SESSIONS: u32 = 3;
/// Windows may keep the link up after a disconnect request (buds in a closed case); a second follows.
const DISCONNECT_TIMEOUT_MS: u64 = 3000;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
/// Errors Windows reports for Hands-Free right after a connect or a disable, retried.
const HANDS_FREE_TRANSIENT: [i32; 3] = [1060, 1168, 87];

#[derive(Clone)]
struct Attached {
    id: u64,
    session: Arc<Session>,
}

#[derive(Default)]
struct Current {
    session: Option<Attached>,
    /// The closed session still shown during an automatic re-attach after no initial report.
    reattaching: Option<Attached>,
}

enum Command {
    /// A link changed (`Some`) or startup (`None`): decide from the current link state.
    Link(Option<u64>),
    Connect(u64, Sender<bool>),
    Follow(u64),
    DisconnectBegin(Option<u64>, Sender<Option<u64>>),
    DisconnectFailed(u64),
    CaseOpened(u64),
    Release(u64),
    Ended(u64, SessionEnd),
    Identity(u64),
    DevicesChanged,
    Stop(Sender<()>),
}

struct Shared {
    profile: Arc<Profile>,
    platform: Arc<dyn Platform>,
    listener: Listener,
    timings: Timings,
    tx: Mutex<Sender<Command>>,
    current: Mutex<Current>,
    idle: Mutex<HashMap<u64, IdleReason>>,
    /// Pairs with a pending retry, for readers off the worker.
    retrying: Mutex<HashSet<u64>>,
    /// Pairs a Disconnect waits on, and whether their link went down.
    link_down: Mutex<HashMap<u64, bool>>,
    link_down_cv: Condvar,
    disconnecting: Mutex<Option<u64>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

fn mac(a: u64) -> String { crate::mac::format(a) }

pub struct ConnectionManager {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ConnectionManager {
    /// Starts the worker: checks pairings, seeds host settings, lists the devices, then attaches
    /// the last-used pair (or any) whose link is up.
    pub fn start(
        profile: Arc<Profile>,
        platform: Arc<dyn Platform>,
        timings: Timings,
        listener: impl Fn(ManagerEvent) + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            profile,
            platform,
            listener: Arc::new(listener),
            timings,
            tx: Mutex::new(tx),
            current: Mutex::default(),
            idle: Mutex::default(),
            retrying: Mutex::default(),
            link_down: Mutex::default(),
            link_down_cv: Condvar::new(),
            disconnecting: Mutex::default(),
        });
        log::info!("conn start, lastUsed={}", shared.profile.last_used().map_or("none".into(), mac));
        let mut worker = Worker { shared: shared.clone(), retries: HashMap::new(), serial: 0, timers: BinaryHeap::new(), stopped: false };
        let handle = thread::Builder::new()
            .name("conn".into())
            .spawn(move || {
                worker.check_pairings();
                worker.seed_all_host_settings();
                worker.emit(ManagerEvent::DevicesChanged);
                worker.on_link(None);
                worker.run(rx);
            })
            .expect("spawn");
        Self { shared, worker: Mutex::new(Some(handle)) }
    }

    /// The attached session.
    pub fn session(&self) -> Option<Arc<Session>> { lock(&self.shared.current).session.as_ref().map(|a| a.session.clone()) }

    /// Display only: also the closed session during an automatic re-attach, so the pair keeps its
    /// connected look.
    pub fn shown_session(&self) -> Option<Arc<Session>> {
        let c = lock(&self.shared.current);
        c.session.as_ref().or(c.reattaching.as_ref()).map(|a| a.session.clone())
    }

    pub fn last_used(&self) -> Option<u64> { self.shared.profile.last_used() }

    /// A retry is pending, as opposed to waiting for a first attach.
    pub fn is_retrying(&self, address: u64) -> bool { lock(&self.shared.retrying).contains(&address) }

    /// The pair a Disconnect is still working on.
    pub fn disconnecting(&self) -> Option<u64> { *lock(&self.shared.disconnecting) }

    pub fn devices(&self) -> Vec<KnownDevice> {
        let shown = self.shown_session();
        let profile = &self.shared.profile;
        self.shared
            .platform
            .devices()
            .into_iter()
            .map(|d| {
                let a = d.address;
                let state = shown.as_ref().filter(|s| s.address() == a).map(|s| s.state().clone());
                let model_number = state
                    .as_ref()
                    .and_then(|s| s.model_number.clone())
                    .or_else(|| profile.model(a).map(|m| m.number))
                    .or_else(|| models::model_number_of(d.product_id).map(str::to_string));
                let capabilities = match &state {
                    Some(s) => s.capabilities(),
                    None => {
                        profile.capabilities(a)
                            | model_number.as_deref().and_then(models::from_model_number).map_or(Capabilities(0), |m| m.capabilities)
                    }
                };
                KnownDevice {
                    address: a,
                    name: state.as_ref().and_then(|s| s.name.clone()).unwrap_or(d.name),
                    model_number,
                    link_up: d.up,
                    has_keys: profile.has_keys(a),
                    attached: state.is_some(),
                    capabilities,
                    idle: if state.is_some() { IdleReason::None } else { self.shared.idle(a) },
                    stem_modes: profile.stem_modes(a),
                }
            })
            .collect()
    }

    /// The link of a paired pair went up or down (from the Bluetooth link's notifications).
    pub fn link_changed(&self, address: u64, up: bool) {
        log::info!("link {} {}", mac(address), if up { "up" } else { "down" });
        if !up {
            let mut waits = lock(&self.shared.link_down);
            if let Some(down) = waits.get_mut(&address) {
                *down = true;
                self.shared.link_down_cv.notify_all();
            }
        }
        self.shared.emit(ManagerEvent::LinkChanged(address, up));
        self.shared.emit(ManagerEvent::DevicesChanged);
        self.shared.post(Command::Link(Some(address)));
    }

    /// A pair was paired or unpaired.
    pub fn link_devices_changed(&self) {
        self.shared.emit(ManagerEvent::DevicesChanged);
        self.shared.post(Command::DevicesChanged);
    }

    /// Switches the session to a pair whose link is already up. Never pages. On failure a fresh
    /// retry series runs, so the pair may still attach shortly after. Blocks until decided.
    pub fn connect(&self, address: u64) -> bool {
        let (tx, rx) = mpsc::channel();
        self.shared.post(Command::Connect(address, tx));
        rx.recv().unwrap_or(false)
    }

    /// Switches to the new default output pair unless the user disconnected it. Never pages.
    pub fn follow_default_output(&self, address: u64) { self.shared.post(Command::Follow(address)) }

    /// The user connected a pair without a session: a Disconnect no longer holds it back.
    pub fn release(&self, address: u64) { self.shared.post(Command::Release(address)) }

    /// Case lid opened or a bud left the case: a held-back pair whose link is up is attached.
    pub fn on_case_opened(&self, address: u64) {
        if self.shared.idle(address) != IdleReason::None && self.shared.platform.is_up(address) {
            self.shared.post(Command::CaseOpened(address));
        }
    }

    /// Mac-like full disconnect: detaches at once, then asks Windows to drop the audio link, again
    /// if it is still up 3 s later. False when there is no session or both requests failed (the
    /// pair is then attached again). Blocks for up to 6 s.
    pub fn disconnect(&self) -> bool { self.disconnect_pair(None) }

    /// The same for a pair with no session (an adapter AAP cannot use): only its link is dropped,
    /// and it is held back from attaching as after a Disconnect.
    pub fn disconnect_link(&self, address: u64) -> bool { self.disconnect_pair(Some(address)) }

    fn disconnect_pair(&self, pair: Option<u64>) -> bool {
        let sh = &self.shared;
        let (tx, rx) = mpsc::channel();
        sh.post(Command::DisconnectBegin(pair, tx));
        let Some(a) = rx.recv().ok().flatten() else {
            log::info!("disconnect -> false (no session)");
            return false;
        };
        *lock(&sh.disconnecting) = Some(a);
        let mut accepted = false;
        // Checked again before attempt 2: a lid open or Connect within the wait clears the flag,
        // and a second request would drop the link the user just reconnected.
        for attempt in 1..=2 {
            if !sh.platform.is_up(a) || sh.idle(a) != IdleReason::UserDisconnected {
                break;
            }
            match sh.platform.disconnect_audio(a) {
                Err(e) => {
                    log::info!("disconnect {}: attempt {attempt}/2 refused: {e}", mac(a));
                    continue;
                }
                Ok(()) => accepted = true,
            }
            let waits = lock(&sh.link_down);
            let timeout = sh.timings.ms(DISCONNECT_TIMEOUT_MS);
            let (waits, _) = sh
                .link_down_cv
                .wait_timeout_while(waits, timeout, |w| w.get(&a) == Some(&false))
                .unwrap_or_else(|e| e.into_inner());
            if waits.get(&a) == Some(&true) {
                break;
            }
            log::info!("disconnect {}: link still up after attempt {attempt}", mac(a));
        }
        lock(&sh.link_down).remove(&a);
        *lock(&sh.disconnecting) = None;
        let up = sh.platform.is_up(a);
        log::info!("disconnect {}: link {}, accepted by Windows={accepted}", mac(a), if up { "up" } else { "down" });
        if accepted || !up {
            return true;
        }
        log::warn!("disconnect {} -> false (both requests failed)", mac(a));
        sh.post(Command::DisconnectFailed(a));
        false
    }

    /// HD voice runs for the pair: on in its settings and offered for its model.
    pub fn hd_voice_on(&self, address: u64, settings: &HostSettings) -> bool { self.shared.hd_voice_on(address, settings) }

    /// Saves a pair's host settings. A Hands-Free change applies at once to the attached pair;
    /// Windows' Hands-Free is off while disable-Hands-Free or HD voice is on. Blocks.
    pub fn set_host_settings(&self, address: u64, settings: HostSettings) -> io::Result<()> {
        let sh = &self.shared;
        let previous = sh.profile.host_settings(address);
        let hd_voice = sh.hd_voice_on(address, &settings);
        let off = settings.disable_hands_free || hd_voice;
        let changed = (previous.disable_hands_free || sh.hd_voice_on(address, &previous)) != off;
        // The service learns the HD voice choice before the mic pipeline starts or stops the voice link.
        if previous.hd_voice != settings.hd_voice {
            sh.emit(ManagerEvent::HdVoiceChanged(address, hd_voice));
        }
        sh.profile.set_host_settings(address, settings)?;
        let attached = lock(&sh.current).session.as_ref().is_some_and(|s| s.session.address() == address);
        if changed && attached {
            let (retries, delay) = if off { (1, 750) } else { (3, 1000) };
            sh.apply_hands_free(address, off, &mut || {}, retries, delay)?;
        }
        Ok(())
    }

    /// Detaches and stops the worker.
    pub fn stop(&self) {
        let Some(worker) = lock(&self.worker).take() else { return };
        log::info!("conn stop");
        let (tx, rx) = mpsc::channel();
        self.shared.post(Command::Stop(tx));
        let _ = rx.recv();
        let _ = worker.join();
    }
}

impl Drop for ConnectionManager {
    fn drop(&mut self) { self.stop() }
}

impl Shared {
    fn emit(&self, e: ManagerEvent) { (self.listener)(e) }

    fn post(&self, c: Command) { let _ = lock(&self.tx).send(c); }

    fn idle(&self, address: u64) -> IdleReason { lock(&self.idle).get(&address).copied().unwrap_or_default() }

    fn set_idle(&self, address: u64, reason: IdleReason, why: &str) {
        let previous = {
            let mut idle = lock(&self.idle);
            let previous = idle.get(&address).copied().unwrap_or_default();
            if previous == reason {
                return;
            }
            if reason == IdleReason::None {
                idle.remove(&address);
            } else {
                idle.insert(address, reason);
            }
            previous
        };
        log::info!("{}: idle {previous:?} -> {reason:?} ({why})", mac(address));
        self.emit(ManagerEvent::DevicesChanged);
    }

    fn model_number(&self, address: u64) -> Option<String> {
        let c = lock(&self.current);
        match c.session.as_ref().filter(|s| s.session.address() == address) {
            Some(s) => s.session.state().model_number.clone(),
            None => {
                drop(c);
                self.profile.model(address).map(|m| m.number)
            }
        }
    }

    fn hd_voice_on(&self, address: u64, settings: &HostSettings) -> bool {
        settings.hd_voice && !models::has_stereo_mic(self.model_number(address).as_deref())
    }

    /// Retries the transient errors Windows reports right after a connect, or for a second or two
    /// after a disable.
    fn apply_hands_free(&self, address: u64, disable: bool, changing: &mut dyn FnMut(), retries: u32, delay_ms: u64) -> io::Result<()> {
        log::info!("hands-free {}: {}", mac(address), if disable { "disable" } else { "enable" });
        let mut attempt = 1;
        loop {
            match self.platform.set_hands_free(address, !disable, changing) {
                Ok(()) => return Ok(()),
                Err(e) if attempt <= retries && e.raw_os_error().is_some_and(|c| HANDS_FREE_TRANSIENT.contains(&c)) => {
                    log::info!("hands-free: {e}, retry {attempt}/{retries}");
                    thread::sleep(self.timings.ms(delay_ms));
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

struct Retry {
    attempts: usize,
    /// Sessions in a row that ended without an initial report.
    no_reports: u32,
    /// Identifies the pending timer; a newer schedule or a reset makes older timers no-ops.
    serial: u64,
}

/// The decisions, on the worker thread only.
struct Worker {
    shared: Arc<Shared>,
    retries: HashMap<u64, Retry>,
    serial: u64,
    timers: BinaryHeap<Reverse<(Instant, u64, u64)>>,
    stopped: bool,
}

impl Worker {
    fn emit(&self, e: ManagerEvent) { self.shared.emit(e) }
    fn platform(&self) -> &dyn Platform { &*self.shared.platform }
    fn profile(&self) -> &Profile { &self.shared.profile }
    fn idle(&self, a: u64) -> IdleReason { self.shared.idle(a) }
    fn set_idle(&self, a: u64, r: IdleReason, why: &str) { self.shared.set_idle(a, r, why) }

    fn attached(&self) -> Option<Attached> { lock(&self.shared.current).session.clone() }

    fn attached_address(&self) -> Option<u64> { self.attached().map(|a| a.session.address()) }

    fn run(&mut self, rx: Receiver<Command>) {
        loop {
            let command = match self.timers.peek() {
                Some(Reverse((at, _, _))) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                },
            };
            if let Some(c) = command {
                if let Command::Stop(done) = c {
                    self.stop();
                    let _ = done.send(());
                    return;
                }
                self.handle(c);
            }
            let now = Instant::now();
            while let Some(&Reverse((at, address, serial))) = self.timers.peek() {
                if at > now {
                    break;
                }
                self.timers.pop();
                self.on_retry(address, serial);
            }
        }
    }

    fn handle(&mut self, c: Command) {
        match c {
            Command::Link(a) => self.on_link(a),
            Command::Connect(a, reply) => {
                let r = self.connect(a);
                let _ = reply.send(r);
            }
            Command::Follow(a) => {
                if !self.stopped {
                    self.follow(a, "default output changed");
                }
            }
            Command::DisconnectBegin(pair, reply) => {
                let r = self.disconnect_begin(pair);
                let _ = reply.send(r);
            }
            Command::DisconnectFailed(a) => {
                if self.idle(a) == IdleReason::UserDisconnected {
                    self.set_idle(a, IdleReason::None, "disconnect failed");
                    if self.attached().is_none() && self.platform().is_up(a) {
                        self.attach(a, "disconnect failed", true);
                    }
                }
            }
            Command::Release(a) => self.set_idle(a, IdleReason::None, "user connect"),
            Command::CaseOpened(a) => {
                if self.stopped || self.idle(a) == IdleReason::None || !self.platform().is_up(a) {
                    return;
                }
                self.set_idle(a, IdleReason::None, "lid opened or bud out of case");
                self.on_link(Some(a));
            }
            Command::Ended(id, end) => self.on_ended(id, end),
            Command::Identity(id) => self.save_model(id),
            Command::DevicesChanged => {
                self.seed_all_host_settings();
                if self.check_pairings() {
                    self.emit(ManagerEvent::DevicesChanged);
                }
            }
            Command::Stop(_) => unreachable!(),
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.retries.clear();
        self.timers.clear();
        lock(&self.shared.retrying).clear();
        if self.attached().is_some() {
            self.detach("exit");
        }
    }

    // ---- decisions ----

    /// Reads the current link state rather than trusting event order. `None` = startup.
    fn on_link(&mut self, address: Option<u64>) {
        if self.stopped {
            return;
        }
        let up = address.is_some_and(|a| self.platform().is_up(a));
        log::info!(
            "link decision for {}: up={up}, session={}",
            address.map_or("startup".into(), mac),
            self.attached_address().map_or("none".into(), mac)
        );
        if let Some(a) = address {
            self.remove_retry(a);
            if !up {
                self.set_idle(a, IdleReason::None, "link down");
                if self.attached_address() == Some(a) {
                    self.detach("link down");
                }
                self.attach_other_up(a);
                return;
            }
            // Every link-up starts a new attach series for that pair.
            if self.idle(a) == IdleReason::AttachGaveUp {
                self.set_idle(a, IdleReason::None, "link up again");
            }
        }
        if let Some(current) = self.attached_address() {
            if let Some(a) = address
                && current != a
            {
                if self.platform().is_default_output(a) == Some(true) {
                    self.follow(a, "link up as the default output");
                    return;
                }
                log::info!("follow: link up {} is not the default output, keeping {}", mac(a), mac(current));
            }
            return;
        }
        let last = self.profile().last_used().unwrap_or(0);
        if self.can_auto_attach(last) && self.attach(last, if address.is_none() { "startup last-used" } else { "link-up last-used" }, false) {
            return;
        }
        let candidate = address.or_else(|| self.platform().devices().into_iter().find(|d| d.up).map(|d| d.address)).unwrap_or(0);
        if candidate != last && self.can_auto_attach(candidate) {
            self.attach(candidate, if address.is_none() { "startup first-up" } else { "link-up" }, false);
        } else {
            log::info!("link decision: nothing more to attach");
        }
    }

    fn connect(&mut self, a: u64) -> bool {
        if self.stopped {
            return false;
        }
        self.set_idle(a, IdleReason::None, "user connect");
        if self.attached_address() == Some(a) {
            return true;
        }
        if !self.platform().is_up(a) {
            log::info!("connect {} -> false (link not up)", mac(a));
            return false;
        }
        if self.attached().is_some() {
            self.detach("switch");
        }
        self.attach(a, "user", true)
    }

    /// Never pages.
    fn follow(&mut self, a: u64, why: &str) {
        if self.attached_address() == Some(a) || !self.platform().is_up(a) || self.idle(a) == IdleReason::UserDisconnected {
            log::info!("follow {} ({why}): nothing to do", mac(a));
            return;
        }
        log::info!("follow {} ({why}): switching", mac(a));
        if self.attached().is_some() {
            self.detach("follow default output");
        }
        self.attach(a, "follow default output", true);
    }

    /// `pair`: a pair without a session; `None` = the attached one.
    fn disconnect_begin(&mut self, pair: Option<u64>) -> Option<u64> {
        let attached = self.attached_address();
        let a = pair.or(attached)?;
        log::info!("disconnect {}{}", mac(a), if attached == Some(a) { "" } else { " (no session)" });
        self.remove_retry(a);
        lock(&self.shared.link_down).insert(a, false);
        self.set_idle(a, IdleReason::UserDisconnected, "user disconnect");
        if attached == Some(a) {
            self.detach("user disconnect");
            self.attach_other_up(a);
        }
        Some(a)
    }

    fn can_auto_attach(&self, a: u64) -> bool { a != 0 && self.platform().is_up(a) && self.idle(a) == IdleReason::None }

    fn can_retry(&self, a: u64) -> bool { self.platform().is_up(a) && self.idle(a) != IdleReason::UserDisconnected }

    /// One attempt now; on failure the next retry is scheduled. `new_series` restarts the count.
    fn attach(&mut self, a: u64, reason: &str, new_series: bool) -> bool {
        if new_series {
            self.remove_retry(a);
        }
        if self.try_attach(a, reason) {
            return true;
        }
        self.schedule_retry(a);
        false
    }

    fn remove_retry(&mut self, a: u64) {
        self.retries.remove(&a);
        lock(&self.shared.retrying).remove(&a);
    }

    fn retry_entry(&mut self, a: u64) -> &mut Retry {
        lock(&self.shared.retrying).insert(a);
        self.retries.entry(a).or_insert(Retry { attempts: 0, no_reports: 0, serial: 0 })
    }

    /// Replaces any pending retry; after the fast series the pair is marked AttachGaveUp and
    /// retried slowly.
    fn schedule_retry(&mut self, a: u64) {
        if self.stopped || !self.can_retry(a) {
            self.remove_retry(a);
            log::info!("attach {}: no retry (up={}, idle={:?})", mac(a), self.platform().is_up(a), self.idle(a));
            return;
        }
        let attempts = self.retry_entry(a).attempts;
        let delay = if attempts >= RETRY_DELAYS_MS.len() {
            if self.idle(a) != IdleReason::AttachGaveUp {
                log::warn!("attach {}: all fast retries failed with the link up; retrying every 30 s", mac(a));
                self.set_idle(a, IdleReason::AttachGaveUp, "retries exhausted");
                self.attach_other_up(a);
            }
            SLOW_RETRY_MS
        } else {
            RETRY_DELAYS_MS[attempts]
        };
        self.serial += 1;
        let serial = self.serial;
        let retry = self.retry_entry(a);
        if attempts < RETRY_DELAYS_MS.len() {
            retry.attempts += 1;
        }
        retry.serial = serial;
        log::info!("attach {}: retry {}/{} in {delay} ms", mac(a), retry.attempts, RETRY_DELAYS_MS.len());
        self.timers.push(Reverse((Instant::now() + self.shared.timings.ms(delay), a, serial)));
    }

    fn on_retry(&mut self, a: u64, serial: u64) {
        let Some(retry) = self.retries.get(&a).filter(|r| r.serial == serial) else { return };
        let reason = format!("retry {}/{}", retry.attempts, RETRY_DELAYS_MS.len());
        if self.attached().is_some() {
            log::info!("attach {}: {reason} skipped, a session is attached", mac(a));
            return;
        }
        if self.stopped || !self.can_retry(a) {
            log::info!("attach {}: {reason} stopped", mac(a));
            self.remove_retry(a);
            return;
        }
        if !self.try_attach(a, &reason) {
            self.schedule_retry(a);
        }
    }

    fn try_attach(&mut self, a: u64, reason: &str) -> bool {
        if self.stopped {
            return false;
        }
        if !self.platform().is_listed(a) {
            log::warn!("attach {} ({reason}): no AAP service device", mac(a));
            return false;
        }
        let transport = match self.platform().open_aap(a) {
            Ok(t) => t,
            Err(code) => {
                log::warn!("attach {} ({reason}): open failed, Win32 error {code}, up={}", mac(a), self.platform().is_up(a));
                if code == ERROR_DEVICE_NOT_CONNECTED {
                    // The service sees no link: correct a stale "up" so the next real link-up raises an event.
                    self.platform().recheck(a);
                }
                return false;
            }
        };
        log::info!("attach {} ({reason}): opened", mac(a));
        // Before the session reads the remembered capabilities and pod settings.
        self.check_pairing(a);
        let carry_over: Option<DeviceState> = lock(&self.shared.current)
            .reattaching
            .as_ref()
            .filter(|r| r.session.address() == a)
            .map(|r| r.session.state().clone());
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tx = lock(&self.shared.tx).clone();
        let app = self.shared.listener.clone();
        let options = SessionOptions { address: a, product_id: self.platform().product_id(a), carry_over, timings: self.shared.timings };
        let persist: Arc<dyn Persist> = self.shared.profile.clone();
        let session = Arc::new(Session::start(options, transport, persist, move |e| {
            match e {
                Event::Changed(c) => {
                    if c.contains(Change::IDENTITY) {
                        let _ = tx.send(Command::Identity(id));
                    }
                    if c.0 & (Change::IDENTITY.0 | Change::KEYS.0 | Change::CAPABILITIES.0) != 0 {
                        app(ManagerEvent::DevicesChanged);
                    }
                }
                Event::Ended(end) => {
                    let _ = tx.send(Command::Ended(id, end));
                }
                _ => {}
            }
            app(ManagerEvent::Session(a, e));
        }));
        let model = session.state().model_number.clone();
        self.seed_host_settings(a, model.as_deref());
        lock(&self.shared.current).session = Some(Attached { id, session });
        if let Err(e) = self.profile().set_last_used(a) {
            // Kept in memory and written with the next settings change; the attach goes on.
            log::warn!("lastUsed not saved: {e}");
        }
        self.set_idle(a, IdleReason::None, "attached");
        self.emit(ManagerEvent::Attached(a));
        let shared = self.shared.clone();
        thread::Builder::new().name("conn-hands-free".into()).spawn(move || hands_free_on_attach(&shared, a)).expect("spawn");
        self.emit(ManagerEvent::DevicesChanged);
        true
    }

    fn detach(&mut self, reason: &str) {
        let Some(attached) = lock(&self.shared.current).session.take() else { return };
        let session = &attached.session;
        let a = session.address();
        let (status, report_done) = {
            let st = session.state();
            (st.status, st.initial_report_done())
        };
        log::info!("detach {} ({reason}), status={status:?}", mac(a));
        // A completed initial report ends a run of sessions without one.
        if report_done && let Some(r) = self.retries.get_mut(&a) {
            r.no_reports = 0;
        }
        session.close();
        self.emit(ManagerEvent::Detached(a));
        self.emit(ManagerEvent::DevicesChanged);
    }

    /// The session ended on its own: with the link still up the same pair is retried (the count
    /// restarts only after Ready, so open-then-fail loops stay bounded); otherwise another pair is tried.
    fn on_ended(&mut self, id: u64, end: SessionEnd) {
        if end == SessionEnd::Closed {
            return;
        }
        let Some(attached) = self.attached().filter(|s| s.id == id) else {
            log::info!("session end ({end:?}): already detached");
            return;
        };
        let a = attached.session.address();
        let ready = attached.session.state().status == SessionStatus::Ready;
        log::info!("session {} ended: {end:?}, ready={ready}", mac(a));
        let reattach = end == SessionEnd::NoInitialReport && self.can_auto_attach(a);
        if reattach {
            // Shown until the re-attach ends, so the pair never looks detached in between.
            lock(&self.shared.current).reattaching = Some(attached.clone());
        }
        self.detach(match end {
            SessionEnd::LinkLost => "read error 1167",
            SessionEnd::NoInitialReport => "no initial report",
            _ => "read error",
        });
        if reattach {
            self.reattach_after_no_report(a);
            return;
        }
        if self.can_auto_attach(a) {
            log::info!("session end with the link still up: retrying attach");
            if ready {
                self.remove_retry(a);
            }
            self.schedule_retry(a);
            return;
        }
        self.attach_other_up(a);
    }

    /// Reopens only the AAP session (the audio link stays up), at most 3 times in a row, then marks
    /// the pair AttachGaveUp without slow retries. A new retry series restarts the count.
    fn reattach_after_no_report(&mut self, a: u64) {
        let retry = self.retry_entry(a);
        retry.no_reports += 1;
        let no_reports = retry.no_reports;
        if no_reports >= NO_REPORT_SESSIONS {
            log::warn!("attach {}: no initial report in {NO_REPORT_SESSIONS} sessions in a row; giving up", mac(a));
            lock(&self.shared.current).reattaching = None;
            self.remove_retry(a);
            self.set_idle(a, IdleReason::AttachGaveUp, "no initial report");
            self.attach_other_up(a);
            return;
        }
        let attached = self.attach(a, &format!("no initial report, session {}/{NO_REPORT_SESSIONS}", no_reports + 1), false);
        lock(&self.shared.current).reattaching = None;
        if !attached {
            // Opening failed: the pair now shows as detached while the fast retries run.
            self.emit(ManagerEvent::DevicesChanged);
        }
    }

    /// Attaches another pair whose link is up (last-used first), skipping held-back pairs.
    fn attach_other_up(&mut self, excluded: u64) {
        if self.attached().is_some() || self.stopped {
            return;
        }
        let last = self.profile().last_used().unwrap_or(0);
        if last != excluded && self.can_auto_attach(last) && self.attach(last, "fallback last-used", true) {
            return;
        }
        for d in self.platform().devices() {
            let a = d.address;
            if a != excluded && a != last && self.can_auto_attach(a) && self.attach(a, "fallback", true) {
                return;
            }
        }
        log::info!("fallback: no other pair to attach (excluded {})", mac(excluded));
    }

    /// Keeps the 0x1D model so the device list shows it while the pair is not attached.
    fn save_model(&self, id: u64) {
        let Some(attached) = self.attached().filter(|s| s.id == id) else { return };
        let (number, name) = {
            let st = attached.session.state();
            (st.model_number.clone(), st.model_name.clone())
        };
        if let (Some(number), Some(name)) = (number, name)
            && let Err(e) = self.profile().set_model(attached.session.address(), DeviceModel { number, name })
        {
            log::warn!("model not saved: {e}");
        }
    }

    // ---- pairings and host settings ----

    fn seed_all_host_settings(&self) {
        for d in self.platform().devices() {
            let model = self.profile().model(d.address).map(|m| m.number).or_else(|| models::model_number_of(d.product_id).map(str::to_string));
            self.seed_host_settings(d.address, model.as_deref());
        }
    }

    /// A pair without the stereo mic stream keeps Hands-Free by default (its only mic without HD
    /// voice), and its HD voice mic starts in Wide Spectrum.
    fn seed_host_settings(&self, a: u64, model_number: Option<&str>) {
        if models::has_stereo_mic(model_number) {
            return;
        }
        let seed = HostSettings { disable_hands_free: false, mic_mode: MicMode::WideSpectrum, ..HostSettings::default() };
        if let Err(e) = self.profile().set_host_settings_if_missing(a, seed) {
            log::warn!("host settings of {} not saved: {e}", mac(a));
        }
    }

    /// True when a re-paired pair's remembered data was cleared.
    fn check_pairings(&self) -> bool { self.platform().devices().iter().fold(false, |cleared, d| self.check_pairing(d.address) | cleared) }

    /// A new install date of the pair's Windows entry means it was removed and paired again.
    fn check_pairing(&self, a: u64) -> bool {
        let Some(date) = self.platform().install_date(a) else {
            log::info!("pairing date of {}: not readable, unchanged", mac(a));
            return false;
        };
        let platform = &self.shared.platform;
        self.profile().set_pairing_date(a, date, |stored| platform.has_entry_dated(a, stored)).unwrap_or_else(|e| {
            log::warn!("pairing date not saved: {e}");
            false
        })
    }
}

/// From the attach until Windows' Hands-Free is turned off for a pair that still has it on.
const HANDS_FREE_SETTLE_MS: u64 = 10_000;

fn hands_free_on_attach(shared: &Shared, a: u64) {
    let attached_id = || lock(&shared.current).session.as_ref().map(|s| (s.id, s.session.clone()));
    let Some((id, session)) = attached_id() else { return };
    let mut settings = shared.profile.host_settings(a);
    let hd_voice = shared.hd_voice_on(a, &settings);
    shared.emit(ManagerEvent::HdVoiceChanged(a, hd_voice));
    let disable = settings.disable_hands_free || hd_voice;
    // Windows sets up the pair's audio endpoints right after the link comes up; turning Hands-Free
    // off during that leaves the stereo output without sound until Hands-Free connects again.
    if disable && shared.platform.hands_free_enabled(a) {
        log::info!("hands-free {}: on in Windows, turned off once its audio is set up", mac(a));
        let same = || attached_id().is_some_and(|(now, _)| now == id);
        // Also not during a call: that would leave the stereo output paused for good.
        loop {
            thread::sleep(shared.timings.ms(HANDS_FREE_SETTLE_MS));
            if !(same() && session.call_audio()) {
                break;
            }
        }
        // Detached meanwhile: the next attach applies it. A settings change meanwhile applied its own.
        settings = shared.profile.host_settings(a);
        if !same() || !(settings.disable_hands_free || shared.hd_voice_on(a, &settings)) {
            log::info!("hands-free {}: left as it is (detached or no longer wanted off)", mac(a));
            return;
        }
    }
    let mut changing = false;
    let result = shared.apply_hands_free(
        a,
        disable,
        &mut || {
            if !changing {
                changing = true;
                shared.emit(ManagerEvent::HandsFreeChanging(a, true));
            }
        },
        1,
        750,
    );
    if let Err(e) = &result {
        log::warn!("hands-free on attach failed: {e}");
        shared.emit(ManagerEvent::HandsFreeFailed(a, e));
    }
    if changing {
        shared.emit(ManagerEvent::HandsFreeChanging(a, false));
    }
}

#[cfg(test)]
mod tests;
