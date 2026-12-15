//! The audio helpers the core feeds, as `Program.cs` creates them before the connection manager
//! starts: the mixer (`Mixer.cs`), ear pause (`EarPause.cs`), conversation ducking
//! (`ConversationDucker.cs`) and the low-latency keep-alive (`LowLatencyKeepAlive.cs`).
//!
//! The core's events arrive on its own threads, a session's from inside its locks, where reading
//! the pair's state could deadlock; so they are posted to one feeding thread, which reads the
//! session and host settings and hands them on. Host settings changed by the app go straight to
//! the helpers ([`Media::host_settings_changed`]).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use wair_audio::media::ducker::ConversationDucker;
use wair_audio::media::ear_pause::EarPause;
use wair_audio::media::keep_alive::{LowLatencyKeepAlive, PlaySound};
use wair_audio::mixer::{Mixer, PairSource};
use wair_core::device::Change;
use wair_core::settings::HostSettings;
use wair_win::bluetooth::ContainerGuid;

use crate::backend::{self, Toast};

/// What the feeding thread hands on.
enum Feed {
    Attached(u64),
    Detached(u64),
    /// An event of the attached session that ear pause or ducking reads.
    Changed(u64, Change),
    PairsChanged,
    /// The core's runtime is up: feeds a session that attached before it was.
    Resync,
    Stop,
}

/// The changes ear pause and ducking act on.
pub const WATCHED: u32 = Change::EAR.0 | Change::SETTINGS.0 | Change::CONVERSATION_LEVEL.0;

/// The core's pairs, for the mixer.
struct Pairs;

impl PairSource for Pairs {
    fn pairs(&self) -> Vec<u64> { backend::get().map(|c| c.pair_addresses()).unwrap_or_default() }

    fn container_id(&self, address: u64) -> Option<ContainerGuid> { wair_win::bluetooth::container_guid(address) }
}

pub struct Media {
    pub mixer: Mixer,
    ear_pause: EarPause,
    ducker: ConversationDucker,
    keep_alive: LowLatencyKeepAlive<PlaySound>,
    /// Times Windows refused the keep-alive's sound, so a Low latency change can tell it failed.
    pub keep_alive_failures: Arc<AtomicU32>,
    tx: Sender<Feed>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl Media {
    /// Creates the helpers and the feeding thread. `profile`: the settings the mixer keeps its
    /// picks in.
    pub fn start(profile: Arc<wair_core::profile::Profile>) -> Arc<Self> {
        // Mic pipeline: phase 4, next. Until it is wired, WPods' virtual mic is captured through
        // Windows like any endpoint (`mic: None`), and no app is known to capture from it.
        let mixer = Mixer::new(profile, Arc::new(Pairs), None, mark);
        let failures = Arc::new(AtomicU32::new(0));
        let f = failures.clone();
        let keep_alive = LowLatencyKeepAlive::new(PlaySound, move || {
            f.fetch_add(1, Ordering::SeqCst);
            if let Some(core) = backend::get() {
                core.toast_attached(Toast::LowLatencyFailed);
            }
        });
        let (tx, rx) = mpsc::channel();
        let media = Arc::new(Self {
            mixer,
            ear_pause: EarPause::start_windows(wair_win::audio::is_default_output),
            ducker: ConversationDucker::start_windows(false),
            keep_alive,
            keep_alive_failures: failures,
            tx,
            worker: Mutex::new(None),
        });
        let m = media.clone();
        match thread::Builder::new().name("audio-feed".into()).spawn(move || m.feed_loop(rx)) {
            Ok(worker) => *lock(&media.worker) = Some(worker),
            Err(e) => log::error!("audio: no feeding thread: {e}"),
        }
        media
    }

    fn post(&self, f: Feed) { let _ = self.tx.send(f); }

    pub fn attached(&self, address: u64) { self.post(Feed::Attached(address)); }

    pub fn detached(&self, address: u64) { self.post(Feed::Detached(address)); }

    pub fn changed(&self, address: u64, change: Change) {
        if change.0 & WATCHED != 0 {
            self.post(Feed::Changed(address, change));
        }
    }

    pub fn pairs_changed(&self) { self.post(Feed::PairsChanged); }

    pub fn resync(&self) { self.post(Feed::Resync); }

    /// A pair's host settings changed (`SettingsStore.HostSettingsChanged`): on the caller's
    /// thread, so a refused keep-alive shows in [`Media::keep_alive_failures`] on return.
    pub fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        self.keep_alive.host_settings_changed(address, settings);
        self.ducker.host_settings_changed(address, settings);
    }

    /// Stops the feeding thread; the helpers stop when the last reference drops.
    pub fn stop(&self) {
        self.post(Feed::Stop);
        if let Some(w) = lock(&self.worker).take() {
            let _ = w.join();
        }
    }

    fn feed_loop(&self, rx: Receiver<Feed>) {
        // The pair the helpers were told is attached.
        let mut fed: Option<u64> = None;
        while let Ok(f) = rx.recv() {
            match f {
                Feed::Attached(a) => self.feed_attached(a, &mut fed),
                Feed::Resync => {
                    let attached = backend::get().and_then(|c| c.session()).map(|s| s.address());
                    if let Some(a) = attached.filter(|&a| fed != Some(a)) {
                        self.feed_attached(a, &mut fed);
                    }
                }
                Feed::Detached(a) => {
                    if fed == Some(a) {
                        fed = None;
                    }
                    self.mixer.detached(a);
                    self.ear_pause.detached(a);
                    self.ducker.detached(a);
                    self.keep_alive.detached(a);
                }
                Feed::Changed(a, change) => {
                    if fed != Some(a) {
                        continue;
                    }
                    let Some(session) = backend::get().and_then(|c| c.session()).filter(|s| s.address() == a) else { continue };
                    let state = session.state().clone();
                    self.ear_pause.changed(change, &state);
                    self.ducker.changed(change, &state);
                }
                Feed::PairsChanged => self.mixer.pairs_changed(),
                Feed::Stop => return,
            }
        }
    }

    fn feed_attached(&self, address: u64, fed: &mut Option<u64>) {
        let Some(core) = backend::get() else { return };
        // Gone again already: its Detached follows.
        let Some(session) = core.session().filter(|s| s.address() == address) else { return };
        let state = session.state().clone();
        let host = core.profile().host_settings(address);
        *fed = Some(address);
        self.mixer.attached(address);
        self.ear_pause.attached(address, &state);
        self.ducker.attached(address, &host);
        self.keep_alive.attached(address, &host);
    }
}

fn mark() {
    if let Some(core) = backend::get() {
        core.mark();
    }
}
