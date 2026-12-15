//! AirPods mic to virtual mic (`MicPipeline.cs`): streams 0x58 audio while an app captures or the
//! mixer plays it (with low mic latency all the time, decoded only then). The session read loop only
//! queues the audio packets; one real-time mic thread (MMCSS Pro Audio, performance cores) decodes
//! AAC-ELD and runs mode model, gain, enhancement and limiter in float before one 16-bit conversion.
//!
//! With HD voice on for the attached pair, the service's Hands-Free voice link is the source
//! instead: started and stopped with 0xF1, its uplink (0x05) decoded by [`VoiceDecoder`] into the
//! same stages. Its downlink carries what Windows plays to the pair ([`VoiceEncoder`]), as the
//! AirPods play no A2DP meanwhile.
//!
//! The app feeds it: [`MicPipeline::attached`] and [`MicPipeline::detached`] from the connection
//! manager, every event of the attached session ([`MicPipeline::session_event`]), host settings
//! and mic config changes. It reports through [`MicHost`], writes to the AirPods through
//! [`MicSession`], and to the service's virtual mic through [`MicOutput`] ([`VirtualMic`]). The
//! mixer plays it directly through its [`crate::mixer::MicFeed`] implementation.
//!
//! [`VirtualMic`]: crate::virtual_mic::VirtualMic

mod direct;
mod packet;
mod slot;
mod worker;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wair_core::device::{Change, SessionStatus};
use wair_core::mac;
use wair_core::models;
use wair_core::session::{Event, Session};
use wair_core::settings::{HostSettings, MicConfig, MicMode};
use wair_ipc::aap::{VOICE_CONTROL, VOICE_DOWNLINK, VOICE_SILENCE, VoiceLinkState};

use crate::codec::aac_decoder::FfmpegDecoder;
use crate::codec::voice_decoder::{VoiceDecoder, VoiceLink};
use crate::codec::voice_encoder::{OpenLoopback, VoiceEncoder, VoiceSink};
use crate::models::catalog::{self, MicOption};
use crate::virtual_mic::{CaptureCallback, CaptureState, MicOutput};

pub use direct::JitterBuffer;

use direct::Direct;
use packet::{START_MICROPHONE, STATE_CALL_AUDIO, STATE_MIC_ON, STOP_MICROPHONE};
use slot::{Pending, Request, SlotState, Swap, dispose_later};
use worker::{MicThread, Work, WorkQueue};

const PCM_CAPACITY: usize = 2048;
const STALL_AFTER_MS: i64 = 8000;
const RESTART_EVERY_MS: i64 = 5000;
// A START gets the AirPods' mic-on report within MIC_ON_REPORT_MS (seen 90-350 ms) unless they
// ignored it, then audio within FIRST_AUDIO_MS; it is resent otherwise, START_TRIES in all, then
// NO_AUDIO_GIVE_UP_MS more before the mic is a problem.
const MIC_ON_REPORT_MS: i64 = 400;
const FIRST_AUDIO_MS: i64 = 1000;
const START_TRIES: u32 = 5;
const NO_AUDIO_GIVE_UP_MS: i64 = 5000;
// HD voice: the service sets up the voice link itself and reports when no codec works, so 0xF1 is
// not resent while it does; nothing decoded within the 0x58 stream's whole no-audio budget is a
// problem.
const VOICE_NO_AUDIO_MS: i64 = START_TRIES as i64 * FIRST_AUDIO_MS + NO_AUDIO_GIVE_UP_MS;
// Hands-Free mic check interval while the mic streams. The AirPods drop the link when Hands-Free
// starts while their mic streams here, and they report Hands-Free call audio only after that.
const HANDS_FREE_POLL_MS: i64 = 50;
const MIC_NAME_WAIT_MS: i64 = 5000;
// No START for this long after Hands-Free is enabled or starts being used: Windows lets it go and
// takes it again within that time, and a START in between makes the AirPods drop the link.
const HANDS_FREE_HOLD_MS: i64 = 3000;
const MAX_CONSECUTIVE_ERRORS: u32 = 8;
const LEVEL_LOG_INTERVAL_MS: i64 = 60_000;
const TIMING_LOG_INTERVAL_MS: i64 = 1000;
// AirPods Pro 2 speech decodes at -33..-40 dBFS RMS, peaks -20..-26 dBFS; +12 dB puts it near -25
// dBFS RMS with peaks under the limiter knee. Applied after the mode model (loud speech would reach
// it above full scale).
const MAKE_UP_GAIN: f32 = 4.0;
// Audio queued longer than this is dropped, oldest first, so a stall does not add lasting delay.
const MAX_BACKLOG_MS: i64 = 200;
const FRAME_BUDGET: Duration = Duration::from_micros(crate::stage::FRAME as u64 * 1_000_000 / crate::stage::RATE as u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicStatus {
    /// No app captures, or one captures while no AirPods are attached or Hands-Free has their mic.
    NotActive,
    /// An app captures and AirPods are attached; they have not confirmed a START yet.
    Starting,
    /// The AirPods reported their mic on after a START, or audio was decoded; silence stays Live,
    /// as the AirPods send nothing while it is quiet.
    Live,
    /// The virtual mic is unavailable, the decoder failed to load, a START write failed or no
    /// audio came.
    Problem,
    /// The attached pair has no stereo mic stream: its mic works only through Hands-Free.
    Unsupported,
}

/// A stage the pipeline loads: the effective mic mode's model, or the voice enhancement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicSlot {
    Mode,
    Enhancement,
}

/// Load state of the newest request of a [`MicSlot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageLoad {
    Loading,
    /// The stage (or none, for Off) runs, or waits for the next frame boundary to.
    Ready,
    /// Creation failed (or the session detached first); the previous stage keeps running.
    Failed,
}

/// The attached AAP session as the pipeline uses it (implemented for [`Session`]).
pub trait MicSession: Send + Sync + 'static {
    fn address(&self) -> u64;
    /// The name the AirPods reported (AAP), None until they do.
    fn reported_name(&self) -> Option<String>;
    fn model_number(&self) -> Option<String>;
    /// The session's status is Ready.
    fn ready(&self) -> bool;
    /// Call audio is being set up or is up on the link (seen by the service).
    fn call_audio(&self) -> bool;
    /// Writes a raw AAP packet (blocks up to the session's write timeout); false when it failed.
    fn write(&self, packet: &[u8]) -> bool;
    /// Writes an HD voice message (0xF1, 0xF2, 0xF3).
    fn write_voice(&self, kind: u8, payload: &[u8]) -> bool;
    /// The session is closing: a failed write is a detach, not a failure.
    fn closing(&self) -> bool;
}

impl MicSession for Session {
    fn address(&self) -> u64 { Session::address(self) }
    fn reported_name(&self) -> Option<String> { self.state().name.clone() }
    fn model_number(&self) -> Option<String> { self.state().model_number.clone() }
    fn ready(&self) -> bool { self.state().status == SessionStatus::Ready }
    fn call_audio(&self) -> bool { Session::call_audio(self) }
    fn write(&self, packet: &[u8]) -> bool { Session::write(self, packet) }
    fn write_voice(&self, kind: u8, payload: &[u8]) -> bool { Session::write_voice(self, kind, payload) }
    fn closing(&self) -> bool { self.is_closed() }
}

/// What the pipeline needs from the app and tells it. Callbacks marked "under the lock" run under
/// the pipeline's internal lock: they must not block or call back into the pipeline.
pub trait MicHost: Send + Sync + 'static {
    /// The status changed (read [`MicPipeline::fault_code`] for a Problem's cause); under the lock.
    fn status_changed(&self, status: MicStatus);
    /// An app started (true) or stopped capturing, or the mixer started or stopped playing the mic;
    /// under the lock. The app also lifts its process' power throttling and keeps it on the
    /// performance cores while capturing (C# `SetSpeedThrottling(!c)`, `SetPerformanceCoresOnly(c)`):
    /// on efficiency cores the mode model's workers fall behind.
    fn capture_changed(&self, capturing: bool);
    /// Load state of a slot's newest request (pair address, 0 after detach; option id). `code` on
    /// failure: "M4" model file missing, unreadable or damaged, "M0" anything else. Under the lock.
    fn stage_changed(&self, address: u64, slot: MicSlot, id: Option<&str>, load: StageLoad, code: Option<&'static str>);
    /// A running stage failed and was dropped; its slot passes audio through until the next
    /// request (toast "micModeStopped", M3). On the mic thread, under the lock.
    fn stage_stopped(&self, address: u64);
    /// An app records from the pair's Hands-Free mic (`wpn_bt_handsfree_mic_in_use`); enumerates
    /// audio sessions (a few ms). Called under the lock.
    fn hands_free_mic_in_use(&self, address: u64) -> bool;
    /// The HD voice downlink's capture of what Windows plays to the pair:
    /// `voice_encoder::windows_loopback(wair_win::bluetooth::container_id(address))`.
    fn open_loopback(&self, address: u64) -> OpenLoopback;
}

/// A STOP write the caller may wait for ([`MicPipeline::stop_stream`]).
pub struct PendingWrite(Option<mpsc::Receiver<bool>>);

impl PendingWrite {
    /// Waits for the write; true when it succeeded or there was nothing to write.
    pub fn wait(self) -> bool { self.0.is_none_or(|r| r.recv().unwrap_or(false)) }
}

/// Milliseconds on a monotonic clock (`Environment.TickCount64`).
pub(crate) trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

struct TickClock;

impl Clock for TickClock {
    #[cfg(windows)]
    fn now_ms(&self) -> i64 {
        // SAFETY: no arguments.
        unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
    }

    #[cfg(not(windows))]
    fn now_ms(&self) -> i64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_millis() as i64
    }
}

/// The 0x58 stream's decoder ([`FfmpegDecoder`]).
pub(crate) trait AuDecoder: Send {
    /// Appends the AU's samples to `output`; -1 when rejected.
    fn decode(&mut self, au: &[u8], output: &mut [f32]) -> i32;
    fn flush(&mut self);
}

impl AuDecoder for FfmpegDecoder {
    fn decode(&mut self, au: &[u8], output: &mut [f32]) -> i32 { FfmpegDecoder::decode(self, au, output) }
    fn flush(&mut self) { FfmpegDecoder::flush(self) }
}

/// The HD voice uplink's decoder ([`VoiceDecoder`]).
pub(crate) trait Uplink: Send {
    fn link(&self) -> VoiceLink;
    fn push(&mut self, data: &[u8]);
    fn next(&mut self, output: &mut [f32]) -> usize;
    fn take_silence(&mut self) -> Option<Vec<u8>>;
}

impl Uplink for VoiceDecoder {
    fn link(&self) -> VoiceLink { VoiceDecoder::link(self) }
    fn push(&mut self, data: &[u8]) { VoiceDecoder::push(self, data) }
    fn next(&mut self, output: &mut [f32]) -> usize { VoiceDecoder::next(self, output) }
    fn take_silence(&mut self) -> Option<Vec<u8>> { VoiceDecoder::take_silence(self).map(<[u8]>::to_vec) }
}

/// The HD voice downlink ([`VoiceEncoder`]).
pub(crate) trait Downlink: Send {
    fn advance_link(&self, samples: usize);
}

impl Downlink for VoiceEncoder {
    fn advance_link(&self, samples: usize) { VoiceEncoder::advance_link(self, samples) }
}

type StageLookup = fn(MicMode, &MicConfig) -> (Option<&'static MicOption>, Option<&'static MicOption>);
type MakeUplink = fn(VoiceLink) -> Result<Option<Box<dyn Uplink>>, String>;
type MakeDownlink = fn(VoiceLink, Arc<dyn VoiceSink>, OpenLoopback) -> Result<Option<Box<dyn Downlink>>, String>;

/// What the pipeline creates; fakes in tests.
pub(crate) struct Deps {
    clock: Arc<dyn Clock>,
    /// The app folder the stages load from.
    dir: PathBuf,
    stereo_mic: fn() -> Result<Box<dyn AuDecoder>, String>,
    voice: MakeUplink,
    downlink: MakeDownlink,
    stages: StageLookup,
}

impl Deps {
    fn production(dir: PathBuf) -> Self {
        Self {
            clock: Arc::new(TickClock),
            dir,
            stereo_mic: || FfmpegDecoder::stereo_mic().map(|d| Box::new(d) as Box<dyn AuDecoder>),
            voice: |link| VoiceDecoder::create(link).map(|d| d.map(|d| Box::new(d) as Box<dyn Uplink>)),
            downlink: |link, sink, open| VoiceEncoder::start(link, sink, open).map(|e| e.map(|e| Box::new(e) as Box<dyn Downlink>)),
            stages: catalog_stages,
        }
    }
}

/// The config holds only listed ids (checked on load and by the page commands).
fn catalog_stages(mode: MicMode, config: &MicConfig) -> (Option<&'static MicOption>, Option<&'static MicOption>) {
    let model = config.models.get(&mode).and_then(|id| catalog::find_model(mode, id));
    (model, config.enhancement.as_deref().and_then(catalog::find_enhancement))
}

/// HD voice is on and allowed for the pair (`ServiceStatus.HdVoiceAllowed`: a model without the
/// stereo mic).
fn hd_voice_on(model_number: Option<&str>, settings: &HostSettings) -> bool {
    settings.hd_voice && !models::has_stereo_mic(model_number)
}

fn same(a: &Arc<dyn MicSession>, b: &Arc<dyn MicSession>) -> bool { std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)) }

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// Shared state; under the pipeline lock (`_lock`).
struct State {
    session: Option<Arc<dyn MicSession>>,
    /// Name of the attached pair at attach (the Windows name unless the AirPods already reported
    /// theirs).
    pair_name: String,
    /// The attached pair's host settings, as last given.
    settings: HostSettings,
    config: MicConfig,
    /// The attached pair's model has the 0x58 stream; without it (and HD voice) no START and no
    /// virtual mic.
    stereo_mic: bool,
    /// HD voice is on and allowed for the attached pair: the voice link is the source (START/STOP
    /// = 0xF1 1/0), Windows' Hands-Free is off for it, so its call audio and mic states are not
    /// tracked. Mirrored in [`Inner::hd_voice`] for the mic thread.
    hd_voice: bool,
    /// The service reported that no codec worked for the voice link since the last start.
    voice_failed: bool,
    start_sent: bool,
    /// The AirPods reported their mic on after a START, or audio was decoded, in this session.
    started: bool,
    /// The latest START write failed.
    start_failed: bool,
    /// STARTs since the wait for audio began (begin_wait, or a stall re-send).
    start_tries: u32,
    /// No audio after START_TRIES STARTs, until audio comes or a new wait begins.
    no_audio: bool,
    fault_code: Option<&'static str>,
    last_start: i64,
    app_capture: CaptureState,
    /// The mixer plays this mic directly.
    direct_listener: bool,
    /// Low mic latency of the attached pair: the mic streams with nobody listening, so a recording
    /// starts at once.
    keep_on: bool,
    /// The AirPods' latest audio state report has their mic streaming.
    mic_on: bool,
    /// Hands-Free has the AirPods mic during call audio (seen by the service or reported in 0x0E)
    /// or while an app records from the Hands-Free mic. No START then: the AirPods' own mic stream
    /// running into it makes the controller fail.
    hands_free_audio: bool,
    reported_call_audio: bool,
    link_call_audio: bool,
    hands_free_mic: bool,
    /// Bumped when Hands-Free use ends or the session detaches (`HandsFreeEndedAsync`).
    hands_free_ended: u64,
    /// No START before this tick (HANDS_FREE_HOLD_MS); kept across a reattach.
    hold_until: i64,
    /// Windows' Hands-Free is off for the attached pair (disable Hands-Free or HD voice).
    disable_hands_free: bool,
    /// Saved mic mode of the attached pair.
    mode: MicMode,
    /// The stereo mic's decoder, HD voice's decoder could not load (written by the mic thread).
    native_failed: bool,
    voice_native_failed: bool,
    model: SlotState,
    enhancement: SlotState,
    /// The three one-shot timers' due ticks: stall/START, Hands-Free poll, mic name fallback.
    timer_due: Option<i64>,
    poll_due: Option<i64>,
    name_due: Option<i64>,
    shutdown: bool,
}

impl State {
    fn slot(&mut self, slot: MicSlot) -> &mut SlotState {
        match slot {
            MicSlot::Mode => &mut self.model,
            MicSlot::Enhancement => &mut self.enhancement,
        }
    }

    fn address(&self) -> u64 { self.session.as_ref().map_or(0, |s| s.address()) }
}

#[derive(Clone, Copy, Debug)]
enum TimerKind {
    Stall,
    HandsFreePoll,
    MicName,
}

enum WriteKind {
    Start { voice: bool },
    Stop { voice: bool },
    Silence(Vec<u8>),
}

struct WriteJob {
    session: Arc<dyn MicSession>,
    kind: WriteKind,
    done: Option<mpsc::Sender<bool>>,
}

#[derive(Default)]
struct WriteQueue {
    jobs: std::collections::VecDeque<WriteJob>,
    stop: bool,
}

pub(crate) struct Inner {
    me: Weak<Inner>,
    host: Arc<dyn MicHost>,
    output: Arc<dyn MicOutput>,
    deps: Deps,
    state: Mutex<State>,
    /// Wakes the timer thread (with `state`).
    timers: Condvar,
    /// Wakes Hands-Free waiters (with `state`).
    hands_free: Condvar,
    queue: Mutex<WorkQueue>,
    queued: Condvar,
    writes: Mutex<WriteQueue>,
    wrote: Condvar,
    /// Mic-thread state (one session at a time; reset on detach after its read loop ended).
    mic: Mutex<MicThread>,
    pending: [Pending; 2],
    direct: Direct,
    /// Address of the attached session, 0 when none.
    attached: AtomicU64,
    /// An app records the virtual mic or the mixer plays this mic directly; either streams it.
    capturing: AtomicBool,
    hd_voice: AtomicBool,
    flush: AtomicBool,
    status: AtomicU8,
    last_audio: AtomicI64,
    /// Tests drive the threads' work by hand.
    manual: bool,
}

/// The mic pipeline. Create before the connection manager starts.
pub struct MicPipeline {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl MicPipeline {
    /// Starts the mic, timer and writer threads and opens the virtual mic, made by `make_output`
    /// with the callback that receives its capture state, e.g.
    /// `|on_state| Arc::new(VirtualMic::new(connect, on_state))`. Stages load from the app folder;
    /// the mixer's direct source plays through a [`wair_core::jitter::Jitter`].
    pub fn new(
        host: Arc<dyn MicHost>,
        config: MicConfig,
        make_output: impl FnOnce(CaptureCallback) -> Arc<dyn MicOutput>,
    ) -> Self {
        let dir = catalog::app_dir().unwrap_or_else(|e| {
            log::error!(target: "mic", "app folder unknown: {e}");
            PathBuf::from(".")
        });
        Self::with_deps(host, config, Box::new(wair_core::jitter::Jitter::new()), make_output, Deps::production(dir), false)
    }

    pub(crate) fn with_deps(
        host: Arc<dyn MicHost>,
        config: MicConfig,
        jitter: Box<dyn JitterBuffer>,
        make_output: impl FnOnce(CaptureCallback) -> Arc<dyn MicOutput>,
        deps: Deps,
        manual: bool,
    ) -> Self {
        let inner = Arc::new_cyclic(|me: &Weak<Inner>| {
            let weak = me.clone();
            let on_state: CaptureCallback = Box::new(move |state| {
                if let Some(inner) = weak.upgrade() {
                    inner.capture_state(state);
                }
            });
            Inner {
                me: me.clone(),
                host,
                output: make_output(on_state),
                deps,
                state: Mutex::new(State {
                    session: None,
                    pair_name: String::new(),
                    settings: HostSettings::default(),
                    config,
                    stereo_mic: false,
                    hd_voice: false,
                    voice_failed: false,
                    start_sent: false,
                    started: false,
                    start_failed: false,
                    start_tries: 0,
                    no_audio: false,
                    fault_code: None,
                    last_start: 0,
                    app_capture: CaptureState::Idle,
                    direct_listener: false,
                    keep_on: false,
                    mic_on: false,
                    hands_free_audio: false,
                    reported_call_audio: false,
                    link_call_audio: false,
                    hands_free_mic: false,
                    hands_free_ended: 0,
                    hold_until: 0,
                    disable_hands_free: false,
                    mode: MicMode::Standard,
                    native_failed: false,
                    voice_native_failed: false,
                    model: SlotState::new(MicSlot::Mode),
                    enhancement: SlotState::new(MicSlot::Enhancement),
                    timer_due: None,
                    poll_due: None,
                    name_due: None,
                    shutdown: false,
                }),
                timers: Condvar::new(),
                hands_free: Condvar::new(),
                queue: Mutex::new(WorkQueue::default()),
                queued: Condvar::new(),
                writes: Mutex::new(WriteQueue::default()),
                wrote: Condvar::new(),
                mic: Mutex::new(MicThread::new()),
                pending: [Pending::default(), Pending::default()],
                direct: Direct::new(jitter),
                attached: AtomicU64::new(0),
                capturing: AtomicBool::new(false),
                hd_voice: AtomicBool::new(false),
                flush: AtomicBool::new(false),
                status: AtomicU8::new(MicStatus::NotActive as u8),
                last_audio: AtomicI64::new(0),
                manual,
            }
        });
        let mut threads = Vec::new();
        if !manual {
            let spawn = |name: &str, run: fn(&Inner)| {
                let inner = inner.clone();
                thread::Builder::new().name(name.into()).spawn(move || run(&inner)).expect("spawn")
            };
            threads.push(spawn("mic", Inner::run_mic_thread));
            threads.push(spawn("mic timers", Inner::run_timers));
            threads.push(spawn("mic writes", Inner::run_writer));
        }
        inner.output.open();
        Self { inner, threads: Mutex::new(threads) }
    }

    pub fn status(&self) -> MicStatus { self.inner.status() }

    /// Problem cause: "M1" decoder or voice processor failed to load, "M2" START write failed,
    /// "M5" no audio after every START, "M6" the HD voice link failed or brought no audio. Set
    /// before the status change is reported.
    pub fn fault_code(&self) -> Option<&'static str> { self.inner.lock().fault_code }

    pub fn capturing(&self) -> bool { self.inner.capturing.load(Ordering::SeqCst) }

    /// Call audio on the attached pair, or, while capturing, an app recording from its Hands-Free
    /// mic.
    pub fn hands_free_in_use(&self) -> bool {
        let st = self.inner.lock();
        st.hands_free_audio || st.hands_free_mic
    }

    /// Waits until Hands-Free is no longer in use or the session detaches; false when `timeout`
    /// passed first.
    pub fn wait_hands_free_ended(&self, timeout: Duration) -> bool {
        let inner = &self.inner;
        let mut st = inner.lock();
        if !st.hands_free_audio && !st.hands_free_mic {
            return true;
        }
        let epoch = st.hands_free_ended;
        let deadline = std::time::Instant::now() + timeout;
        while st.hands_free_ended == epoch {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            st = inner.hands_free.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    /// Sends 0x58 STOP (HD voice: 0xF1 0) before an intentional detach: AirPods cut off mid-stream
    /// may reconnect on their own.
    pub fn stop_stream(&self) -> PendingWrite {
        let inner = &self.inner;
        let mut st = inner.lock();
        match st.session.clone() {
            Some(session) if st.start_sent => inner.stop_locked(&mut st, &session, "before detach"),
            _ => PendingWrite(None),
        }
    }

    /// A session was attached (`ManagerEvent::Attached`); `pair_name` is the Windows name of the
    /// pair, `settings` its host settings.
    pub fn attached(&self, session: Arc<dyn MicSession>, pair_name: &str, settings: &HostSettings) {
        self.inner.attached(session, pair_name, settings);
    }

    /// The session was detached, after its read loop ended (`ManagerEvent::Detached`). Waits until
    /// the mic thread has processed the queued packets and reset its state, so the next attach
    /// starts clean.
    pub fn detached(&self, address: u64) { self.inner.detached(address); }

    /// An event of the attached session (`ManagerEvent::Session`); ignored for another address.
    pub fn session_event(&self, address: u64, event: &Event) {
        let inner = &self.inner;
        if address == 0 || inner.attached.load(Ordering::SeqCst) != address {
            return;
        }
        match *event {
            Event::Changed(change) => inner.session_changed(change),
            Event::Packet(packet) => inner.packet(packet),
            Event::CallAudio(on) => inner.call_audio_changed(on),
            Event::VoiceLink(link) => inner.voice_link(link),
            Event::VoiceData(data) => inner.voice_data(data),
            Event::Ended(_) => {}
        }
    }

    /// A pair's host settings were saved (`SettingsStore.HostSettingsChanged`).
    pub fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        self.inner.host_settings_changed(address, settings);
    }

    /// The mic config was saved (`SettingsStore.MicConfigChanged`).
    pub fn mic_config_changed(&self, config: &MicConfig) {
        let inner = &self.inner;
        let mut st = inner.lock();
        st.config = config.clone();
        if st.session.is_some() {
            inner.request_stages_locked(&mut st);
        }
    }

    /// The mixer plays this mic directly, not through the virtual mic: the AirPods mic streams
    /// meanwhile.
    pub fn set_direct_listener(&self, on: bool) {
        let inner = &self.inner;
        let mut st = inner.lock();
        if st.direct_listener == on {
            return;
        }
        st.direct_listener = on;
        inner.apply_capture_locked(&mut st, if on { "mixer plays the mic" } else { "mixer stopped playing the mic" });
    }
}

#[cfg(windows)]
impl crate::mixer::MicFeed for MicPipeline {
    fn set_direct_listener(&self, on: bool) { MicPipeline::set_direct_listener(self, on) }
    fn open_direct(&self) { self.inner.direct.open() }
    fn close_direct(&self) { self.inner.direct.close() }
    fn pull(&self, out: &mut [f32]) { self.inner.direct.pull(out) }
}

impl Drop for MicPipeline {
    fn drop(&mut self) {
        let inner = &self.inner;
        inner.lock().shutdown = true;
        inner.timers.notify_all();
        lock(&inner.queue).stop = true;
        inner.queued.notify_all();
        lock(&inner.writes).stop = true;
        inner.wrote.notify_all();
        for t in lock(&self.threads).drain(..) {
            let _ = t.join();
        }
    }
}

/// The HD voice downlink's 0xF2 messages go to the session.
struct SessionSink(Arc<dyn MicSession>);

impl VoiceSink for SessionSink {
    fn write_downlink(&self, data: &[u8]) -> bool { self.0.write_voice(VOICE_DOWNLINK, data) }
    fn closed(&self) -> bool { self.0.closing() }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> { lock(&self.state) }

    fn now(&self) -> i64 { self.deps.clock.now_ms() }

    fn status(&self) -> MicStatus {
        match self.status.load(Ordering::SeqCst) {
            0 => MicStatus::NotActive,
            1 => MicStatus::Starting,
            2 => MicStatus::Live,
            3 => MicStatus::Problem,
            _ => MicStatus::Unsupported,
        }
    }

    fn set_hd_voice(&self, st: &mut State, on: bool) {
        st.hd_voice = on;
        self.hd_voice.store(on, Ordering::SeqCst);
    }

    fn attached(&self, session: Arc<dyn MicSession>, pair_name: &str, settings: &HostSettings) {
        let address = session.address();
        let model = session.model_number();
        let stereo_mic = models::has_stereo_mic(model.as_deref());
        let hd_voice = hd_voice_on(model.as_deref(), settings);
        let has_mic = stereo_mic || hd_voice;
        {
            let mut st = self.lock();
            st.session = Some(session.clone());
            self.attached.store(address, Ordering::SeqCst);
            st.pair_name = pair_name.to_string();
            st.stereo_mic = stereo_mic;
            st.start_sent = false;
            st.started = false;
            st.start_failed = false;
            st.no_audio = false;
            st.voice_failed = false;
            st.mic_on = false;
            self.reset_hands_free_locked(&mut st);
            st.settings = settings.clone();
            self.set_hd_voice(&mut st, hd_voice);
            st.mode = settings.mic_mode;
            st.disable_hands_free = settings.disable_hands_free || hd_voice;
            st.keep_on = settings.low_latency_mic;
            log::info!(
                target: "mic",
                "session {} attached, mode={} (runs {}), capturing={}, keep on={}, stereo mic={stereo_mic}, HD voice={hd_voice}",
                mac::format(address),
                st.mode.name(),
                st.config.effective_mode(st.mode).name(),
                self.capturing.load(Ordering::SeqCst),
                st.keep_on
            );
            self.request_stages_locked(&mut st);
            self.update_status_locked(&mut st, "session attached");
            if self.streaming_locked(&st) && !hd_voice {
                self.set_poll_locked(&mut st, Some(0));
            }
        }
        // The service may have reported call audio before this.
        self.call_audio_changed(session.call_audio());
        // The session's events may come just before the attach: one that made it Ready was missed.
        {
            let mut st = self.lock();
            if self.streaming_locked(&st) && !st.start_sent && !st.hands_free_audio && session.ready() {
                self.try_start_locked(&mut st, &session, "session ready");
            }
        }
        // The AirPods report their own name right after attach; sending the Windows name first
        // would rename the mic twice on every connect (and Windows gives a renamed mic a new
        // endpoint). A pair without a mic needs no name.
        if session.reported_name().is_none() && has_mic {
            let mut st = self.lock();
            st.name_due = Some(self.now() + MIC_NAME_WAIT_MS);
            self.timers.notify_all();
        } else {
            self.set_mic_device(false);
        }
    }

    fn detached(&self, address: u64) {
        {
            let mut st = self.lock();
            if st.session.as_ref().is_some_and(|s| s.address() == address) {
                st.session = None;
                self.attached.store(0, Ordering::SeqCst);
                st.keep_on = false;
                self.reset_hands_free_locked(&mut st);
                self.update_status_locked(&mut st, "session detached");
            }
        }
        log::info!(target: "mic", "session {} detached", mac::format(address));
        let (done, reset) = mpsc::channel();
        self.enqueue(Work::Reset(done));
        if self.manual {
            self.run_queue();
        }
        let _ = reset.recv();
    }

    fn session_changed(&self, change: Change) {
        if change.contains(Change::IDENTITY) {
            // 0x1D may name another model than the product ID did.
            {
                let mut st = self.lock();
                if let Some(attached) = st.session.clone() {
                    let model = attached.model_number();
                    let hd_voice = hd_voice_on(model.as_deref(), &st.settings);
                    let reason = format!("model {} reported", model.as_deref().unwrap_or("none"));
                    if self.set_source_locked(&mut st, models::has_stereo_mic(model.as_deref()), hd_voice, &reason) {
                        self.apply_streaming_locked(&mut st, "model reported");
                        self.update_status_locked(&mut st, "model reported");
                    }
                }
            }
            self.set_mic_device(false);
        }
        if !change.contains(Change::CONNECTION) {
            return;
        }
        let mut st = self.lock();
        if self.streaming_locked(&st)
            && !st.start_sent
            && !st.hands_free_audio
            && let Some(session) = st.session.clone()
            && session.ready()
        {
            self.try_start_locked(&mut st, &session, "session ready");
        }
    }

    /// AAP-reported name, else (allow_pair_name) the Windows name; no mic without the stereo mic
    /// stream or HD voice, "HD" in its name for a model without the stereo mic. The lock is never
    /// held while calling into the virtual mic.
    fn set_mic_device(&self, allow_pair_name: bool) {
        let (session, pair_name, has_mic, stereo_mic) = {
            let st = self.lock();
            (st.session.clone(), st.pair_name.clone(), st.stereo_mic || st.hd_voice, st.stereo_mic)
        };
        let Some(session) = session else { return };
        if !has_mic {
            self.cancel_name_fallback();
            self.output.clear_device();
        } else if let Some(name) = session.reported_name() {
            self.cancel_name_fallback();
            self.output.set_device(session.address(), &name, true, !stereo_mic);
        } else if allow_pair_name {
            self.output.set_device(session.address(), &pair_name, false, !stereo_mic);
        }
    }

    fn cancel_name_fallback(&self) { self.lock().name_due = None; }

    fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        let source_changed;
        {
            let mut st = self.lock();
            let Some(session) = st.session.clone() else { return };
            if session.address() != address {
                return;
            }
            st.settings = settings.clone();
            if st.mode != settings.mic_mode {
                st.mode = settings.mic_mode;
                log::info!(target: "mic", "mode -> {}", settings.mic_mode.name());
                self.request_stages_locked(&mut st);
            }
            let hd_voice = hd_voice_on(session.model_number().as_deref(), settings);
            let source = if hd_voice { "HD voice on" } else { "HD voice off" };
            let stereo_mic = st.stereo_mic;
            source_changed = self.set_source_locked(&mut st, stereo_mic, hd_voice, source);
            let disable_hands_free = settings.disable_hands_free || hd_voice;
            if st.disable_hands_free && !disable_hands_free {
                self.hold_locked(&mut st, "Hands-Free enabled");
            } else if source_changed && hd_voice {
                // Windows is letting Hands-Free go meanwhile; the voice link starts once it has.
                self.hold_locked(&mut st, "HD voice on");
            }
            st.disable_hands_free = disable_hands_free;
            if disable_hands_free && st.reported_call_audio {
                st.reported_call_audio = false;
                let (audio, mic) = (st.link_call_audio, st.hands_free_mic);
                self.set_hands_free_locked(&mut st, audio, mic, "Hands-Free disabled");
            }
            if st.keep_on != settings.low_latency_mic {
                st.keep_on = settings.low_latency_mic;
                let reason = if st.keep_on { "low mic latency on" } else { "low mic latency off" };
                self.apply_streaming_locked(&mut st, reason);
            } else if source_changed {
                self.apply_streaming_locked(&mut st, source);
            }
            if source_changed {
                self.update_status_locked(&mut st, source);
            }
        }
        if source_changed {
            self.set_mic_device(true);
        }
    }

    /// The attached pair's mic source (0x58 stream, HD voice or none) may change when its model is
    /// reported or HD voice is switched: a running old source is stopped, the caller starts the new
    /// one. False when nothing changed.
    fn set_source_locked(&self, st: &mut State, stereo_mic: bool, hd_voice: bool, reason: &str) -> bool {
        if stereo_mic == st.stereo_mic && hd_voice == st.hd_voice {
            return false;
        }
        let active_changed = hd_voice != st.hd_voice || !hd_voice;
        if active_changed
            && st.start_sent
            && let Some(session) = st.session.clone()
        {
            self.stop_locked(st, &session, reason);
        }
        st.stereo_mic = stereo_mic;
        self.set_hd_voice(st, hd_voice);
        log::info!(target: "mic", "stereo mic={stereo_mic}, HD voice={hd_voice} ({reason})");
        self.flush.store(true, Ordering::SeqCst);
        if hd_voice {
            self.reset_hands_free_locked(st);
            st.poll_due = None;
        }
        true
    }

    /// Virtual mic thread, under its lock: this lock is never held while calling into it.
    fn capture_state(&self, state: CaptureState) {
        let mut st = self.lock();
        st.app_capture = state;
        self.apply_capture_locked(&mut st, &format!("capture state {state:?}"));
    }

    fn apply_capture_locked(&self, st: &mut State, reason: &str) {
        let capturing = st.app_capture == CaptureState::Capturing || st.direct_listener;
        let session = st.session.as_ref().map_or_else(
            || "none".to_string(),
            |s| format!("{} {}", mac::format(s.address()), if s.ready() { "Ready" } else { "not ready" }),
        );
        log::info!(target: "mic", "{reason}: capturing={capturing}, session={session}, startSent={}", st.start_sent);
        if capturing != self.capturing.load(Ordering::SeqCst) {
            self.capturing.store(capturing, Ordering::SeqCst);
            self.host.capture_changed(capturing);
        } else if capturing {
            // Already streaming for the other listener.
            return;
        }
        if !capturing {
            self.apply_streaming_locked(st, "capture stopped");
            self.update_status_locked(st, reason);
            return;
        }
        self.flush.store(true, Ordering::SeqCst);
        if st.start_sent {
            // Streaming already (low mic latency): the timer checks at once that audio still comes.
            st.start_tries = 0;
            st.no_audio = false;
            self.arm_locked(st, 0);
            self.update_status_locked(st, "capture started");
        } else {
            self.begin_wait_locked(st, self.now(), "capture started");
        }
        self.apply_streaming_locked(st, "capture started");
    }

    fn streaming_locked(&self, st: &State) -> bool {
        (st.stereo_mic || st.hd_voice) && (self.capturing.load(Ordering::SeqCst) || st.keep_on)
    }

    /// The AirPods mic streams while someone listens or, with low mic latency, all the time (only
    /// with the stereo mic or HD voice).
    fn apply_streaming_locked(&self, st: &mut State, reason: &str) {
        if !self.streaming_locked(st) {
            st.timer_due = None;
            st.poll_due = None;
            st.hands_free_mic = false;
            if !st.hands_free_audio {
                self.complete_hands_free_ended_locked(st);
            }
            if st.start_sent
                && let Some(attached) = st.session.clone()
            {
                self.stop_locked(st, &attached, reason);
            }
            return;
        }
        let Some(session) = st.session.clone() else { return };
        if !st.hd_voice {
            self.set_poll_locked(st, Some(0));
        }
        if !st.start_sent && !st.hands_free_audio && session.ready() {
            self.try_start_locked(st, &session, reason);
        }
    }

    /// Sends a START held back by a Hands-Free hold and re-sends START on a stall. Silence never
    /// changes the status: the AirPods send nothing while it is quiet.
    fn on_timer(&self) {
        let mut st = self.lock();
        let Some(session) = st.session.clone() else { return };
        if !self.streaming_locked(&st) || st.hands_free_audio || st.hands_free_mic || !session.ready() {
            // Capture start, session ready and the end of Hands-Free use restart the wait.
            return;
        }
        let now = self.now();
        if !st.start_sent {
            self.try_start_locked(&mut st, &session, "Hands-Free hold ended");
            return;
        }
        if st.hd_voice {
            self.check_voice_locked(&mut st, &session, now);
            return;
        }
        let last_audio = self.last_audio.load(Ordering::SeqCst);
        let silent = now - last_audio;
        let mut since_start = now - st.last_start;
        if last_audio > st.last_start {
            // Audio flowed since the last START: re-send only when it stalled.
            if silent >= STALL_AFTER_MS && since_start >= RESTART_EVERY_MS {
                st.start_tries = 0;
                self.send_start_locked(&mut st, &session, now, &format!("stalled {silent} ms"));
                self.arm_locked(&mut st, FIRST_AUDIO_MS);
                return;
            }
            self.arm_locked(&mut st, (STALL_AFTER_MS - silent).max(RESTART_EVERY_MS - since_start));
            return;
        }
        // The AirPods sometimes ignore a START (no mic-on report), so it is resent, START_TRIES in
        // all, to avoid seconds of initial silence. Nothing NO_AUDIO_GIVE_UP_MS later is a mic
        // problem until audio comes or capture restarts.
        if st.start_tries < START_TRIES {
            let wait = start_wait_ms(&st);
            if since_start >= wait {
                let reason = format!("no audio {since_start} ms after START{}", if st.mic_on { "" } else { ", mic not reported on" });
                self.send_start_locked(&mut st, &session, now, &reason);
                since_start = 0;
            }
            self.arm_locked(&mut st, wait - since_start);
            return;
        }
        if since_start < NO_AUDIO_GIVE_UP_MS {
            self.arm_locked(&mut st, NO_AUDIO_GIVE_UP_MS - since_start);
            return;
        }
        log::warn!(target: "mic", "no audio from the AirPods after {START_TRIES} STARTs, giving up until audio comes or capture starts again");
        st.no_audio = true;
        self.update_status_locked(&mut st, "no audio from the AirPods");
    }

    /// HD voice: restarts the voice link when its audio stalled; nothing within VOICE_NO_AUDIO_MS
    /// of a start is a problem.
    fn check_voice_locked(&self, st: &mut State, session: &Arc<dyn MicSession>, now: i64) {
        let last_audio = self.last_audio.load(Ordering::SeqCst);
        let silent = now - last_audio;
        let since_start = now - st.last_start;
        if last_audio > st.last_start {
            // The voice link carries packets even in silence, so a gap is a stall.
            if silent >= STALL_AFTER_MS && since_start >= RESTART_EVERY_MS {
                log::info!(target: "mic", "voice link stop sent to {} (stalled {silent} ms)", mac::format(session.address()));
                self.queue_write(session, WriteKind::Stop { voice: true }, None);
                self.send_start_locked(st, session, now, &format!("stalled {silent} ms"));
                self.arm_locked(st, VOICE_NO_AUDIO_MS);
                return;
            }
            self.arm_locked(st, (STALL_AFTER_MS - silent).max(RESTART_EVERY_MS - since_start));
            return;
        }
        if since_start < VOICE_NO_AUDIO_MS {
            self.arm_locked(st, VOICE_NO_AUDIO_MS - since_start);
            return;
        }
        log::warn!(target: "mic", "no HD voice audio {since_start} ms after the voice link start, giving up until audio comes or capture starts again");
        st.no_audio = true;
        self.update_status_locked(st, "no HD voice audio");
    }

    /// Read loop: handles the audio state report and queues audio packets for the mic thread.
    fn packet(&self, packet: &[u8]) {
        if let Some(bits) = packet::audio_state(packet) {
            let mut st = self.lock();
            // Bit 0x01 can be set without a call (seen on AirPods Pro 3 with a bud taken out), so
            // it counts only while Hands-Free is on.
            let call_audio = bits & STATE_CALL_AUDIO != 0 && !st.disable_hands_free;
            st.mic_on = bits & STATE_MIC_ON != 0;
            if st.mic_on && st.start_sent && !st.started && !st.hd_voice {
                st.started = true;
                self.update_status_locked(&mut st, "mic on reported");
            }
            if call_audio != st.reported_call_audio && st.session.is_some() && !st.hd_voice {
                st.reported_call_audio = call_audio;
                log::info!(target: "mic", "Hands-Free call audio {} (AirPods report)", if call_audio { "started" } else { "ended" });
                let (audio, mic) = (st.reported_call_audio || st.link_call_audio, st.hands_free_mic);
                self.set_hands_free_locked(&mut st, audio, mic, "Hands-Free call audio");
            }
            return;
        }
        if !packet::is_stereo_mic(packet) {
            return;
        }
        let now = self.now();
        if !self.capturing.load(Ordering::SeqCst) {
            // Low mic latency with nobody listening: not decoded, only seen arriving (for the stall
            // check).
            self.last_audio.store(now, Ordering::SeqCst);
            return;
        }
        self.enqueue_data(packet, now, false);
    }

    /// Read loop. The link's report goes through the queue too, so the mic thread switches
    /// decoders between the right packets. A failure is a problem (M6) until the next start.
    fn voice_link(&self, link: wair_ipc::aap::VoiceLink) {
        {
            let mut st = self.lock();
            if link.state == VoiceLinkState::Failed && st.hd_voice && st.start_sent && !st.voice_failed {
                log::warn!(target: "mic", "voice link failed: no codec worked");
                st.voice_failed = true;
                self.update_status_locked(&mut st, "voice link failed");
            }
        }
        self.enqueue(Work::VoiceLink { link, tick: self.now() });
    }

    /// Read loop: decoded even with nobody listening (low mic latency), for the link's sequence and
    /// downlink silence.
    fn voice_data(&self, data: &[u8]) {
        if !data.is_empty() {
            self.enqueue_data(data, self.now(), true);
        }
    }

    fn enqueue_data(&self, data: &[u8], tick: i64, voice: bool) {
        let mut q = lock(&self.queue);
        let mut copy = q.pool.pop().unwrap_or_default();
        copy.clear();
        copy.extend_from_slice(data);
        let work = if voice { Work::Voice { data: copy, tick } } else { Work::StereoMic { data: copy, tick } };
        q.push(work, MAX_BACKLOG_MS);
        drop(q);
        self.queued.notify_one();
    }

    fn enqueue(&self, work: Work) {
        lock(&self.queue).push(work, MAX_BACKLOG_MS);
        self.queued.notify_one();
    }

    /// Mic thread: audio came through (voice: from the HD voice link); a pending start, fault or
    /// give-up ends. Audio of the source not in use, still on its way after a switch, neither
    /// counts as flowing nor makes the mic Live.
    fn on_decoded(&self, now: i64, voice: bool) {
        if voice != self.hd_voice.load(Ordering::SeqCst) {
            return;
        }
        self.last_audio.store(now, Ordering::SeqCst);
        if self.status() == MicStatus::Live {
            return;
        }
        let mut st = self.lock();
        // Only with a START out: packets still on their way after a STOP never make the mic Live.
        if self.capturing.load(Ordering::SeqCst)
            && st.start_sent
            && (!st.started || st.start_failed || st.no_audio || st.voice_failed)
        {
            if st.no_audio {
                // The give-up stopped the timer: watch for stalls again.
                self.arm_locked(&mut st, STALL_AFTER_MS);
            }
            st.started = true;
            st.start_failed = false;
            st.no_audio = false;
            st.voice_failed = false;
            self.update_status_locked(&mut st, "decoded audio");
        }
    }

    /// The downlink's silent unit (one framed unit), which the service sends whenever it has no
    /// downlink data queued.
    fn send_downlink(&self, silence: Vec<u8>) {
        let session = self.lock().session.clone();
        if let Some(session) = session {
            self.queue_write(&session, WriteKind::Silence(silence), None);
        }
    }

    /// The service saw call audio being set up (or up) on the attached pair's link, or end there.
    fn call_audio_changed(&self, on: bool) {
        let mut st = self.lock();
        if on == st.link_call_audio || st.session.is_none() || st.hd_voice {
            return;
        }
        st.link_call_audio = on;
        log::info!(target: "mic", "Hands-Free call audio {} (call audio link)", if on { "starting" } else { "ended" });
        let (audio, mic) = (st.reported_call_audio || st.link_call_audio, st.hands_free_mic);
        self.set_hands_free_locked(&mut st, audio, mic, "Hands-Free call audio link");
    }

    /// Timer thread, re-armed while the mic streams (one check at a time). The native check
    /// enumerates audio sessions, so it runs outside the lock; a result for a pair that detached
    /// meanwhile is dropped.
    fn on_hands_free_poll(&self) {
        let (address, disabled) = {
            let st = self.lock();
            let Some(session) = st.session.as_ref() else { return };
            if !self.streaming_locked(&st) || st.hd_voice {
                return;
            }
            (session.address(), st.settings.disable_hands_free)
        };
        let in_use = !disabled && self.host.hands_free_mic_in_use(address);
        let mut st = self.lock();
        if !self.streaming_locked(&st) || st.hd_voice || st.session.as_ref().map(|s| s.address()) != Some(address) {
            return;
        }
        if in_use != st.hands_free_mic {
            log::info!(target: "mic", "Hands-Free mic {} by an app", if in_use { "opened" } else { "closed" });
            let audio = st.hands_free_audio;
            self.set_hands_free_locked(&mut st, audio, in_use, "Hands-Free mic");
        }
        self.set_poll_locked(&mut st, Some(HANDS_FREE_POLL_MS));
    }

    /// Before every START: the poll may not have run yet (both mics opened together, or a capture
    /// restart cleared it), and Windows retries call audio at once while an app still records from
    /// the Hands-Free mic. False while Hands-Free is disabled for the pair.
    fn check_hands_free_mic_locked(&self, st: &mut State, session: &Arc<dyn MicSession>) {
        st.hands_free_mic = !st.settings.disable_hands_free && self.host.hands_free_mic_in_use(session.address());
        if st.hands_free_mic {
            log::info!(target: "mic", "Hands-Free mic in use by an app, no START");
            self.update_status_locked(st, "Hands-Free mic");
        }
    }

    /// Hands-Free takes the AirPods mic: the stream stops while it is in use and restarts when it
    /// ends.
    fn set_hands_free_locked(&self, st: &mut State, audio: bool, mic: bool, reason: &str) {
        let was_in_use = st.hands_free_audio || st.hands_free_mic;
        st.hands_free_audio = audio;
        st.hands_free_mic = mic;
        let in_use = audio || mic;
        let Some(session) = st.session.clone() else { return };
        if in_use == was_in_use {
            return;
        }
        if in_use {
            self.hold_locked(st, reason);
            self.update_status_locked(st, reason);
            return;
        }
        self.complete_hands_free_ended_locked(st);
        if self.streaming_locked(st) && !st.start_sent && session.ready() {
            self.try_start_locked(st, &session, &format!("{reason} ended"));
        }
    }

    /// Hands-Free is taking the mic: STOP now and no START for HANDS_FREE_HOLD_MS.
    fn hold_locked(&self, st: &mut State, reason: &str) {
        st.hold_until = self.now() + HANDS_FREE_HOLD_MS;
        log::info!(target: "mic", "no START for {HANDS_FREE_HOLD_MS} ms ({reason})");
        if st.start_sent
            && let Some(session) = st.session.clone()
        {
            self.stop_locked(st, &session, reason);
            if self.streaming_locked(st) && !st.hands_free_audio && !st.hands_free_mic {
                // Not in use, only enabled: the stream comes back when the hold ends (STOP stopped
                // the timer).
                self.try_start_locked(st, &session, &format!("{reason}, hold ended"));
            }
        }
    }

    /// Sends START, or within a Hands-Free hold arms the timer to send it when the hold ends.
    fn try_start_locked(&self, st: &mut State, session: &Arc<dyn MicSession>, reason: &str) {
        let now = self.now();
        if now < st.hold_until {
            self.update_status_locked(st, reason);
            let wait = st.hold_until - now;
            self.arm_locked(st, wait);
            return;
        }
        if !st.hd_voice {
            self.check_hands_free_mic_locked(st, session);
            if st.hands_free_mic {
                return;
            }
        }
        self.begin_wait_locked(st, now, reason);
        self.send_start_locked(st, session, now, reason);
    }

    fn reset_hands_free_locked(&self, st: &mut State) {
        st.hands_free_audio = false;
        st.reported_call_audio = false;
        st.link_call_audio = false;
        st.hands_free_mic = false;
        self.complete_hands_free_ended_locked(st);
    }

    fn complete_hands_free_ended_locked(&self, st: &mut State) {
        st.hands_free_ended += 1;
        self.hands_free.notify_all();
    }

    fn request_stages_locked(&self, st: &mut State) {
        let mode = st.config.effective_mode(st.mode);
        let (model, enhancement) = (self.deps.stages)(mode, &st.config);
        self.request_locked(st, MicSlot::Mode, model);
        self.request_locked(st, MicSlot::Enhancement, enhancement);
    }

    fn pending(&self, slot: MicSlot) -> &Pending { &self.pending[slot as usize] }

    /// Starts creating the slot's stage unless already requested.
    fn request_locked(&self, st: &mut State, slot: MicSlot, option: Option<&'static MicOption>) {
        match st.slot(slot).request(option) {
            Request::None => {}
            Request::Publish(swap) => {
                let id = swap.option.map(|o| o.id);
                st.slot(slot).published = id;
                dispose_later(self.pending(slot).publish(swap));
                self.report_locked(st, slot, id, StageLoad::Ready, None);
            }
            Request::Create(option, generation) => {
                self.report_locked(st, slot, Some(option.id), StageLoad::Loading, None);
                let Some(inner) = self.me.upgrade() else { return };
                let spawned = thread::Builder::new()
                    .name("mic stage load".into())
                    .spawn(move || inner.create_stage(slot, option, generation));
                if let Err(e) = spawned {
                    log::error!(target: "mic", "stage load thread not started: {e}");
                    if st.slot(slot).create_failed(generation) {
                        self.report_locked(st, slot, Some(option.id), StageLoad::Failed, Some("M0"));
                    }
                }
            }
        }
    }

    /// Its own thread: creates the stage and publishes it for the mic thread, unless a newer request
    /// came meanwhile.
    fn create_stage(&self, slot: MicSlot, option: &'static MicOption, generation: u64) {
        let start = std::time::Instant::now();
        let kind = slot::kind(slot);
        match slot::create(option, &self.deps.dir) {
            Err(e) => {
                let mut st = self.lock();
                log::error!(target: "mic", "{kind} {} could not be created, keeping {}: {e}", option.id, slot::or_off(st.slot(slot).published));
                if st.slot(slot).create_failed(generation) {
                    self.report_locked(&mut st, slot, Some(option.id), StageLoad::Failed, Some(slot::failure_code(&e)));
                }
            }
            Ok(stage) => {
                log::info!(target: "mic", "{kind} {} created in {} ms", option.id, start.elapsed().as_millis());
                let unused = {
                    let mut st = self.lock();
                    if st.slot(slot).generation == generation {
                        st.slot(slot).published = Some(option.id);
                        let unused = self.pending(slot).publish(Swap { option: Some(option), stage: Some(stage) });
                        self.report_locked(&mut st, slot, Some(option.id), StageLoad::Ready, None);
                        unused
                    } else {
                        Some(stage)
                    }
                };
                drop(unused);
            }
        }
    }

    fn report_locked(&self, st: &mut State, slot: MicSlot, id: Option<&str>, load: StageLoad, code: Option<&'static str>) {
        self.host.stage_changed(st.address(), slot, id, load, code);
    }

    fn begin_wait_locked(&self, st: &mut State, now: i64, reason: &str) {
        st.start_tries = 0;
        st.no_audio = false;
        self.last_audio.store(now, Ordering::SeqCst);
        let wait = start_wait_ms(st);
        self.arm_locked(st, wait);
        self.update_status_locked(st, reason);
    }

    fn send_start_locked(&self, st: &mut State, session: &Arc<dyn MicSession>, now: i64, reason: &str) {
        log::info!(
            target: "mic",
            "{} sent to {} ({reason})",
            if st.hd_voice { "voice link start" } else { "START" },
            mac::format(session.address())
        );
        st.start_tries += 1;
        st.start_sent = true;
        st.last_start = now;
        st.voice_failed = false;
        self.queue_write(session, WriteKind::Start { voice: st.hd_voice }, None);
    }

    /// A write skipped or cancelled because the session is closing is a detach, not a failure. A
    /// real failure is Problem (M2) until a later START write succeeds or audio is decoded; the
    /// stall re-send retries.
    fn start_written(&self, session: &Arc<dyn MicSession>, ok: bool) {
        let mut st = self.lock();
        if !st.start_sent || !st.session.as_ref().is_some_and(|s| same(s, session)) || (!ok && session.closing()) {
            return;
        }
        st.start_failed = !ok;
        self.update_status_locked(&mut st, if ok { "START written" } else { "START write failed" });
    }

    /// No status change: a detach after a disconnect makes it NotActive; a later capture start
    /// sends START again. Stops the stall timer so no START re-send follows the STOP.
    fn stop_locked(&self, st: &mut State, session: &Arc<dyn MicSession>, reason: &str) -> PendingWrite {
        st.start_sent = false;
        st.started = false;
        st.start_failed = false;
        st.no_audio = false;
        st.voice_failed = false;
        st.timer_due = None;
        log::info!(
            target: "mic",
            "{} sent to {} ({reason})",
            if st.hd_voice { "voice link stop" } else { "STOP" },
            mac::format(session.address())
        );
        let (done, written) = mpsc::channel();
        self.queue_write(session, WriteKind::Stop { voice: st.hd_voice }, Some(done));
        PendingWrite(Some(written))
    }

    fn update_status_locked(&self, st: &mut State, reason: &str) {
        if st.session.is_some() && !st.stereo_mic && !st.hd_voice {
            st.fault_code = None;
            self.set_status_locked(MicStatus::Unsupported, reason);
            return;
        }
        if !self.capturing.load(Ordering::SeqCst) {
            st.fault_code = None;
            let status = if st.app_capture == CaptureState::Unavailable { MicStatus::Problem } else { MicStatus::NotActive };
            self.set_status_locked(status, reason);
            return;
        }
        let off = st.session.is_none() || st.hands_free_audio || st.hands_free_mic;
        let fault = if off {
            None
        } else if st.native_failed || (st.hd_voice && st.voice_native_failed) {
            Some("M1")
        } else if st.start_failed {
            Some("M2")
        } else if st.hd_voice && (st.voice_failed || st.no_audio) {
            Some("M6")
        } else if st.no_audio {
            Some("M5")
        } else {
            None
        };
        st.fault_code = fault;
        let status = if off {
            MicStatus::NotActive
        } else if fault.is_some() {
            MicStatus::Problem
        } else if st.started {
            MicStatus::Live
        } else {
            MicStatus::Starting
        };
        self.set_status_locked(status, reason);
    }

    fn set_status_locked(&self, status: MicStatus, reason: &str) {
        let old = self.status();
        if old == status {
            return;
        }
        log::info!(target: "mic", "status {old:?} -> {status:?} ({reason})");
        self.status.store(status as u8, Ordering::SeqCst);
        self.host.status_changed(status);
    }

    fn arm_locked(&self, st: &mut State, due_ms: i64) {
        st.timer_due = Some(self.now() + due_ms.max(1));
        self.timers.notify_all();
    }

    fn set_poll_locked(&self, st: &mut State, due_ms: Option<i64>) {
        st.poll_due = due_ms.map(|d| self.now() + d);
        self.timers.notify_all();
    }

    fn queue_write(&self, session: &Arc<dyn MicSession>, kind: WriteKind, done: Option<mpsc::Sender<bool>>) {
        lock(&self.writes).jobs.push_back(WriteJob { session: session.clone(), kind, done });
        self.wrote.notify_one();
    }

    /// The writer thread: START/STOP and silence writes, in order, off the caller's lock.
    fn run_writer(&self) {
        loop {
            let job = {
                let mut w = lock(&self.writes);
                loop {
                    if let Some(job) = w.jobs.pop_front() {
                        break job;
                    }
                    if w.stop {
                        return;
                    }
                    w = self.wrote.wait(w).unwrap_or_else(|e| e.into_inner());
                }
            };
            self.write(job);
        }
    }

    #[cfg(test)]
    fn run_writes(&self) {
        loop {
            let Some(job) = lock(&self.writes).jobs.pop_front() else { return };
            self.write(job);
        }
    }

    fn write(&self, job: WriteJob) {
        let s = &job.session;
        match job.kind {
            WriteKind::Start { voice } => {
                let ok = if voice { s.write_voice(VOICE_CONTROL, &[1]) } else { s.write(&START_MICROPHONE) };
                if !ok {
                    log::warn!(target: "mic", "START write failed");
                }
                self.start_written(s, ok);
            }
            WriteKind::Stop { voice } => {
                let ok = if voice { s.write_voice(VOICE_CONTROL, &[0]) } else { s.write(&STOP_MICROPHONE) };
                if !ok {
                    log::warn!(target: "mic", "STOP write failed");
                }
                if let Some(done) = job.done {
                    let _ = done.send(ok);
                }
            }
            WriteKind::Silence(data) => {
                if !s.write_voice(VOICE_SILENCE, &data) {
                    log::warn!(target: "mic", "downlink silence write failed");
                }
            }
        }
    }

    /// The timer thread: the stall/START timer, the Hands-Free poll and the mic name fallback.
    fn run_timers(&self) {
        let mut st = self.lock();
        loop {
            if st.shutdown {
                return;
            }
            let now = self.now();
            if let Some(kind) = take_due(&mut st, now) {
                drop(st);
                self.fire(kind);
                st = self.lock();
                continue;
            }
            let next = [st.timer_due, st.poll_due, st.name_due].into_iter().flatten().min();
            st = match next {
                Some(at) => {
                    let wait = Duration::from_millis((at - now).max(1) as u64);
                    self.timers.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0
                }
                None => self.timers.wait(st).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    #[cfg(test)]
    fn fire_timers(&self) {
        loop {
            let now = self.now();
            let Some(kind) = take_due(&mut self.lock(), now) else { return };
            self.fire(kind);
        }
    }

    fn fire(&self, kind: TimerKind) {
        match kind {
            TimerKind::Stall => self.on_timer(),
            TimerKind::HandsFreePoll => self.on_hands_free_poll(),
            // Falls back to the Windows name when the AirPods have not reported their own name
            // soon after attach.
            TimerKind::MicName => self.set_mic_device(true),
        }
    }
}

/// How long a START may go without audio before it is resent.
fn start_wait_ms(st: &State) -> i64 { if st.mic_on { FIRST_AUDIO_MS } else { MIC_ON_REPORT_MS } }

fn take_due(st: &mut State, now: i64) -> Option<TimerKind> {
    for (due, kind) in [
        (&mut st.timer_due, TimerKind::Stall),
        (&mut st.poll_due, TimerKind::HandsFreePoll),
        (&mut st.name_due, TimerKind::MicName),
    ] {
        if due.is_some_and(|d| d <= now) {
            *due = None;
            return Some(kind);
        }
    }
    None
}
