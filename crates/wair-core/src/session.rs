//! One open AAP channel to a pair through the service (`AapSession.cs`): the read loop, the attach
//! sequence, and every command that writes a setting.
//!
//! The pipe is a [`Transport`] and the settings file a [`Persist`], so the whole session runs
//! against a fake pair in tests. Work runs on plain threads: the read loop, the attach sequence,
//! the initial-report timer, the listening-mode watcher, the heart-rate start and the saver.
//! The listener is called on those threads, never while the state is locked; it must not block or
//! call commands of the session.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wair_ipc::aap::{FromService, VoiceLink};

use crate::aap::{self, setting};
use crate::device::{Change, DeviceState, HeartRateStatus, ListeningMode, SessionStatus};
use crate::models;
use crate::settings::{Capabilities, MicSide, PodSettings, ProximityKeys, StemModes};

/// The pipe to the service, one message per call.
pub trait Transport: Send + Sync + 'static {
    /// The next whole message. An error once the pipe ends or after [`Transport::cancel`].
    fn read(&self) -> io::Result<Vec<u8>>;
    fn write(&self, message: &[u8], timeout: Duration) -> io::Result<()>;
    /// Ends a waiting read or write, from any thread; later calls fail.
    fn cancel(&self);
}

/// What the session reads from and saves to the settings, per pair.
pub trait Persist: Send + Sync + 'static {
    fn capabilities(&self, address: u64) -> Capabilities;
    fn pod_settings(&self, address: u64) -> PodSettings;
    fn model_number(&self, address: u64) -> Option<String>;
    /// Missing means on.
    fn ear_detection(&self, address: u64) -> bool;
    fn mic_side(&self, address: u64) -> MicSide;
    /// Missing means off.
    fn allow_off(&self, address: u64) -> bool;
    fn stem_modes(&self, address: u64) -> StemModes;
    /// The heart-rate switch; missing means off.
    fn heart_rate(&self, address: u64) -> bool;
    fn set_heart_rate(&self, address: u64, on: bool) -> io::Result<()>;
    fn set_ear_detection(&self, address: u64, on: bool) -> io::Result<()>;
    fn set_mic_side(&self, address: u64, side: MicSide) -> io::Result<()>;
    fn set_allow_off(&self, address: u64, on: bool) -> io::Result<()>;
    fn set_stem_modes(&self, address: u64, modes: StemModes) -> io::Result<()>;
    fn set_pod_settings(&self, address: u64, settings: PodSettings) -> io::Result<()>;
    fn set_capabilities(&self, address: u64, capabilities: Capabilities) -> io::Result<()>;
    /// Whether the keys were new or changed.
    fn set_keys(&self, address: u64, keys: ProximityKeys) -> io::Result<bool>;
}

/// What the session tells its owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// At most one per inbound packet or command; never empty.
    Changed(Change),
    /// Every inbound AAP packet (including 0x58 mic audio), before it is parsed.
    Packet(&'a [u8]),
    /// Hands-Free call audio is being set up or is up on this link (`true`), or ended.
    CallAudio(bool),
    VoiceLink(VoiceLink),
    /// HD voice uplink data as it came over the air.
    VoiceData(&'a [u8]),
    /// The read loop ended; the last event. The owner then calls [`Session::close`].
    Ended(SessionEnd),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// Closed by the app.
    Closed,
    /// The service ended the channel with 1167: the ACL link is gone.
    LinkLost,
    /// Any other end: closed by the AirPods, another error, a read error.
    Failed,
    /// Closed by the session itself: no handshake reply, attach writes failed, or no 0x09 report in time.
    NoInitialReport,
}

/// A command the pair cannot take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    Unsupported(&'static str),
    Invalid(&'static str),
}

/// Every wait of the session is multiplied by `scale` (1 in the app; small in tests).
#[derive(Clone, Copy, Debug)]
pub struct Timings {
    pub scale: f64,
}

impl Default for Timings {
    fn default() -> Self { Self { scale: 1.0 } }
}

impl Timings {
    pub(crate) fn ms(&self, ms: u64) -> Duration { Duration::from_secs_f64(ms as f64 * self.scale / 1000.0) }
}

const WRITE_TIMEOUT_MS: u64 = 5000;
const HANDSHAKE_TIMEOUT_MS: u64 = 10_000;
const KEYS_TIMEOUT_MS: u64 = 3000;
/// The 0x09 settings report has no end marker and may come right after the handshake or over
/// 30 s later. It counts as done 1 s after the first 0x09; without one in 60 s the session closes
/// itself and is reopened.
const INITIAL_REPORT_WINDOW_MS: u64 = 1000;
const INITIAL_REPORT_TIMEOUT_MS: u64 = 60_000;
const HEART_RATE_FIRST_READING_MS: u64 = 12_000;
const HEART_RATE_ATTEMPTS: usize = 3;
/// Readings come every second; this long without one means the stream ended (issue #53: the pair
/// ends it when both buds leave the ears) and is requested again.
const HEART_RATE_STALE_MS: u64 = 6_000;
/// Between restarts that got no reading: doubles up to the maximum, and an ear change cuts it short.
const HEART_RATE_BACKOFF_MS: u64 = 15_000;
const HEART_RATE_BACKOFF_MAX_MS: u64 = 120_000;
const HEART_RATE_PERIOD_US: u32 = 1_000_000;
const HEARING_GAP_MS: u64 = 300;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

/// The session was closed while waiting.
struct Closed;

#[derive(Default)]
struct Signals {
    closed: bool,
    no_initial_report: bool,
    first_packet: bool,
    first_setting: bool,
    keys_replies: u32,
    heart_rate_readings: u32,
    ear_changes: u32,
}

#[derive(Default)]
struct Aux {
    saved_reported: Capabilities,
    saved_pod_settings: PodSettings,
    watching_modes: bool,
    stream_sequence: u8,
    call_audio: bool,
}

type Save = Box<dyn FnOnce(&Arc<Inner>) -> io::Result<()> + Send>;

#[derive(Default)]
struct Saves {
    pending: BTreeMap<&'static str, Save>,
    running: bool,
}

struct HeartRun {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct Inner {
    address: u64,
    transport: Arc<dyn Transport>,
    persist: Arc<dyn Persist>,
    listener: Box<dyn Fn(Event) + Send + Sync>,
    timings: Timings,
    start: Instant,
    state: Mutex<DeviceState>,
    /// Keeps `Changed` events in order without holding the state lock while the listener runs.
    emit: Mutex<()>,
    signals: Mutex<Signals>,
    wake: Condvar,
    aux: Mutex<Aux>,
    write_gate: Mutex<()>,
    stem_gate: Mutex<()>,
    hearing_gate: Mutex<()>,
    heart_rate: Mutex<Option<HeartRun>>,
    saves: Mutex<Saves>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// One open AAP channel. Dropping it closes it.
pub struct Session {
    inner: Arc<Inner>,
    read_loop: Mutex<Option<JoinHandle<SessionEnd>>>,
    end: Mutex<Option<SessionEnd>>,
}

/// How a session starts.
pub struct SessionOptions {
    pub address: u64,
    /// The pair's Bluetooth product ID, 0 when unknown.
    pub product_id: u16,
    /// The state of the session this one replaces in an automatic re-attach: shown until this
    /// one reports batteries and ear status, and heart rate starts again if it ran there.
    pub carry_over: Option<DeviceState>,
    pub timings: Timings,
}

impl Session {
    /// Starts the read loop and the attach sequence on an open channel.
    pub fn start(
        options: SessionOptions,
        transport: Arc<dyn Transport>,
        persist: Arc<dyn Persist>,
        listener: impl Fn(Event) + Send + Sync + 'static,
    ) -> Session {
        let a = options.address;
        // The AirPods send 0x1D (model) only once this PC is their active device, which can take
        // half a minute; until then the stored or product-ID model is used, but not saved.
        let number = persist.model_number(a).or_else(|| models::model_number_of(options.product_id).map(str::to_string));
        let baseline = number.as_deref().and_then(models::from_model_number).map_or(Capabilities(0), |m| m.capabilities);
        let pod = persist.pod_settings(a);
        let mut state = DeviceState::new(persist.capabilities(a), baseline, pod.clone());
        state.model_number = number;
        // The AirPods never report 0x0A, 0x01 or 0x34, so the stored values are the starting state
        // and are written on attach; a report of 0x0A or 0x01 still replaces them.
        state.set_setting(setting::EAR_DETECTION, aap::bool_byte(persist.ear_detection(a)));
        state.set_setting(setting::MIC_SIDE, persist.mic_side(a) as u8);
        state.set_setting(setting::ALLOW_OFF, aap::bool_byte(persist.allow_off(a)));
        // Heart rate ran in the session this one replaces, or was left on (issue #34).
        let resume = options.carry_over.as_ref().map_or_else(|| persist.heart_rate(a), |p| p.heart_rate != HeartRateStatus::Off);
        if let Some(previous) = options.carry_over {
            state.carry_over(previous);
        }
        let aux = Aux { saved_reported: state.reported(), saved_pod_settings: pod, ..Aux::default() };
        let inner = Arc::new(Inner {
            address: a,
            transport,
            persist,
            listener: Box::new(listener),
            timings: options.timings,
            start: Instant::now(),
            state: Mutex::new(state),
            emit: Mutex::new(()),
            signals: Mutex::new(Signals::default()),
            wake: Condvar::new(),
            aux: Mutex::new(aux),
            write_gate: Mutex::new(()),
            stem_gate: Mutex::new(()),
            hearing_gate: Mutex::new(()),
            heart_rate: Mutex::new(None),
            saves: Mutex::new(Saves::default()),
            threads: Mutex::new(Vec::new()),
        });
        let reader = inner.clone();
        let read_loop = thread::Builder::new().name("aap-read".into()).spawn(move || reader.read_loop()).expect("spawn");
        inner.spawn("aap-init", move |i| {
            let _ = i.initialize(resume);
        });
        Session { inner, read_loop: Mutex::new(Some(read_loop)), end: Mutex::new(None) }
    }

    pub fn address(&self) -> u64 { self.inner.address }

    /// The state, locked: keep the guard short, and never across a command.
    pub fn state(&self) -> MutexGuard<'_, DeviceState> { lock(&self.inner.state) }

    /// Call audio is being set up or is up on this link.
    pub fn call_audio(&self) -> bool { lock(&self.inner.aux).call_audio }

    /// The session was closed (by the app or itself); writes are skipped.
    pub fn is_closed(&self) -> bool { self.inner.is_closed() }

    /// Writes a raw AAP packet. False when closed, or the write failed or timed out.
    pub fn write(&self, packet: &[u8]) -> bool { self.inner.write(packet) }

    /// Writes an HD voice message (0xF1 start/stop, 0xF2 downlink data, 0xF3 silence).
    pub fn write_voice(&self, kind: u8, payload: &[u8]) -> bool {
        let mut m = Vec::with_capacity(1 + payload.len());
        m.push(kind);
        m.extend_from_slice(payload);
        self.inner.write(&m)
    }

    /// Waits for the read loop to end, without closing.
    pub fn wait(&self) -> SessionEnd {
        if let Some(end) = *lock(&self.end) {
            return end;
        }
        let handle = lock(&self.read_loop).take();
        let end = handle.map_or(SessionEnd::Closed, |h| h.join().unwrap_or(SessionEnd::Failed));
        *lock(&self.end) = Some(end);
        end
    }

    /// Closes the channel, waits for every thread, and lets queued saves finish.
    pub fn close(&self) -> SessionEnd {
        log::info!("close session {}", crate::mac::format(self.inner.address));
        self.inner.shutdown();
        let end = self.wait();
        if let Some(run) = lock(&self.inner.heart_rate).take() {
            self.inner.signal(|_| run.stop.store(true, Ordering::SeqCst));
            let _ = run.handle.join();
        }
        loop {
            let threads = std::mem::take(&mut *lock(&self.inner.threads));
            if threads.is_empty() {
                break;
            }
            for t in threads {
                let _ = t.join();
            }
        }
        end
    }

    // ---- commands: each writes, then applies what it wrote (the pair's echo would do the same) ----

    /// The newest request stays shown until reported back, so echoes of earlier requests cause no flicker.
    pub fn set_listening_mode(&self, mode: ListeningMode) -> bool { self.inner.set_listening_mode(mode) }

    /// Writes 0x0A; once written it is stored and written again on every attach.
    pub fn set_ear_detection(&self, on: bool) -> bool {
        let i = &self.inner;
        if !i.send_setting(&aap::setting(setting::EAR_DETECTION, aap::bool_byte(on), 0)) {
            return false;
        }
        i.queue_save("ear detection", move |i| i.persist.set_ear_detection(i.address, on));
        true
    }

    pub fn set_conversation_awareness(&self, on: bool) -> bool {
        self.inner.send_setting(&aap::setting(setting::CONVERSATION_AWARENESS, aap::bool_byte(on), 0))
    }

    pub fn set_personalized_volume(&self, on: bool) -> bool {
        self.inner.send_setting(&aap::setting(setting::PERSONALIZED_VOLUME, aap::bool_byte(on), 0))
    }

    pub fn set_one_bud_anc(&self, on: bool) -> bool {
        self.inner.send_setting(&aap::setting(setting::ONE_BUD_ANC, aap::bool_byte(on), 0))
    }

    /// Writes 0x34 and stores it. Off also drops Off from the stem cycle and moves an Off
    /// listening mode to Transparency.
    pub fn set_allow_off(&self, on: bool) -> Result<bool, CommandError> {
        let i = &self.inner;
        if !i.capabilities().has(Capabilities::ALLOW_OFF) {
            return Err(CommandError::Unsupported("this pair has no Allow Off setting"));
        }
        if !i.send_setting(&aap::setting(setting::ALLOW_OFF, aap::bool_byte(on), 0)) {
            return Ok(false);
        }
        i.queue_save("allow off", move |i| i.persist.set_allow_off(i.address, on));
        if !on {
            i.enforce_allow_off();
        }
        Ok(true)
    }

    /// Writes 0x01; once written it is stored and written again on every attach.
    pub fn set_mic_side(&self, side: MicSide) -> bool {
        let i = &self.inner;
        if !i.send_setting(&aap::setting(setting::MIC_SIDE, side as u8, 0)) {
            return false;
        }
        i.queue_save("mic side", move |i| i.persist.set_mic_side(i.address, side));
        true
    }

    /// 0 Default, 1 Slower, 2 Slowest.
    pub fn set_press_speed(&self, speed: u8) -> Result<bool, CommandError> {
        if speed > 2 {
            return Err(CommandError::Invalid("press speed is 0..=2"));
        }
        Ok(self.inner.send_setting(&aap::setting(setting::PRESS_SPEED, speed, 0)))
    }

    /// 0 Default, 1 Shorter, 2 Shortest.
    pub fn set_hold_duration(&self, duration: u8) -> Result<bool, CommandError> {
        if duration > 2 {
            return Err(CommandError::Invalid("hold duration is 0..=2"));
        }
        Ok(self.inner.send_setting(&aap::setting(setting::HOLD_DURATION, duration, 0)))
    }

    /// 0..=100.
    pub fn set_tone_volume(&self, volume: u8) -> Result<bool, CommandError> {
        if volume > 100 {
            return Err(CommandError::Invalid("tone volume is 0..=100"));
        }
        Ok(self.inner.send_setting(&aap::tone_volume(volume)))
    }

    /// Writes the stem press-and-hold cycle (0x1A) and stores it.
    pub fn set_stem_modes(&self, modes: StemModes) -> Result<bool, CommandError> {
        let i = &self.inner;
        if !modes.is_valid() {
            return Err(CommandError::Invalid("pick at least two of Off, Noise Cancellation, Transparency and Adaptive"));
        }
        let caps = i.capabilities();
        if !caps.has(Capabilities::LISTENING_MODE) {
            return Err(CommandError::Unsupported("this pair has no listening modes"));
        }
        if modes.0 & StemModes::ADAPTIVE != 0 && !caps.has(Capabilities::ADAPTIVE) {
            return Err(CommandError::Unsupported("this pair has no Adaptive listening mode"));
        }
        let _gate = lock(&i.stem_gate);
        log::info!("stem modes {:#04X} requested", modes.0);
        if !i.write_stem_modes(modes) {
            return Ok(false);
        }
        if let Err(e) = i.persist.set_stem_modes(i.address, modes) {
            // The pair has it; the next attach writes the previously stored mask again.
            log::warn!("stem modes not saved: {e}");
        }
        Ok(true)
    }

    pub fn set_hearing_aid(&self, on: bool) -> Result<bool, CommandError> { self.inner.set_hearing_modes(Some(on), None, None) }
    pub fn set_media_assist_calls(&self, on: bool) -> Result<bool, CommandError> { self.inner.set_hearing_modes(None, Some(on), None) }
    pub fn set_media_assist_media(&self, on: bool) -> Result<bool, CommandError> { self.inner.set_hearing_modes(None, None, Some(on)) }

    /// Starts (3 attempts of 12 s each for a first reading) or stops the heart-rate stream. A stop
    /// waits for a running start, so the last call wins.
    /// Also remembered for the next attach.
    pub fn set_heart_rate(&self, on: bool) -> Result<bool, CommandError> {
        let result = self.inner.set_heart_rate(on);
        if (matches!(result, Ok(true)) || (!on && result.is_ok()))
            && let Err(e) = self.inner.persist.set_heart_rate(self.inner.address, on)
        {
            log::warn!("heart rate switch not saved: {e}");
        }
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) { self.close(); }
}

impl Inner {
    fn spawn(self: &Arc<Self>, name: &str, f: impl FnOnce(&Arc<Inner>) + Send + 'static) {
        let me = self.clone();
        let handle = thread::Builder::new().name(name.into()).spawn(move || f(&me)).expect("spawn");
        lock(&self.threads).push(handle);
    }

    /// Milliseconds since the session started, divided by the time scale (so the listening-mode
    /// quiet time scales too).
    fn now_ms(&self) -> u64 { (self.start.elapsed().as_secs_f64() * 1000.0 / self.timings.scale) as u64 }

    fn capabilities(&self) -> Capabilities { lock(&self.state).capabilities() }

    fn is_closed(&self) -> bool { lock(&self.signals).closed }

    fn shutdown(&self) {
        lock(&self.signals).closed = true;
        self.wake.notify_all();
        self.transport.cancel();
    }

    /// Waits until `ready`, up to `timeout`. Ok(false) on timeout, Err when the session closes.
    fn wait_for(&self, timeout: Duration, ready: impl Fn(&Signals) -> bool) -> Result<bool, Closed> {
        let deadline = Instant::now() + timeout;
        let mut s = lock(&self.signals);
        loop {
            if s.closed {
                return Err(Closed);
            }
            if ready(&s) {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            s = self.wake.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn sleep(&self, d: Duration) -> Result<(), Closed> { self.wait_for(d, |_| false).map(|_| ()) }

    fn signal(&self, f: impl FnOnce(&mut Signals)) {
        f(&mut lock(&self.signals));
        self.wake.notify_all();
    }

    fn emit(&self, e: Event) { (self.listener)(e) }

    /// Runs `f` on the state; when something changed, remembers pod settings and tells the listener.
    fn update(self: &Arc<Self>, f: impl FnOnce(&mut DeviceState) -> Change) -> Change {
        let mut st = lock(&self.state);
        let change = f(&mut st);
        if !change.is_empty() {
            self.save_pod_settings(&st, change);
            let order = lock(&self.emit);
            drop(st);
            self.emit(Event::Changed(change));
            drop(order);
        }
        change
    }

    fn write(&self, message: &[u8]) -> bool {
        let _gate = lock(&self.write_gate);
        if self.is_closed() {
            log::info!("write skipped: session closed");
            return false;
        }
        match self.transport.write(message, self.timings.ms(WRITE_TIMEOUT_MS)) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("write failed: {e}");
                false
            }
        }
    }

    // ---- reading ----

    fn read_loop(self: &Arc<Self>) -> SessionEnd {
        let end = self.read_messages();
        log::info!("session ended: {end:?}");
        // Stops the attach sequence and the timers.
        self.shutdown();
        self.emit(Event::Ended(end));
        end
    }

    fn read_messages(self: &Arc<Self>) -> SessionEnd {
        loop {
            let m = match self.transport.read() {
                Ok(m) => m,
                Err(e) => {
                    let s = lock(&self.signals);
                    if s.closed {
                        return if s.no_initial_report { SessionEnd::NoInitialReport } else { SessionEnd::Closed };
                    }
                    log::warn!("read failed: {e}");
                    return SessionEnd::Failed;
                }
            };
            if m.is_empty() {
                log::warn!("read: end of stream");
                return SessionEnd::Failed;
            }
            match FromService::decode(&m) {
                Ok(FromService::Data(p)) => self.on_packet(p),
                Ok(FromService::Ended(error)) => {
                    // The service closes the pipe after this message.
                    log::warn!("read: channel ended, Win32 error {error}{}", if error == 0 { " (closed by the AirPods)" } else { "" });
                    return if error == ERROR_DEVICE_NOT_CONNECTED { SessionEnd::LinkLost } else { SessionEnd::Failed };
                }
                Ok(FromService::CallAudio(on)) => {
                    lock(&self.aux).call_audio = on;
                    log::info!("call audio {} on the link", if on { "starting" } else { "ended" });
                    self.emit(Event::CallAudio(on));
                }
                Ok(FromService::VoiceState(link)) => {
                    log::info!("voice link {link:?}");
                    self.emit(Event::VoiceLink(link));
                }
                Ok(FromService::VoiceData(d)) => self.emit(Event::VoiceData(d)),
                Ok(FromService::OpenResult(r)) => log::warn!("read: unexpected open result {r}, ignored"),
                Err(e) if m[0] == 0x01 => {
                    log::warn!("read: channel ended without an error code ({e:?})");
                    return SessionEnd::Failed;
                }
                Err(e) => log::warn!("read: {e:?} ({} bytes), ignored", m.len()),
            }
        }
    }

    fn on_packet(self: &Arc<Self>, p: &[u8]) {
        if p.get(4) != Some(&0x58) {
            log::debug!("RX {}", if p.get(4) == Some(&0x31) { format!("0x31 keys reply, {} bytes", p.len()) } else { hex(p) });
        }
        self.emit(Event::Packet(p));
        let is_setting = aap::is_setting(p);
        self.signal(|s| {
            s.first_packet = true;
            s.first_setting |= is_setting;
        });
        if let Some(keys) = aap::parse_keys(p) {
            self.on_keys(keys);
        }
        let now = self.now_ms();
        let change = self.update(|st| aap::apply(p, st, now));
        if change.contains(Change::HEART_RATE) {
            self.signal(|s| s.heart_rate_readings += 1);
        }
        if change.contains(Change::EAR) {
            self.signal(|s| s.ear_changes += 1);
        }
        let (done, reported) = {
            let st = lock(&self.state);
            (st.initial_report_done(), st.reported())
        };
        if done && reported != lock(&self.aux).saved_reported {
            self.save_capabilities();
        }
        if is_setting && p[6] == setting::EAR_DETECTION && matches!(p[7], 0x01 | 0x02) {
            let on = p[7] == 0x01;
            log::info!("pair reports ear detection {}; stored", if on { "on" } else { "off" });
            self.queue_save("ear detection", move |i| i.persist.set_ear_detection(i.address, on));
        }
        // Mic side (0x01): 00 Automatic, 01 Right, 02 Left.
        if is_setting && p[6] == setting::MIC_SIDE && p[7] <= 0x02 {
            let side = [MicSide::Automatic, MicSide::Right, MicSide::Left][p[7] as usize];
            log::info!("pair reports mic side {side:?}; stored");
            self.queue_save("mic side", move |i| i.persist.set_mic_side(i.address, side));
        }
    }

    /// `Change::KEYS` is raised by the save, once the store has the keys.
    fn on_keys(self: &Arc<Self>, keys: Option<ProximityKeys>) {
        self.signal(|s| s.keys_replies += 1);
        let Some(keys) = keys else {
            log::warn!("keys reply without IRK and ENC_KEY");
            return;
        };
        self.queue_save("keys", move |i| {
            let stored = i.persist.set_keys(i.address, keys)?;
            log::info!("keys reply: {}", if stored { "stored (new or changed)" } else { "same as stored" });
            if stored {
                let _order = lock(&i.emit);
                i.emit(Event::Changed(Change::KEYS));
            }
            Ok(())
        });
    }

    // ---- attach: handshake -> any reply -> 100 ms -> feature flags -> notifications -> Ready
    //      -> 1 s -> allow off -> stem modes -> ear detection -> mic side -> keys (one retry) ----

    fn initialize(self: &Arc<Self>, resume_heart_rate: bool) -> Result<(), Closed> {
        let a = self.address;
        log::info!("init {}: handshake", crate::mac::format(a));
        if !self.write(&aap::HANDSHAKE) || !self.wait_for(self.timings.ms(HANDSHAKE_TIMEOUT_MS), |s| s.first_packet)? {
            log::warn!("init: handshake not written or no packet within 10 s; closing the session");
            self.set_status(SessionStatus::NoResponse);
            self.close_without_initial_report();
            return Ok(());
        }
        self.sleep(self.timings.ms(100))?;
        if !self.write(&aap::FEATURE_FLAGS) || !self.write(&aap::request_notifications(self.persist.ear_detection(a))) {
            log::warn!("init: feature flags or notification request not written; closing the session");
            self.close_without_initial_report();
            return Ok(());
        }
        self.set_status(SessionStatus::Ready);
        self.spawn("aap-report", |i| {
            let _ = i.finish_initial_report();
        });
        if resume_heart_rate {
            log::info!("init: starting heart rate again (it was on)");
            if let Err(e) = self.set_heart_rate(true) {
                log::warn!("init: heart rate not started: {e:?}");
            }
        }
        self.sleep(self.timings.ms(INITIAL_REPORT_WINDOW_MS))?;
        if self.capabilities().has(Capabilities::ALLOW_OFF) {
            let allow_off = self.persist.allow_off(a);
            log::info!("init: writing allow off {allow_off}");
            if !self.send_setting(&aap::setting(setting::ALLOW_OFF, aap::bool_byte(allow_off), 0)) {
                log::warn!("init: allow off not written");
            }
        }
        self.write_stem_modes_on_attach();
        let ear = self.persist.ear_detection(a);
        log::info!("init: writing ear detection {ear}");
        if !self.send_setting(&aap::setting(setting::EAR_DETECTION, aap::bool_byte(ear), 0)) {
            log::warn!("init: ear detection not written");
        }
        let side = self.persist.mic_side(a);
        log::info!("init: writing mic side {side:?}");
        if !self.send_setting(&aap::setting(setting::MIC_SIDE, side as u8, 0)) {
            log::warn!("init: mic side not written");
        }
        for attempt in 1..=2 {
            let before = lock(&self.signals).keys_replies;
            if !self.write(&aap::REQUEST_KEYS) || self.wait_for(self.timings.ms(KEYS_TIMEOUT_MS), |s| s.keys_replies > before)? {
                return Ok(());
            }
            log::warn!("init: no keys reply within 3 s (attempt {attempt})");
        }
        Ok(())
    }

    /// Ends the initial report 1 s after the first 0x09 setting; without one in time the session
    /// closes itself.
    fn finish_initial_report(self: &Arc<Self>) -> Result<(), Closed> {
        if !self.wait_for(self.timings.ms(INITIAL_REPORT_TIMEOUT_MS), |s| s.first_setting)? {
            log::warn!("init: no 0x09 setting within 60 s; closing the session");
            self.close_without_initial_report();
            return Ok(());
        }
        self.sleep(self.timings.ms(INITIAL_REPORT_WINDOW_MS))?;
        self.update(|st| {
            st.finish_initial_report();
            Change::INITIAL_REPORT
        });
        self.save_capabilities();
        Ok(())
    }

    /// The read loop then ends with `NoInitialReport`; a session already closing stays `Closed`.
    fn close_without_initial_report(&self) {
        {
            let mut s = lock(&self.signals);
            if s.closed {
                return;
            }
            s.no_initial_report = true;
        }
        self.shutdown();
    }

    fn set_status(self: &Arc<Self>, status: SessionStatus) {
        log::info!("status -> {status:?}");
        self.update(|st| {
            st.status = status;
            Change::CONNECTION
        });
    }

    // ---- settings ----

    fn send_setting(self: &Arc<Self>, packet: &[u8]) -> bool {
        if !self.write(packet) {
            return false;
        }
        self.update(|st| aap::apply_setting(packet, st));
        true
    }

    /// 0x53 is not echoed by the pair, so it is applied as its report would be.
    fn send_media_assist(self: &Arc<Self>, packet: &[u8]) -> bool {
        if !self.write(packet) {
            return false;
        }
        let now = self.now_ms();
        self.update(|st| aap::apply(packet, st, now));
        true
    }

    fn set_listening_mode(self: &Arc<Self>, mode: ListeningMode) -> bool {
        let id = {
            let mut st = lock(&self.state);
            let id = st.push_listening_mode(mode as u8, self.now_ms());
            let mut aux = lock(&self.aux);
            if !aux.watching_modes {
                aux.watching_modes = true;
                self.spawn("aap-modes", |i| i.watch_listening_modes());
            }
            id
        };
        log::info!("listening mode {mode:?} requested");
        let packet = aap::setting(setting::LISTENING_MODE, mode as u8, 0);
        if !self.write(&packet) {
            self.update(|st| if st.drop_listening_mode(id) { Change::LISTENING_MODE } else { Change::NONE });
            return false;
        }
        // Shown at once, unless a newer request was made meanwhile.
        self.update(|st| if st.is_newest_listening_mode(id) { aap::apply_setting(&packet, st) } else { Change::NONE });
        true
    }

    /// Drops sent listening modes after the quiet time without a request or report.
    fn watch_listening_modes(self: &Arc<Self>) {
        loop {
            let now = self.now_ms();
            let mut wait = 0;
            self.update(|st| {
                let (changed, w) = st.expire_listening_modes(now);
                wait = w;
                if w == 0 {
                    lock(&self.aux).watching_modes = false;
                }
                if changed { Change::LISTENING_MODE } else { Change::NONE }
            });
            if wait == 0 || self.sleep(self.timings.ms(wait)).is_err() {
                return;
            }
        }
    }

    /// 0x1A only; 0x34 (allow Off) is its own setting.
    fn write_stem_modes(self: &Arc<Self>, modes: StemModes) -> bool {
        self.send_setting(&aap::setting(setting::STEM_MODES, modes.0, 0))
    }

    /// iOS writes 0x1A on every reconnect and the AirPods never report it, so the stored mask is written.
    fn write_stem_modes_on_attach(self: &Arc<Self>) {
        let caps = self.capabilities();
        if !caps.has(Capabilities::LISTENING_MODE) {
            log::info!("init: stem modes not written (no listening modes)");
            return;
        }
        let _gate = lock(&self.stem_gate);
        let stored = self.persist.stem_modes(self.address);
        let mut modes = stored;
        if modes.0 & StemModes::ADAPTIVE != 0 && !caps.has(Capabilities::ADAPTIVE) {
            modes.0 &= !StemModes::ADAPTIVE;
            if !modes.is_valid() {
                modes = StemModes::DEFAULT;
            }
            log::warn!("init: stored stem modes {:#04X} include Adaptive, which this pair lacks; writing {:#04X}", stored.0, modes.0);
        }
        // Allow Off already off: Off leaves the cycle.
        let allow_off = lock(&self.state).allow_off();
        let drop_off = modes.0 & StemModes::OFF != 0 && caps.has(Capabilities::ALLOW_OFF) && allow_off == Some(false);
        if drop_off {
            modes = without_off(modes);
        }
        log::info!("init: writing stem modes {:#04X}", modes.0);
        if !self.write_stem_modes(modes) {
            log::warn!("init: stem modes not written");
        } else if drop_off {
            self.save_stem_modes(modes);
        }
    }

    fn enforce_allow_off(self: &Arc<Self>) {
        {
            let _gate = lock(&self.stem_gate);
            let stored = self.persist.stem_modes(self.address);
            if stored.0 & StemModes::OFF != 0 {
                let modes = without_off(stored);
                log::info!("allow off is off; stem modes {:#04X} -> {:#04X}", stored.0, modes.0);
                if self.write_stem_modes(modes) {
                    self.save_stem_modes(modes);
                } else {
                    log::warn!("allow off: stem modes not written");
                }
            }
        }
        if lock(&self.state).listening_mode() == Some(ListeningMode::Off) && !self.set_listening_mode(ListeningMode::Transparency) {
            log::warn!("allow off: listening mode Transparency not written");
        }
    }

    /// Stores a cycle the session changed on its own and raises `Change::STEM_MODES`.
    fn save_stem_modes(&self, modes: StemModes) {
        if let Err(e) = self.persist.set_stem_modes(self.address, modes) {
            log::warn!("stem modes not saved: {e}");
            return;
        }
        let _order = lock(&self.emit);
        self.emit(Event::Changed(Change::STEM_MODES));
    }

    /// Hearing Aid (0x2C) and Media Assist (0x53) share Hearing Assist (0x33), on while any is on;
    /// `None` keeps the shown value. Turning 0x33 on writes the others first, turning it off
    /// writes 0x33 first, 300 ms apart.
    fn set_hearing_modes(self: &Arc<Self>, aid: Option<bool>, calls: Option<bool>, media: Option<bool>) -> Result<bool, CommandError> {
        if lock(&self.state).hearing_aid_enrolled() != Some(true) {
            return Err(CommandError::Unsupported("Hearing Aid has not been reported as set up on this pair"));
        }
        let _gate = lock(&self.hearing_gate);
        let (record, aid, calls, media, enabled_byte, assist_now) = {
            let st = lock(&self.state);
            let record = st.media_assist_record().map(<[u8]>::to_vec);
            if record.is_none() && (calls.is_some() || media.is_some()) {
                return Err(CommandError::Unsupported("Media Assist has not been reported by this pair"));
            }
            (
                record,
                aid.unwrap_or(st.hearing_aid_enabled()),
                calls.unwrap_or(st.media_assist_calls() == Some(true)),
                media.unwrap_or(st.media_assist_media() == Some(true)),
                st.hearing_aid_enabled_byte(),
                st.hearing_assist(),
            )
        };
        let mut modes: Vec<Vec<u8>> = Vec::new();
        if enabled_byte != aap::bool_byte(aid) {
            modes.push(aap::hearing_aid(aid).to_vec());
        }
        if let Some(r) = &record
            && (r[aap::MEDIA_ASSIST_CALLS_OFFSET] != aap::bool_byte(calls) || r[aap::MEDIA_ASSIST_MEDIA_OFFSET] != aap::bool_byte(media))
        {
            modes.push(aap::media_assist(r, calls, media));
        }
        let assist = aid || calls || media;
        log::info!("hearing modes requested: hearing aid {aid}, media assist calls {calls}, media {media}");
        if assist_now == Some(assist) {
            return Ok(self.send_hearing_modes(&modes));
        }
        let hearing_assist = aap::setting(setting::HEARING_ASSIST, aap::bool_byte(assist), 0);
        let gap = |i: &Self| modes.is_empty() || i.sleep(i.timings.ms(HEARING_GAP_MS)).is_ok();
        Ok(if assist {
            self.send_hearing_modes(&modes) && gap(self) && self.send_setting(&hearing_assist)
        } else {
            self.send_setting(&hearing_assist) && gap(self) && self.send_hearing_modes(&modes)
        })
    }

    /// 0x2C settings and 0x53 records in order; false at the first one not written.
    fn send_hearing_modes(self: &Arc<Self>, packets: &[Vec<u8>]) -> bool {
        packets.iter().all(|p| if aap::is_setting(p) { self.send_setting(p) } else { self.send_media_assist(p) })
    }

    // ---- heart rate ----

    fn set_heart_rate(self: &Arc<Self>, on: bool) -> Result<bool, CommandError> {
        if on && !lock(&self.state).heart_rate_supported() {
            return Err(CommandError::Unsupported("heart rate needs a pair that reports AirPods Pro 3 support"));
        }
        let mut run = lock(&self.heart_rate);
        // `close` sets the flag before it takes the run, so no thread starts after that.
        if on && lock(&self.signals).closed {
            return Ok(false);
        }
        if let Some(previous) = run.take() {
            // Under the signals lock, so a waiting start cannot miss it.
            self.signal(|_| previous.stop.store(true, Ordering::SeqCst));
            let _ = previous.handle.join();
        }
        if on {
            self.set_heart_rate_status(HeartRateStatus::Starting, false);
            let stop = Arc::new(AtomicBool::new(false));
            let (me, flag) = (self.clone(), stop.clone());
            let handle = thread::Builder::new()
                .name("aap-heart-rate".into())
                .spawn(move || {
                    let _ = me.run_heart_rate(&flag);
                })
                .expect("spawn");
            *run = Some(HeartRun { stop, handle });
            return Ok(true);
        }
        self.set_heart_rate_status(HeartRateStatus::Off, true);
        let stream = |service| {
            let seq = self.next_sequence();
            self.write(&aap::heart_rate_stream(seq, service, 0))
        };
        Ok(stream(aap::HEART_RATE_SERVICE) && stream(aap::HEART_RATE_LEGACY_SERVICE))
    }

    fn next_sequence(&self) -> u8 {
        let mut aux = lock(&self.aux);
        aux.stream_sequence = aux.stream_sequence.wrapping_add(1);
        aux.stream_sequence
    }

    /// Starts the stream, then watches it: when readings stop, the last one is cleared and the
    /// stream is requested again, at once and then with a growing pause (cut short when a bud goes
    /// in or out of an ear), until heart rate is turned off.
    fn run_heart_rate(self: &Arc<Self>, stop: &AtomicBool) -> Result<(), Closed> {
        let stopped = || stop.load(Ordering::SeqCst);
        let mut backoff = HEART_RATE_BACKOFF_MS;
        loop {
            if !self.start_heart_rate_stream(stop)? {
                return Ok(());
            }
            if stopped() {
                return Ok(());
            }
            if lock(&self.state).heart_rate == HeartRateStatus::Streaming {
                backoff = HEART_RATE_BACKOFF_MS;
                // Watch the stream until it goes quiet.
                loop {
                    let before = lock(&self.signals).heart_rate_readings;
                    let got = self.wait_for(self.timings.ms(HEART_RATE_STALE_MS), |s| s.heart_rate_readings > before || stopped())?;
                    if stopped() {
                        return Ok(());
                    }
                    if !got {
                        break;
                    }
                }
                log::info!("heart rate: no reading for {} s, requesting the stream again", HEART_RATE_STALE_MS / 1000);
                self.set_heart_rate_status(HeartRateStatus::Starting, true);
                continue;
            }
            // No reading after every attempt (often: no bud in an ear). Try again later.
            let ears = lock(&self.signals).ear_changes;
            self.wait_for(self.timings.ms(backoff), |s| s.ear_changes != ears || stopped())?;
            if stopped() {
                return Ok(());
            }
            backoff = (backoff * 2).min(HEART_RATE_BACKOFF_MAX_MS);
        }
    }

    /// Up to [`HEART_RATE_ATTEMPTS`] starts, each waiting for a first reading. False when stopped
    /// or a start packet was not written; the status is then NoReading, Failed or Streaming.
    fn start_heart_rate_stream(self: &Arc<Self>, stop: &AtomicBool) -> Result<bool, Closed> {
        for _ in 0..HEART_RATE_ATTEMPTS {
            let before = lock(&self.signals).heart_rate_readings;
            match self.send_heart_rate_start(stop)? {
                None => return Ok(false),
                Some(false) => {
                    self.set_heart_rate_status(HeartRateStatus::Failed, false);
                    return Ok(false);
                }
                Some(true) => {}
            }
            let got = self.wait_for(self.timings.ms(HEART_RATE_FIRST_READING_MS), |s| {
                s.heart_rate_readings > before || stop.load(Ordering::SeqCst)
            })?;
            if stop.load(Ordering::SeqCst) || got {
                return Ok(true);
            }
        }
        self.set_heart_rate_status(HeartRateStatus::NoReading, false);
        Ok(true)
    }

    /// Init packets 180/220 ms apart, power-on, 120 ms, stream 0x54, 120 ms, stream 0x13. `None` when stopped.
    fn send_heart_rate_start(self: &Arc<Self>, stop: &AtomicBool) -> Result<Option<bool>, Closed> {
        let steps: [(&[u8], u64); 5] = [
            (&aap::HEART_RATE_CONNECT_SERVICE_0, 180),
            (&aap::HEART_RATE_CAPABILITIES_SERVICE_0, 220),
            (&aap::HEART_RATE_CONNECT_SERVICE_4, 180),
            (&aap::HEART_RATE_CAPABILITIES_SERVICE_4, 220),
            (&aap::HEART_RATE_POWER_ON, 120),
        ];
        let pause = |ms| -> Result<bool, Closed> { self.wait_for(self.timings.ms(ms), |_| stop.load(Ordering::SeqCst)) };
        for (packet, gap) in steps {
            if !self.write(packet) {
                return Ok(Some(false));
            }
            if pause(gap)? {
                return Ok(None);
            }
        }
        let seq = self.next_sequence();
        if !self.write(&aap::heart_rate_stream(seq, aap::HEART_RATE_SERVICE, HEART_RATE_PERIOD_US)) {
            return Ok(Some(false));
        }
        if pause(120)? {
            return Ok(None);
        }
        let seq = self.next_sequence();
        Ok(Some(self.write(&aap::heart_rate_stream(seq, aap::HEART_RATE_LEGACY_SERVICE, HEART_RATE_PERIOD_US))))
    }

    fn set_heart_rate_status(self: &Arc<Self>, status: HeartRateStatus, clear_reading: bool) {
        self.update(|st| {
            if st.heart_rate == status && !clear_reading {
                return Change::NONE;
            }
            log::info!("heart rate {:?} -> {status:?}", st.heart_rate);
            st.heart_rate = status;
            if clear_reading {
                st.heart_rate_bpm = None;
            }
            Change::HEART_RATE
        });
    }

    // ---- saving: one pending save per kind, so a burst is one write and the last value wins ----

    /// With the state locked. Remembers pod settings for the next attach, once the initial report
    /// ended (earlier values may be partial).
    fn save_pod_settings(self: &Arc<Self>, st: &DeviceState, change: Change) {
        if !st.initial_report_done() || change.0 & (Change::LISTENING_MODE.0 | Change::SETTINGS.0 | Change::INITIAL_REPORT.0) == 0 {
            return;
        }
        let mut aux = lock(&self.aux);
        let settings = st.pod_settings(&aux.saved_pod_settings);
        if settings == aux.saved_pod_settings {
            return;
        }
        aux.saved_pod_settings = settings.clone();
        drop(aux);
        self.queue_save("pod settings", move |i| i.persist.set_pod_settings(i.address, settings));
    }

    fn save_capabilities(self: &Arc<Self>) {
        let reported = lock(&self.state).reported();
        lock(&self.aux).saved_reported = reported;
        self.queue_save("capabilities", move |i| i.persist.set_capabilities(i.address, reported));
    }

    fn queue_save(self: &Arc<Self>, what: &'static str, save: impl FnOnce(&Arc<Inner>) -> io::Result<()> + Send + 'static) {
        let mut saves = lock(&self.saves);
        saves.pending.insert(what, Box::new(save));
        if !saves.running {
            saves.running = true;
            self.spawn("aap-save", |i| i.run_saves());
        }
    }

    fn run_saves(self: &Arc<Self>) {
        loop {
            let pending = {
                let mut saves = lock(&self.saves);
                if saves.pending.is_empty() {
                    saves.running = false;
                    return;
                }
                std::mem::take(&mut saves.pending)
            };
            for (what, save) in pending {
                if let Err(e) = save(self) {
                    log::warn!("{what} not saved: {e}");
                }
            }
        }
    }
}

/// Allow Off is off: Off leaves the cycle; if one mode is left, Transparency joins, else Noise Cancellation.
fn without_off(mut modes: StemModes) -> StemModes {
    modes.0 &= !StemModes::OFF;
    if !modes.is_valid() {
        modes.0 |= if modes.0 & StemModes::TRANSPARENCY == 0 { StemModes::TRANSPARENCY } else { StemModes::NOISE_CANCELLATION };
    }
    modes
}

fn hex(p: &[u8]) -> String { p.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ") }

#[cfg(test)]
mod tests;
