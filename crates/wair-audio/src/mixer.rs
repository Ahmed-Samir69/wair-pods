//! The mixer (`Mixer.cs` over the helper DLL's `mixer.cpp`): plays the endpoints picked on the
//! Mixer page in the attached pair, each at its own volume, on top of Windows audio, and forgets
//! the settings of endpoints Windows no longer knows. Also a loopback capture of what Windows
//! plays to a pair ([`Loopback`]).
//!
//! The engine plays to the attached pair's A2DP endpoint, or its Hands-Free one while Hands-Free
//! is active, on one real-time thread that exists only while there is something to play. Render
//! endpoints are captured by loopback; WPods' own virtual mic is played straight from the mic
//! pipeline ([`MicFeed`]) instead of through Windows.
//!
//! The app wires it: the settings ([`MixerSettings`], implemented for [`Profile`]), the known
//! pairs and their container IDs ([`PairSource`]), the mic ([`MicFeed`]), and the connection
//! events ([`Mixer::attached`], [`Mixer::detached`], [`Mixer::pairs_changed`]).

mod book;
mod endpoints;
mod engine;
mod fifo;
mod format;
mod loopback;

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;

use wair_core::profile::Profile;
use wair_core::settings::MixerConfig;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::core::{GUID, HRESULT, Result};

pub use loopback::{LOOPBACK_RATE, Loopback};

pub(crate) use engine::use_performance_cores;

use book::{Book, EngineOps};
use engine::{EngineEvent, EngineHandle, EngineShared};

/// Keeps the process' multithreaded apartment alive (once, never released), so COM and WinRT
/// calls work on threads that never initialized COM: they run as implicit MTA.
pub(crate) fn ensure_mta() -> Result<()> {
    static MTA: OnceLock<HRESULT> = OnceLock::new();
    // SAFETY: no arguments besides the cookie, which is kept forever.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map_or_else(|e| e.code(), |_| HRESULT(0))).ok()
}

/// An endpoint's direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MixerFlow {
    Output = 0,
    Input = 1,
}

/// Windows' `DEVICE_STATE_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MixerState {
    Active = 1,
    Disabled = 2,
    NotPresent = 4,
    Unplugged = 8,
}

/// One endpoint on the Mixer page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixerDevice {
    pub id: String,
    pub name: String,
    pub flow: MixerFlow,
    pub state: MixerState,
    /// The pair whose Hands-Free mic this is, else 0.
    pub pair: u64,
    /// WPods' virtual mic, which the mixer plays directly from the mic pipeline instead of through Windows.
    pub own_mic: bool,
}

/// Where the mixer's picks, volumes and on/off are kept (`settings.json`'s `mixer`).
pub trait MixerSettings: Send + Sync {
    fn mixer(&self) -> MixerConfig;
    /// Stores the config (kept in memory even when saving fails).
    fn set_mixer(&self, config: MixerConfig) -> io::Result<()>;
}

impl MixerSettings for Profile {
    fn mixer(&self) -> MixerConfig { self.lock().settings.mixer.clone() }

    fn set_mixer(&self, config: MixerConfig) -> io::Result<()> {
        self.update(|s| {
            let changed = s.settings.mixer != config;
            s.settings.mixer = config;
            changed
        })
        .map(|_| ())
    }
}

/// The pairs the app knows, and which endpoints belong to them.
pub trait PairSource: Send + Sync {
    /// The known pairs' addresses (the connection manager's devices).
    fn pairs(&self) -> Vec<u64>;
    /// The container ID of the pair's present `BTHENUM\DEV_<address>` devnode, shared by its
    /// audio endpoints (`wair_win::bluetooth::container_id`); `None` when it has none.
    fn container_id(&self, address: u64) -> Option<GUID>;
}

/// The mic pipeline as the mixer uses it, for WPods' own virtual mic.
pub trait MicFeed: Send + Sync {
    /// The mic pipeline should stream the AirPods mic (`SetDirectListener`): true while the mixer
    /// is on with WPods' mic picked and a pair attached.
    fn set_direct_listener(&self, on: bool);
    /// The engine opened its direct source: empty the mic's jitter buffer (`wpn_jitter_reset`)
    /// and feed it the processed mic PCM (mono 48 kHz) from now on.
    fn open_direct(&self);
    /// The direct source closed: stop feeding the jitter buffer.
    fn close_direct(&self);
    /// The next `out.len()` samples, int16 scale (-32768..32767), mono 48 kHz; never fails
    /// (concealment or silence when the PCM ran out). Called on the real-time engine thread.
    fn pull(&self, out: &mut [f32]);
}

#[derive(Default)]
struct RefreshFlags {
    pending: bool,
    running: bool,
    disposed: bool,
}

struct Shared {
    book: Mutex<Book>,
    /// Kept apart from `book`, so the endpoint notification thread never waits for a settings save.
    refresh: Mutex<RefreshFlags>,
    pairs: Arc<dyn PairSource>,
    engine: Option<Arc<EngineShared>>,
    changed: Box<dyn Fn() + Send + Sync>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl Shared {
    /// Coalesced: one worker at a time, which runs again when asked meanwhile.
    fn refresh(self: &Arc<Self>) {
        {
            let mut f = lock(&self.refresh);
            if f.disposed {
                return;
            }
            f.pending = true;
            if f.running {
                return;
            }
            f.running = true;
        }
        let s = self.clone();
        let spawned = thread::Builder::new().name("mixer refresh".into()).spawn(move || s.run_refresh());
        if let Err(e) = spawned {
            log::warn!("mixer: refresh not started: {e}");
            lock(&self.refresh).running = false;
        }
    }

    fn run_refresh(&self) {
        loop {
            {
                let mut f = lock(&self.refresh);
                if !f.pending || f.disposed {
                    f.running = false;
                    return;
                }
                f.pending = false;
            }
            if self.enumerate() {
                (self.changed)();
            }
        }
    }

    /// False when Windows could not list the endpoints: the previous list and the settings stay.
    fn enumerate(&self) -> bool {
        let pairs: HashSet<u64> = self.pairs.pairs().into_iter().collect();
        let containers: Vec<(GUID, u64)> = pairs.iter().filter_map(|&a| self.pairs.container_id(a).map(|c| (c, a))).collect();
        match endpoints::enum_devices(&containers) {
            Ok(found) => lock(&self.book).apply_list(found, pairs),
            Err(e) => {
                log::warn!("mixer: endpoints not listed: {e}");
                false
            }
        }
    }
}

/// The Mixer page's engine. Create it before the connection manager starts; dropping it stops
/// everything.
pub struct Mixer {
    shared: Arc<Shared>,
}

impl Mixer {
    /// `changed` runs on a worker thread when the device list or the settings changed; `mic`:
    /// the mic pipeline, `None` to capture WPods' mic through Windows like any endpoint.
    pub fn new(
        settings: Arc<dyn MixerSettings>,
        pairs: Arc<dyn PairSource>,
        mic: Option<Arc<dyn MicFeed>>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new_cyclic(|weak: &Weak<Shared>| {
            let w = weak.clone();
            // Endpoint notification thread or engine thread: never blocks, so the list is
            // refreshed on a worker. A source gone for good shows as missing in the next list.
            let callback = Box::new(move |event: EngineEvent| {
                if let EngineEvent::SourceGone(id) = event {
                    log::info!("mixer: source gone: {id}");
                }
                if let Some(s) = w.upgrade() {
                    s.refresh();
                }
            });
            let engine = match EngineShared::init(callback, pairs.clone(), mic.clone()) {
                Ok(e) => Some(e),
                Err(e) => {
                    log::warn!("mixer: engine not available: init error {e}");
                    None
                }
            };
            let ops = engine.clone().map(|e| Arc::new(EngineHandle(e)) as Arc<dyn EngineOps>);
            Shared {
                book: Mutex::new(Book::new(settings, ops, mic)),
                refresh: Mutex::default(),
                pairs,
                engine,
                changed: Box::new(changed),
            }
        });
        shared.refresh();
        Self { shared }
    }

    /// Whether the engine runs (else only the list and the settings work).
    pub fn available(&self) -> bool { self.shared.engine.is_some() }

    /// Inputs first, then outputs; in each, active endpoints first, then by name.
    pub fn devices(&self) -> Arc<[MixerDevice]> { lock(&self.shared.book).devices() }

    /// Picks or unpicks a listed endpoint; its volume is kept either way.
    pub fn set_picked(&self, id: &str, on: bool) { lock(&self.shared.book).set_picked(id, on); }

    /// Sets a listed endpoint's volume (0..=100) at once; saved only when `save` (slider released).
    pub fn set_volume(&self, id: &str, percent: i32, save: bool) { lock(&self.shared.book).set_volume(id, percent, save); }

    /// Plays the picked endpoints or stops them all; the picks and volumes stay either way.
    pub fn set_enabled(&self, on: bool) { lock(&self.shared.book).set_enabled(on); }

    /// A session attached: play to that pair.
    pub fn attached(&self, address: u64) { lock(&self.shared.book).set_target(address); }

    pub fn detached(&self, address: u64) { lock(&self.shared.book).detached(address); }

    /// The known pairs changed: a newly paired pair's outputs must leave the list and its
    /// Hands-Free mic be marked.
    pub fn pairs_changed(&self) {
        let pairs = self.shared.pairs.pairs();
        if !lock(&self.shared.book).knows_pairs(&pairs) {
            self.shared.refresh();
        }
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        {
            let mut book = lock(&self.shared.book);
            if book.disposed() {
                return;
            }
            book.dispose();
        }
        lock(&self.shared.refresh).disposed = true;
        // No callback runs after this returns.
        if let Some(e) = &self.shared.engine {
            e.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    struct NoPairs;
    impl PairSource for NoPairs {
        fn pairs(&self) -> Vec<u64> { Vec::new() }
        fn container_id(&self, _: u64) -> Option<GUID> { None }
    }

    /// Settings in memory only: the live test never writes the user's settings.
    #[derive(Default)]
    struct Memory(Mutex<MixerConfig>);
    impl MixerSettings for Memory {
        fn mixer(&self) -> MixerConfig { self.0.lock().unwrap().clone() }
        fn set_mixer(&self, config: MixerConfig) -> io::Result<()> {
            *self.0.lock().unwrap() = config;
            Ok(())
        }
    }

    /// Live: starts the mixer with nothing picked and no pair (so no stream opens and nothing
    /// plays), waits for the first endpoint list and prints it.
    #[test]
    #[ignore = "live: lists Windows' audio endpoints through the mixer"]
    fn live_mixer_lists_endpoints() {
        let lists = Arc::new(AtomicUsize::new(0));
        let l = lists.clone();
        let mixer = Mixer::new(Arc::new(Memory::default()), Arc::new(NoPairs), None, move || {
            l.fetch_add(1, Ordering::SeqCst);
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while lists.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        println!("engine available: {}", mixer.available());
        for d in mixer.devices().iter() {
            println!("  {:?} {:?} own_mic={} {}", d.flow, d.state, d.own_mic, d.name);
        }
        assert!(lists.load(Ordering::SeqCst) > 0);
        assert!(!mixer.devices().is_empty());
        assert!(mixer.devices().iter().all(|d| d.state != MixerState::NotPresent));
    }
}
