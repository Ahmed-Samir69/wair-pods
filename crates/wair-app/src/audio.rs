//! The audio helpers the core feeds, as `Program.cs` creates them before the connection manager
//! starts: the mic pipeline (`MicPipeline.cs`, with the service's virtual mic, `VirtualMic.cs`),
//! the mixer (`Mixer.cs`, which plays the mic directly), ear pause (`EarPause.cs`), conversation
//! ducking (`ConversationDucker.cs`) and the low-latency keep-alive (`LowLatencyKeepAlive.cs`).
//!
//! The core's events arrive on its own threads, a session's from inside its locks, where reading
//! the pair's state could deadlock; so they are posted to one feeding thread, which reads the
//! session and host settings and hands them on. The session's audio events (mic packets, call
//! audio, the HD voice link) come with no session lock held and borrow their data: they go to the
//! pipeline at once ([`Media::session_audio`]). Host settings and mic config changed by the app go
//! straight to the helpers ([`Media::host_settings_changed`], [`Media::mic_config_changed`]).
//!
//! The pipeline reports through [`MicReports`] from under its own lock: those calls only record,
//! post to the feeding thread and mark the snapshot, never call back into the pipeline.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use wair_audio::codec::voice_encoder::{self, OpenLoopback};
use wair_audio::media::ducker::ConversationDucker;
use wair_audio::media::ear_pause::EarPause;
use wair_audio::media::keep_alive::{LowLatencyKeepAlive, PlaySound};
use wair_audio::mixer::{MicFeed, Mixer, PairSource};
use wair_audio::pipeline::{MicHost, MicPipeline, MicSession, MicSlot, MicStatus, StageLoad};
use wair_audio::virtual_mic::{MicPipe, VirtualMic};
use wair_core::device::Change;
use wair_core::session::Event;
use wair_core::settings::{HostSettings, MicConfig};
use wair_win::bluetooth::ContainerGuid;
use wair_win::pipe::Pipe;

use crate::backend::{self, Toast};

/// What the feeding thread hands on.
enum Feed {
    Attached(u64),
    Detached(u64),
    /// An event of the attached session that ear pause, ducking or the mic pipeline reads.
    Changed(u64, Change),
    PairsChanged,
    /// Limited mode: the pair Windows has linked, with no session.
    Linked(Option<u64>),
    /// The core's runtime is up: feeds a session that attached before it was.
    Resync,
    /// The mic became a Problem while an app captures: toasts its fault code.
    MicProblem,
    /// A toast the pipeline asked for from under its lock.
    Toast(Toast, u64),
    Stop,
}

/// The changes ear pause and ducking act on.
pub const WATCHED: u32 = Change::EAR.0 | Change::SETTINGS.0 | Change::CONVERSATION_LEVEL.0;
/// The changes the mic pipeline acts on: the model reported, the session ready.
const MIC_WATCHED: u32 = Change::IDENTITY.0 | Change::CONNECTION.0;

/// The core's pairs, for the mixer.
struct Pairs;

impl PairSource for Pairs {
    fn pairs(&self) -> Vec<u64> { backend::get().map(|c| c.pair_addresses()).unwrap_or_default() }

    fn container_id(&self, address: u64) -> Option<ContainerGuid> { wair_win::bluetooth::container_guid(address) }
}

/// The service's virtual mic pipe for [`VirtualMic`]: a closed pipe reads as an empty message.
struct MicConnection(Pipe);

impl MicPipe for MicConnection {
    fn read(&self) -> io::Result<Vec<u8>> {
        match self.0.read(None) {
            Ok(Some(message)) => Ok(message),
            // Only with a timeout, which this read has not.
            Ok(None) => Err(io::ErrorKind::TimedOut.into()),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn write(&self, message: &[u8]) -> io::Result<()> { self.0.write(message) }

    fn cancel(&self) { self.0.cancel() }
}

/// A slot's newest request while it loads: the option's id, "" for Off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicLoading {
    pub mode: Option<String>,
    pub enhancement: Option<String>,
}

#[derive(Default)]
struct Seen {
    status: Option<MicStatus>,
    capturing: bool,
}

/// What the mic pipeline reports (`TrayApp.OnMicStatus`, `OnMicStage`, `StageStopped`, the
/// capture change `ApplyCaptureLocked` acts on). Every call comes under the pipeline's lock.
struct MicReports {
    ducker: Arc<ConversationDucker>,
    tx: Sender<Feed>,
    seen: Mutex<Seen>,
    loading: Arc<Mutex<MicLoading>>,
}

impl MicHost for MicReports {
    fn status_changed(&self, status: MicStatus) {
        let mut seen = lock(&self.seen);
        // Entering Problem while an app captures toasts the fault code, which only the pipeline
        // knows: read on the feeding thread, out of its lock.
        if status == MicStatus::Problem && seen.status != Some(MicStatus::Problem) && seen.capturing {
            let _ = self.tx.send(Feed::MicProblem);
        }
        seen.status = Some(status);
        drop(seen);
        log::info!("mic: {status:?}");
        mark();
    }

    fn capture_changed(&self, capturing: bool) {
        lock(&self.seen).capturing = capturing;
        self.ducker.capture_changed(capturing);
        // On efficiency cores the mode model's workers fall behind.
        wair_win::power::set_speed_throttling(!capturing);
        wair_win::power::set_performance_cores_only(capturing);
        mark();
    }

    fn stage_changed(&self, address: u64, slot: MicSlot, id: Option<&str>, load: StageLoad, code: Option<&'static str>) {
        let loading = (load == StageLoad::Loading).then(|| id.unwrap_or_default().to_string());
        {
            let mut l = lock(&self.loading);
            match slot {
                MicSlot::Mode => l.mode = loading,
                MicSlot::Enhancement => l.enhancement = loading,
            }
        }
        // A load dropped by a detach (address 0) says nothing.
        if load == StageLoad::Failed && address != 0 {
            log::warn!("mic: {slot:?} {} failed to load ({})", id.unwrap_or("off"), code.unwrap_or("M0"));
            let _ = self.tx.send(Feed::Toast(Toast::MicModelFailed(code), address));
        }
        mark();
    }

    fn stage_stopped(&self, address: u64) { let _ = self.tx.send(Feed::Toast(Toast::MicModeStopped, address)); }

    fn hands_free_mic_in_use(&self, address: u64) -> bool {
        wair_win::audio::hands_free_mic_in_use(address).unwrap_or_else(|e| {
            log::info!("mic: Hands-Free mic use unknown: {e}");
            false
        })
    }

    fn open_loopback(&self, address: u64) -> OpenLoopback { voice_encoder::windows_loopback(wair_win::bluetooth::container_guid(address)) }
}

pub struct Media {
    /// Before the mic: it plays the mic directly, so it goes first.
    pub mixer: Mixer,
    pub mic: Arc<MicPipeline>,
    ear_pause: EarPause,
    ducker: Arc<ConversationDucker>,
    keep_alive: LowLatencyKeepAlive<PlaySound>,
    /// Times Windows refused the keep-alive's sound, so a Low latency change can tell it failed.
    pub keep_alive_failures: Arc<AtomicU32>,
    /// The mic stages loading, for the mic pages' spinners.
    mic_loading: Arc<Mutex<MicLoading>>,
    tx: Sender<Feed>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl Media {
    /// Creates the helpers and the feeding thread. `profile`: the settings the mixer keeps its
    /// picks in and the mic config.
    pub fn start(profile: Arc<wair_core::profile::Profile>) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let ducker = Arc::new(ConversationDucker::start_windows(false));
        let mic_loading = Arc::new(Mutex::new(MicLoading::default()));
        let reports = MicReports { ducker: ducker.clone(), tx: tx.clone(), seen: Mutex::default(), loading: mic_loading.clone() };
        let config = profile.lock().settings.mic.clone();
        let mic = Arc::new(MicPipeline::new(Arc::new(reports), config, |state_changed| {
            let connect: wair_audio::virtual_mic::ConnectPipe =
                Box::new(|| wair_win::pipe::connect_mic().map(|p| Arc::new(MicConnection(p)) as Arc<dyn MicPipe>));
            Arc::new(VirtualMic::new(connect, state_changed))
        }));
        let mixer = Mixer::new(profile, Arc::new(Pairs), Some(mic.clone() as Arc<dyn MicFeed>), mark);
        let failures = Arc::new(AtomicU32::new(0));
        let f = failures.clone();
        let keep_alive = LowLatencyKeepAlive::new(PlaySound, move || {
            f.fetch_add(1, Ordering::SeqCst);
            if let Some(core) = backend::get() {
                core.toast_attached(Toast::LowLatencyFailed);
            }
        });
        let media = Arc::new(Self {
            mixer,
            mic,
            ear_pause: EarPause::start_windows(wair_win::audio::is_default_output),
            ducker,
            keep_alive,
            keep_alive_failures: failures,
            mic_loading,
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
        if change.0 & (WATCHED | MIC_WATCHED) != 0 {
            self.post(Feed::Changed(address, change));
        }
    }

    /// A mic packet, call audio, or the HD voice link's state or data of the attached session:
    /// on the session's read loop, which holds none of its locks.
    pub fn session_audio(&self, address: u64, event: &Event) { self.mic.session_event(address, event); }

    pub fn pairs_changed(&self) { self.post(Feed::PairsChanged); }

    /// Limited mode (an adapter AAP cannot use): the pair connected here without a session. Only
    /// the mixer and the low-latency keep-alive follow it; they need no AAP.
    pub fn linked(&self, address: Option<u64>) { self.post(Feed::Linked(address)); }

    pub fn resync(&self) { self.post(Feed::Resync); }

    /// A pair's host settings changed (`SettingsStore.HostSettingsChanged`): on the caller's
    /// thread, so a refused keep-alive shows in [`Media::keep_alive_failures`] on return.
    pub fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        self.mic.host_settings_changed(address, settings);
        self.keep_alive.host_settings_changed(address, settings);
        self.ducker.host_settings_changed(address, settings);
    }

    /// The mic config was saved (`SettingsStore.MicConfigChanged`).
    pub fn mic_config_changed(&self, config: &MicConfig) { self.mic.mic_config_changed(config); }

    pub fn mic_loading(&self) -> MicLoading { lock(&self.mic_loading).clone() }

    /// Sends the mic's STOP before an intentional detach and waits for it: AirPods cut off
    /// mid-stream may reconnect on their own.
    pub fn stop_mic_stream(&self) {
        if !self.mic.stop_stream().wait() {
            log::info!("mic: STOP before detach not written");
        }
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
        // Limited mode's pair, fed to the mixer and the keep-alive only.
        let mut linked: Option<u64> = None;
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
                    // Waits for the mic thread to reset, so the next attach starts clean.
                    self.mic.detached(a);
                    self.mixer.detached(a);
                    self.ear_pause.detached(a);
                    self.ducker.detached(a);
                    self.keep_alive.detached(a);
                }
                Feed::Changed(a, change) => {
                    if fed != Some(a) {
                        continue;
                    }
                    if change.0 & MIC_WATCHED != 0 {
                        self.mic.session_event(a, &Event::Changed(change));
                    }
                    if change.0 & WATCHED == 0 {
                        continue;
                    }
                    let Some(session) = backend::get().and_then(|c| c.session()).filter(|s| s.address() == a) else { continue };
                    let state = session.state().clone();
                    self.ear_pause.changed(change, &state);
                    self.ducker.changed(change, &state);
                }
                Feed::PairsChanged => self.mixer.pairs_changed(),
                Feed::Linked(a) => {
                    if a == linked {
                        continue;
                    }
                    if let Some(old) = linked.take() {
                        self.mixer.detached(old);
                        self.keep_alive.detached(old);
                    }
                    if let (Some(a), Some(core)) = (a, backend::get()) {
                        self.mixer.attached(a);
                        self.keep_alive.attached(a, &core.profile().host_settings(a));
                        linked = Some(a);
                    }
                }
                Feed::MicProblem => {
                    let code = self.mic.fault_code();
                    log::warn!("mic: problem while an app captures ({})", code.unwrap_or("no code"));
                    if let Some(core) = backend::get() {
                        core.toast_attached(Toast::MicFailed(code));
                    }
                }
                Feed::Toast(t, address) => {
                    if let Some(core) = backend::get() {
                        core.toast_for(t, address);
                    }
                }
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
        self.mic.attached(session as Arc<dyn MicSession>, &core.pair_name(address), &host);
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
