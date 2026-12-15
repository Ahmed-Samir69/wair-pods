//! The pipeline against a fake session, host, virtual mic, clock, decoders and stages; the threads'
//! work runs by hand ([`H::step`]), except stage creation, which runs on its own threads.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use wair_core::device::Change;
use wair_core::session::Event;
use wair_core::settings::{HostSettings, MicConfig, MicMode};
use wair_ipc::aap::{VOICE_CONTROL, VOICE_SILENCE, VoiceLink as IpcVoiceLink, VoiceLinkState};

use super::packet::{HEADER_LENGTH, START_MICROPHONE, STOP_MICROPHONE, stereo_mic_packet};
use super::worker::{Work, WorkQueue};
use super::*;
use crate::codec::voice_decoder::MAX_UNIT_SAMPLES;
use crate::enhance::soft_limiter::to_pcm16;
use crate::stage::{FRAME, MicStage};

const PAIR: u64 = 0x0000_1122_3344_5566;
const STEREO: &str = "A2698";
const NO_STEREO: &str = "A2084";
const T0: i64 = 1_000_000;
/// Samples per fake AU.
const AU: usize = 360;

// ---- fakes ------------------------------------------------------------------------------------

struct FakeClock(AtomicI64);

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 { self.0.load(Ordering::SeqCst) }
}

#[derive(Clone, Debug, PartialEq)]
enum Ev {
    Status(MicStatus),
    Capture(bool),
    Stage(u64, MicSlot, Option<String>, StageLoad, Option<&'static str>),
    Stopped(u64),
}

#[derive(Default)]
struct FakeHost {
    events: Mutex<Vec<Ev>>,
    changed: Condvar,
    hands_free_mic: AtomicBool,
}

impl FakeHost {
    fn push(&self, e: Ev) {
        lock(&self.events).push(e);
        self.changed.notify_all();
    }

    fn events(&self) -> Vec<Ev> { lock(&self.events).clone() }

    fn statuses(&self) -> Vec<MicStatus> {
        self.events().into_iter().filter_map(|e| if let Ev::Status(s) = e { Some(s) } else { None }).collect()
    }

    /// Waits for a stage event of this id and load.
    fn wait_stage(&self, id: &str, load: StageLoad) -> Ev {
        let mut events = lock(&self.events);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(e) = events.iter().find(|e| matches!(e, Ev::Stage(_, _, Some(i), l, _) if i == id && *l == load)) {
                return e.clone();
            }
            assert!(std::time::Instant::now() < deadline, "no {load:?} for {id}: {events:?}");
            events = self.changed.wait_timeout(events, Duration::from_millis(20)).unwrap().0;
        }
    }
}

impl MicHost for FakeHost {
    fn status_changed(&self, status: MicStatus) { self.push(Ev::Status(status)) }
    fn capture_changed(&self, capturing: bool) { self.push(Ev::Capture(capturing)) }
    fn stage_changed(&self, address: u64, slot: MicSlot, id: Option<&str>, load: StageLoad, code: Option<&'static str>) {
        self.push(Ev::Stage(address, slot, id.map(str::to_string), load, code))
    }
    fn stage_stopped(&self, address: u64) { self.push(Ev::Stopped(address)) }
    fn hands_free_mic_in_use(&self, _: u64) -> bool { self.hands_free_mic.load(Ordering::SeqCst) }
    fn open_loopback(&self, _: u64) -> OpenLoopback { Box::new(|| Err(-1)) }
}

#[derive(Clone, Debug, PartialEq)]
enum W {
    Aap(Vec<u8>),
    Voice(u8, Vec<u8>),
}

struct FakeSession {
    address: u64,
    name: Mutex<Option<String>>,
    model: Mutex<Option<String>>,
    ready: AtomicBool,
    call_audio: AtomicBool,
    write_ok: AtomicBool,
    closing: AtomicBool,
    writes: Mutex<Vec<W>>,
}

impl FakeSession {
    fn new(model: &str) -> Arc<Self> {
        Arc::new(Self {
            address: PAIR,
            name: Mutex::new(Some("Test Pods".into())),
            model: Mutex::new(Some(model.into())),
            ready: AtomicBool::new(true),
            call_audio: AtomicBool::new(false),
            write_ok: AtomicBool::new(true),
            closing: AtomicBool::new(false),
            writes: Mutex::new(Vec::new()),
        })
    }

    fn writes(&self) -> Vec<W> { lock(&self.writes).clone() }
    fn starts(&self) -> usize { self.writes().iter().filter(|w| **w == W::Aap(START_MICROPHONE.to_vec())).count() }
    fn stops(&self) -> usize { self.writes().iter().filter(|w| **w == W::Aap(STOP_MICROPHONE.to_vec())).count() }
    fn voice(&self, on: bool) -> usize {
        self.writes().iter().filter(|w| **w == W::Voice(VOICE_CONTROL, vec![u8::from(on)])).count()
    }
}

impl MicSession for FakeSession {
    fn address(&self) -> u64 { self.address }
    fn reported_name(&self) -> Option<String> { lock(&self.name).clone() }
    fn model_number(&self) -> Option<String> { lock(&self.model).clone() }
    fn ready(&self) -> bool { self.ready.load(Ordering::SeqCst) }
    fn call_audio(&self) -> bool { self.call_audio.load(Ordering::SeqCst) }
    fn write(&self, packet: &[u8]) -> bool {
        lock(&self.writes).push(W::Aap(packet.to_vec()));
        self.write_ok.load(Ordering::SeqCst)
    }
    fn write_voice(&self, kind: u8, payload: &[u8]) -> bool {
        lock(&self.writes).push(W::Voice(kind, payload.to_vec()));
        self.write_ok.load(Ordering::SeqCst)
    }
    fn closing(&self) -> bool { self.closing.load(Ordering::SeqCst) }
}

#[derive(Clone, Debug, PartialEq)]
enum Out {
    Device(u64, String, bool, bool),
    Pcm(Vec<i16>, i64),
}

#[derive(Default)]
struct FakeOutput {
    opened: AtomicBool,
    log: Mutex<Vec<Out>>,
    callback: Mutex<Option<CaptureCallback>>,
}

impl MicOutput for FakeOutput {
    fn open(&self) { self.opened.store(true, Ordering::SeqCst) }
    fn set_device(&self, address: u64, name: &str, reported: bool, hd_voice: bool) {
        lock(&self.log).push(Out::Device(address, name.into(), reported, hd_voice));
    }
    fn write(&self, pcm: &[i16], position: i64) { lock(&self.log).push(Out::Pcm(pcm.to_vec(), position)) }
}

impl FakeOutput {
    fn pcm(&self) -> Vec<(Vec<i16>, i64)> {
        lock(&self.log).iter().filter_map(|o| if let Out::Pcm(p, at) = o { Some((p.clone(), *at)) } else { None }).collect()
    }
    fn devices(&self) -> Vec<Out> { lock(&self.log).iter().filter(|o| matches!(o, Out::Device(..))).cloned().collect() }
}

#[derive(Default)]
struct FakeJitter {
    log: Mutex<Vec<String>>,
}

impl JitterBuffer for Arc<FakeJitter> {
    fn reset(&self) { lock(&self.log).push("reset".into()) }
    fn push(&self, pcm: &[i16], position: i64) { lock(&self.log).push(format!("push {} at {position}", pcm.len())) }
    fn pull(&self, out: &mut [f32]) { out.fill(1.0) }
}

/// AU [v, ..]: AU samples of v/1000; [0xFF, ..]: rejected; [0, ..]: no samples (decoder delay).
struct FakeDecoder;

impl AuDecoder for FakeDecoder {
    fn decode(&mut self, au: &[u8], output: &mut [f32]) -> i32 {
        match au[0] {
            0xFF => -1,
            0 => 0,
            v => {
                output[..AU].fill(f32::from(v) / 1000.0);
                AU as i32
            }
        }
    }
    fn flush(&mut self) {}
}

/// One unit of AU samples (data[0]/1000) per pushed message; the silent unit once at start.
struct FakeUplink {
    link: VoiceLink,
    pending: Vec<u8>,
    silence: bool,
}

impl Uplink for FakeUplink {
    fn link(&self) -> VoiceLink { self.link }
    fn push(&mut self, data: &[u8]) { self.pending.push(data[0]) }
    fn next(&mut self, output: &mut [f32]) -> usize {
        if self.pending.is_empty() {
            return 0;
        }
        let v = self.pending.remove(0);
        output[..AU].fill(f32::from(v) / 1000.0);
        AU
    }
    fn take_silence(&mut self) -> Option<Vec<u8>> { std::mem::take(&mut self.silence).then(|| vec![0xAA]) }
}

struct Scale(f32);

impl MicStage for Scale {
    fn process(&mut self, frame: &mut [f32]) { frame.iter_mut().for_each(|s| *s *= self.0) }
}

/// Panics on its second frame.
struct Boom(u32);

impl MicStage for Boom {
    fn process(&mut self, _: &mut [f32]) {
        self.0 += 1;
        assert!(self.0 < 2, "stage failed while running");
    }
}

const fn opt(id: &'static str, create: Option<crate::models::catalog::CreateStage>) -> MicOption {
    MicOption { id, name: id, weight: "light", threads: 1, mmacs: 0, latency_ms: 0.0, create }
}

static OPTIONS: [MicOption; 8] = [
    opt("half", Some(|_| Ok(Box::new(Scale(0.5))))),
    opt("double", Some(|_| Ok(Box::new(Scale(2.0))))),
    opt("missing", Some(|_| Err(io::Error::new(io::ErrorKind::NotFound, "model.onnx not found")))),
    opt("nodll", Some(|_| Err(io::Error::new(io::ErrorKind::NotFound, "onnxruntime.dll not found")))),
    opt("panics-loading", Some(|_| panic!("load failed"))),
    opt("boom", Some(|_| Ok(Box::new(Boom(0))))),
    opt("slow", Some(|_| {
        std::thread::sleep(Duration::from_millis(300));
        Ok(Box::new(Scale(0.5)))
    })),
    opt("raw", None),
];

fn test_stages(mode: MicMode, config: &MicConfig) -> (Option<&'static MicOption>, Option<&'static MicOption>) {
    let find = |id: &str| OPTIONS.iter().find(|o| o.id == id);
    (config.models.get(&mode).and_then(|id| find(id)), config.enhancement.as_deref().and_then(find))
}

// ---- harness ----------------------------------------------------------------------------------

struct H {
    p: MicPipeline,
    host: Arc<FakeHost>,
    out: Arc<FakeOutput>,
    clock: Arc<FakeClock>,
    jitter: Arc<FakeJitter>,
}

fn harness() -> H { harness_with(|_| {}, MicConfig { models: Default::default(), ..MicConfig::default() }) }

fn harness_with(tweak: impl FnOnce(&mut Deps), config: MicConfig) -> H {
    let host = Arc::new(FakeHost::default());
    let out = Arc::new(FakeOutput::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let jitter = Arc::new(FakeJitter::default());
    let mut deps = Deps {
        clock: clock.clone(),
        dir: PathBuf::from("."),
        stereo_mic: || Ok(Box::new(FakeDecoder)),
        voice: |link| Ok(Some(Box::new(FakeUplink { link, pending: Vec::new(), silence: true }))),
        downlink: |_, _, _| Ok(None),
        stages: test_stages,
    };
    tweak(&mut deps);
    let o = out.clone();
    let p = MicPipeline::with_deps(
        host.clone(),
        config,
        Box::new(jitter.clone()),
        move |callback| {
            *lock(&o.callback) = Some(callback);
            o as Arc<dyn MicOutput>
        },
        deps,
        true,
    );
    assert!(out.opened.load(Ordering::SeqCst));
    H { p, host, out, clock, jitter }
}

fn settings() -> HostSettings { HostSettings { disable_hands_free: false, ..HostSettings::default() } }

impl H {
    fn inner(&self) -> &Inner { &self.p.inner }

    /// Runs the writer's, the mic thread's and the timers' work due now.
    fn step(&self) {
        let i = self.inner();
        i.run_writes();
        i.run_queue();
        i.fire_timers();
        i.run_writes();
    }

    fn advance(&self, ms: i64) {
        // Fires every timer due on the way, in order.
        let target = self.clock.0.load(Ordering::SeqCst) + ms;
        loop {
            let next = {
                let st = self.inner().lock();
                [st.timer_due, st.poll_due, st.name_due].into_iter().flatten().filter(|&d| d <= target).min()
            };
            match next {
                Some(d) => {
                    self.clock.0.store(d.max(self.clock.0.load(Ordering::SeqCst)), Ordering::SeqCst);
                    self.step();
                }
                None => break,
            }
        }
        self.clock.0.store(target, Ordering::SeqCst);
        self.step();
    }

    fn capture(&self, state: CaptureState) {
        (lock(&self.out.callback).as_ref().unwrap())(state);
        self.step();
    }

    fn attach(&self, s: &Arc<FakeSession>, settings: &HostSettings) {
        self.p.attached(s.clone(), "Windows Name", settings);
        self.step();
    }

    fn event(&self, e: Event) {
        self.p.session_event(PAIR, &e);
        self.step();
    }

    fn audio(&self, records: &[(u32, &[u8])]) { self.event(Event::Packet(&stereo_mic_packet(records))) }

    fn audio_state(&self, bits: u8) {
        let p = [0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0, 0, 0, 0, 0, 0, bits];
        self.event(Event::Packet(&p));
    }

    fn status(&self) -> MicStatus { self.p.status() }
}

fn pcm16(v: u8, gain: f32) -> i16 { to_pcm16(f32::from(v) / 1000.0 * gain) }

// ---- status and START/STOP ---------------------------------------------------------------------

#[test]
fn capture_starts_the_stream_and_the_mic_on_report_makes_it_live() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    assert_eq!(h.status(), MicStatus::NotActive);
    assert_eq!(s.starts(), 0, "nobody listens");
    h.capture(CaptureState::Capturing);
    assert!(h.p.capturing());
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::Starting);
    h.audio_state(0x20);
    assert_eq!(h.status(), MicStatus::Live);
    assert_eq!(h.host.statuses(), [MicStatus::Starting, MicStatus::Live]);
    assert!(h.host.events().contains(&Ev::Capture(true)));
    // Capture stops: STOP, NotActive.
    h.capture(CaptureState::Idle);
    assert_eq!(s.stops(), 1);
    assert_eq!(h.status(), MicStatus::NotActive);
    assert!(h.host.events().contains(&Ev::Capture(false)));
}

#[test]
fn decoded_audio_makes_it_live_and_reaches_the_virtual_mic_and_the_mixer() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    // The mixer's direct source opened.
    #[cfg(windows)]
    crate::mixer::MicFeed::open_direct(&h.p);
    h.audio(&[(1000, &[10, 1, 2]), (1180, &[0xFF]), (1540, &[20])]);
    assert_eq!(h.status(), MicStatus::Live);
    let pcm = h.out.pcm();
    // No stages: each AU is written as decoded, gained and limited. The rejected AU and the one
    // missing after it count as lost: the position skips 2 x 360 samples.
    assert_eq!(pcm.len(), 2);
    assert_eq!(pcm[0], (vec![pcm16(10, MAKE_UP_GAIN); AU], 2000));
    assert_eq!(pcm[1], (vec![pcm16(20, MAKE_UP_GAIN); AU], 2000 + AU as i64 + 720));
    #[cfg(windows)]
    {
        assert_eq!(*lock(&h.jitter.log), ["reset", "push 360 at 2000", "push 360 at 3080"]);
        let mut pulled = [0f32; 4];
        crate::mixer::MicFeed::pull(&h.p, &mut pulled);
        assert_eq!(pulled, [1.0; 4]);
        crate::mixer::MicFeed::close_direct(&h.p);
        crate::mixer::MicFeed::pull(&h.p, &mut pulled);
        assert_eq!(pulled, [0.0; 4]);
    }
}

#[test]
fn audio_while_nobody_listens_is_only_seen_arriving() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &HostSettings { low_latency_mic: true, ..settings() });
    // Low mic latency: streams with nobody listening (the session was ready at attach).
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::NotActive);
    h.clock.0.store(T0 + 50, Ordering::SeqCst);
    h.audio(&[(0, &[10])]);
    assert!(h.out.pcm().is_empty());
    assert_eq!(h.inner().last_audio.load(Ordering::SeqCst), T0 + 50);
    // A capture start re-checks at once; the stream keeps running when it stops.
    h.capture(CaptureState::Capturing);
    assert_eq!(h.status(), MicStatus::Starting);
    h.capture(CaptureState::Idle);
    assert_eq!(s.stops(), 0);
    assert_eq!(h.status(), MicStatus::NotActive);
}

#[test]
fn a_pair_without_the_stereo_mic_is_unsupported() {
    let h = harness();
    let s = FakeSession::new(NO_STEREO);
    h.capture(CaptureState::Capturing);
    h.attach(&s, &settings());
    assert_eq!(h.status(), MicStatus::Unsupported);
    assert_eq!(s.starts(), 0);
    assert_eq!(h.out.devices(), [Out::Device(0, String::new(), false, false)], "no virtual mic");
    // 0x1D names an H2 model: the stream starts.
    *lock(&s.model) = Some(STEREO.into());
    h.event(Event::Changed(Change::IDENTITY));
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::Starting);
    assert_eq!(h.out.devices().last(), Some(&Out::Device(PAIR, "Test Pods".into(), true, false)));
}

#[test]
fn an_unavailable_virtual_mic_is_a_problem() {
    let h = harness();
    h.capture(CaptureState::Unavailable);
    assert_eq!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), None);
    h.capture(CaptureState::Idle);
    assert_eq!(h.status(), MicStatus::NotActive);
}

#[test]
fn capture_without_a_session_is_not_active_until_it_is_ready() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    s.ready.store(false, Ordering::SeqCst);
    h.capture(CaptureState::Capturing);
    assert_eq!(h.status(), MicStatus::NotActive);
    h.attach(&s, &settings());
    assert_eq!(h.status(), MicStatus::Starting);
    assert_eq!(s.starts(), 0, "not ready yet");
    s.ready.store(true, Ordering::SeqCst);
    h.event(Event::Changed(Change::CONNECTION));
    assert_eq!(s.starts(), 1);
    // Events of another pair are ignored.
    h.p.session_event(PAIR + 1, &Event::Packet(&[0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0, 0, 0, 0, 0, 0, 0x20]));
    assert_eq!(h.status(), MicStatus::Starting);
}

#[test]
fn a_failed_start_write_is_m2_unless_the_session_is_closing() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    s.write_ok.store(false, Ordering::SeqCst);
    s.closing.store(true, Ordering::SeqCst);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    assert_eq!(h.status(), MicStatus::Starting);
    s.closing.store(false, Ordering::SeqCst);
    // The stall timer re-sends; that write fails for real.
    h.advance(MIC_ON_REPORT_MS);
    assert_eq!(s.starts(), 2);
    assert_eq!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), Some("M2"));
    s.write_ok.store(true, Ordering::SeqCst);
    h.advance(MIC_ON_REPORT_MS);
    assert_eq!(h.status(), MicStatus::Starting);
    assert_eq!(h.p.fault_code(), None);
}

#[test]
fn a_decoder_that_cannot_load_is_m1_until_the_next_session() {
    let h = harness_with(|d| d.stereo_mic = || Err("avcodec-61.dll not loaded".into()), MicConfig::default());
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    h.audio(&[(0, &[10])]);
    assert_eq!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), Some("M1"));
    h.p.detached(PAIR);
    assert_eq!(h.status(), MicStatus::NotActive);
    assert!(!h.inner().lock().native_failed, "the next session retries");
}

#[test]
fn start_is_resent_without_audio_then_gives_up_with_m5_until_audio_comes() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    assert_eq!(s.starts(), 1);
    // No mic-on report: resent every MIC_ON_REPORT_MS, START_TRIES in all.
    h.advance(MIC_ON_REPORT_MS - 1);
    assert_eq!(s.starts(), 1);
    h.advance(1);
    assert_eq!(s.starts(), 2);
    // Mic reported on: the wait is FIRST_AUDIO_MS.
    h.audio_state(0x20);
    assert_eq!(h.status(), MicStatus::Live);
    h.advance(MIC_ON_REPORT_MS);
    assert_eq!(s.starts(), 2);
    h.advance(FIRST_AUDIO_MS - MIC_ON_REPORT_MS);
    assert_eq!(s.starts(), 3);
    h.advance(FIRST_AUDIO_MS * 2);
    assert_eq!(s.starts(), START_TRIES as usize);
    h.advance(NO_AUDIO_GIVE_UP_MS - 1);
    assert_eq!(h.status(), MicStatus::Live);
    h.advance(1);
    assert_eq!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), Some("M5"));
    assert_eq!(h.inner().lock().timer_due, None, "given up");
    assert_eq!(s.starts(), START_TRIES as usize);
    // Audio comes: Live, and the stall watch is back.
    h.audio(&[(0, &[10])]);
    assert_eq!(h.status(), MicStatus::Live);
    assert_eq!(h.inner().lock().timer_due, Some(h.clock.now_ms() + STALL_AFTER_MS));
}

#[test]
fn a_stalled_stream_is_restarted() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    h.advance(100);
    h.audio(&[(0, &[10])]);
    assert_eq!(h.status(), MicStatus::Live);
    // Silence for less than STALL_AFTER_MS is just quiet.
    h.advance(STALL_AFTER_MS - 1);
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::Live);
    h.advance(1);
    assert_eq!(s.starts(), 2, "stalled {STALL_AFTER_MS} ms");
    assert_eq!(h.status(), MicStatus::Live, "silence never changes the status");
    // Audio again after the re-send, then another stall.
    h.advance(100);
    h.audio(&[(180, &[10])]);
    h.advance(STALL_AFTER_MS - 1);
    assert_eq!(s.starts(), 2);
    h.advance(1);
    assert_eq!(s.starts(), 3);
}

#[test]
fn hands_free_call_audio_stops_the_stream_and_holds_the_next_start() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    h.audio_state(0x20);
    assert_eq!(h.status(), MicStatus::Live);
    // The AirPods report call audio.
    h.audio_state(0x21);
    assert_eq!(s.stops(), 1);
    assert_eq!(h.status(), MicStatus::NotActive);
    assert!(h.p.hands_free_in_use());
    assert!(!h.p.wait_hands_free_ended(Duration::from_millis(1)));
    // Call audio ends within the hold: START only when it ends.
    h.advance(1000);
    h.audio_state(0x20);
    assert!(!h.p.hands_free_in_use());
    assert!(h.p.wait_hands_free_ended(Duration::ZERO));
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::Starting);
    h.advance(HANDS_FREE_HOLD_MS - 1000 - 1);
    assert_eq!(s.starts(), 1);
    h.advance(1);
    assert_eq!(s.starts(), 2);
}

#[test]
fn call_audio_bit_counts_only_while_hands_free_is_on() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &HostSettings { disable_hands_free: true, ..HostSettings::default() });
    h.capture(CaptureState::Capturing);
    h.audio_state(0x21);
    assert!(!h.p.hands_free_in_use());
    assert_eq!(s.stops(), 0);
    // The service's call audio link report counts the same way as the AirPods'.
    h.event(Event::CallAudio(true));
    assert!(h.p.hands_free_in_use());
    assert_eq!(s.stops(), 1);
}

#[test]
fn an_app_on_the_hands_free_mic_blocks_start_and_the_poll_sees_it_close() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.host.hands_free_mic.store(true, Ordering::SeqCst);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    assert_eq!(s.starts(), 0);
    assert_eq!(h.status(), MicStatus::NotActive);
    // The poll sees it closed: START.
    h.host.hands_free_mic.store(false, Ordering::SeqCst);
    h.advance(HANDS_FREE_POLL_MS);
    assert_eq!(s.starts(), 1);
    assert_eq!(h.status(), MicStatus::Starting);
    // Opened while streaming: STOP and hold; closed again within the hold: START when it ends.
    h.host.hands_free_mic.store(true, Ordering::SeqCst);
    h.advance(HANDS_FREE_POLL_MS);
    assert_eq!(s.stops(), 1);
    assert_eq!(h.status(), MicStatus::NotActive);
    h.host.hands_free_mic.store(false, Ordering::SeqCst);
    h.advance(HANDS_FREE_POLL_MS);
    assert_eq!(s.starts(), 1, "held: Windows may take Hands-Free again");
    h.advance(HANDS_FREE_HOLD_MS - HANDS_FREE_POLL_MS - 1);
    assert_eq!(s.starts(), 1);
    h.advance(1);
    assert_eq!(s.starts(), 2);
}

#[test]
fn enabling_hands_free_stops_and_restarts_after_the_hold() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &HostSettings { disable_hands_free: true, ..HostSettings::default() });
    h.capture(CaptureState::Capturing);
    assert_eq!(s.starts(), 1);
    h.p.host_settings_changed(PAIR, &settings());
    h.step();
    assert_eq!(s.stops(), 1);
    assert_eq!(s.starts(), 1);
    h.advance(HANDS_FREE_HOLD_MS);
    assert_eq!(s.starts(), 2);
}

#[test]
fn stop_stream_before_a_detach_and_the_detach_resets() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    assert!(h.p.stop_stream().wait(), "nothing to stop");
    h.capture(CaptureState::Capturing);
    let pending = h.p.stop_stream();
    h.step();
    assert!(pending.wait());
    assert_eq!(s.stops(), 1);
    h.p.detached(PAIR);
    assert_eq!(h.status(), MicStatus::NotActive);
    assert!(h.inner().lock().session.is_none());
}

#[test]
fn the_mixer_listening_streams_the_mic() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.p.set_direct_listener(true);
    h.step();
    assert!(h.p.capturing());
    assert_eq!(s.starts(), 1);
    // An app capturing as well changes nothing.
    h.capture(CaptureState::Capturing);
    assert_eq!(s.starts(), 1);
    h.capture(CaptureState::Idle);
    assert!(h.p.capturing());
    h.p.set_direct_listener(false);
    h.step();
    assert_eq!(s.stops(), 1);
}

#[test]
fn the_windows_name_is_used_only_when_the_airpods_report_none() {
    let h = harness();
    let s = FakeSession::new(STEREO);
    *lock(&s.name) = None;
    h.attach(&s, &settings());
    assert!(h.out.devices().is_empty());
    h.advance(MIC_NAME_WAIT_MS);
    assert_eq!(h.out.devices(), [Out::Device(PAIR, "Windows Name".into(), false, false)]);
    *lock(&s.name) = Some("Reported".into());
    h.event(Event::Changed(Change::IDENTITY));
    assert_eq!(h.out.devices().last(), Some(&Out::Device(PAIR, "Reported".into(), true, false)));
}

// ---- HD voice -----------------------------------------------------------------------------------

fn hd() -> HostSettings { HostSettings { hd_voice: true, ..HostSettings::default() } }

fn link(state: VoiceLinkState) -> IpcVoiceLink { IpcVoiceLink { state, codec: 2, interval: 12, packet_in: 60, packet_out: 60 } }

#[test]
fn hd_voice_runs_the_voice_link_with_0xf1() {
    let h = harness();
    let s = FakeSession::new(NO_STEREO);
    h.attach(&s, &hd());
    assert_eq!(h.out.devices(), [Out::Device(PAIR, "Test Pods".into(), true, true)]);
    h.capture(CaptureState::Capturing);
    assert_eq!(s.voice(true), 1);
    assert_eq!(s.starts(), 0);
    assert_eq!(h.status(), MicStatus::Starting);
    h.event(Event::VoiceLink(link(VoiceLinkState::Up)));
    assert!(s.writes().contains(&W::Voice(VOICE_SILENCE, vec![0xAA])), "the downlink's silent unit");
    h.event(Event::VoiceData(&[10, 0, 0]));
    assert_eq!(h.status(), MicStatus::Live);
    let pcm = h.out.pcm();
    assert_eq!(pcm.len(), 1);
    assert_eq!(pcm[0].1, T0 * 48, "positions start at this PC's clock");
    // 0x58 audio still on its way does not count for HD voice.
    h.capture(CaptureState::Idle);
    assert_eq!(s.voice(false), 1);
}

#[test]
fn a_failed_voice_link_is_m6() {
    let h = harness();
    let s = FakeSession::new(NO_STEREO);
    h.attach(&s, &hd());
    h.capture(CaptureState::Capturing);
    h.event(Event::VoiceLink(link(VoiceLinkState::Failed)));
    assert_eq!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), Some("M6"));
}

#[test]
fn no_hd_voice_audio_is_m6_and_a_stall_restarts_the_link() {
    let h = harness();
    let s = FakeSession::new(NO_STEREO);
    h.attach(&s, &hd());
    h.capture(CaptureState::Capturing);
    h.advance(VOICE_NO_AUDIO_MS - 1);
    assert_eq!(h.status(), MicStatus::Starting);
    assert_eq!(s.voice(true), 1, "not resent while the service sets the link up");
    h.advance(1);
    assert_eq!(h.p.fault_code(), Some("M6"));
    // Audio: Live; then a stall restarts the link with 0xF1 0 and 1.
    h.event(Event::VoiceLink(link(VoiceLinkState::Up)));
    h.event(Event::VoiceData(&[10]));
    assert_eq!(h.status(), MicStatus::Live);
    h.advance(STALL_AFTER_MS);
    assert_eq!(s.voice(false), 1);
    assert_eq!(s.voice(true), 2);
}

#[test]
fn a_voice_decoder_that_cannot_load_is_m1() {
    let h = harness_with(|d| d.voice = |_| Err("no codec".into()), MicConfig::default());
    let s = FakeSession::new(NO_STEREO);
    h.attach(&s, &hd());
    h.capture(CaptureState::Capturing);
    h.event(Event::VoiceLink(link(VoiceLinkState::Up)));
    assert_eq!(h.p.fault_code(), Some("M1"));
}

#[test]
fn switching_hd_voice_on_stops_the_0x58_stream() {
    let h = harness();
    let s = FakeSession::new(NO_STEREO);
    h.attach(&s, &settings());
    assert_eq!(h.status(), MicStatus::Unsupported);
    h.capture(CaptureState::Capturing);
    h.p.host_settings_changed(PAIR, &HostSettings { hd_voice: true, ..settings() });
    h.step();
    assert_eq!(h.status(), MicStatus::Starting);
    assert_eq!(s.voice(true), 0, "held while Windows lets Hands-Free go");
    h.advance(HANDS_FREE_HOLD_MS);
    assert_eq!(s.voice(true), 1);
}

// ---- stages ---------------------------------------------------------------------------------------

fn config(model: &str, enhancement: Option<&str>) -> MicConfig {
    let mut c = MicConfig::default();
    c.models.insert(MicMode::Standard, model.into());
    c.enhancement = enhancement.map(str::to_string);
    c
}

#[test]
fn a_stage_swaps_in_at_a_frame_boundary() {
    let h = harness_with(|_| {}, config("raw", None));
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    assert!(h.host.events().contains(&Ev::Stage(PAIR, MicSlot::Mode, Some("raw".into()), StageLoad::Ready, None)));
    h.capture(CaptureState::Capturing);
    h.audio(&[(0, &[10])]);
    // No stage: written at once.
    assert_eq!(h.out.pcm().len(), 1);
    h.p.mic_config_changed(&config("half", None));
    h.host.wait_stage("half", StageLoad::Loading);
    h.host.wait_stage("half", StageLoad::Ready);
    // With a stage only whole frames go out: 360 waits, 720 gives one frame and keeps 240.
    h.audio(&[(180, &[10])]);
    assert_eq!(h.out.pcm().len(), 1);
    h.audio(&[(360, &[10])]);
    let pcm = h.out.pcm();
    assert_eq!(pcm.len(), 2);
    assert_eq!(pcm[1], (vec![pcm16(10, 0.5 * MAKE_UP_GAIN); FRAME], AU as i64));
    assert_eq!(h.inner().mic.lock().unwrap().fill, 2 * AU - FRAME);
    // The enhancement runs after the gain.
    h.p.mic_config_changed(&config("half", Some("double")));
    h.host.wait_stage("double", StageLoad::Ready);
    h.audio(&[(540, &[10])]);
    let pcm = h.out.pcm();
    assert_eq!(pcm.len(), 3);
    assert_eq!(pcm[2].0[0], pcm16(10, 0.5 * MAKE_UP_GAIN * 2.0));
    assert_eq!(pcm[2].1, (AU + FRAME) as i64, "positions stay contiguous");
}

#[test]
fn a_stage_that_fails_to_load_keeps_the_previous_one() {
    let h = harness_with(|_| {}, config("half", None));
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.host.wait_stage("half", StageLoad::Ready);
    for (id, code) in [("missing", "M4"), ("nodll", "M0"), ("panics-loading", "M0")] {
        h.p.mic_config_changed(&config(id, None));
        assert_eq!(h.host.wait_stage(id, StageLoad::Failed), Ev::Stage(PAIR, MicSlot::Mode, Some(id.into()), StageLoad::Failed, Some(code)));
        assert_eq!(h.inner().lock().model.requested, Some("half"));
    }
    h.capture(CaptureState::Capturing);
    h.audio(&[(0, &[10]), (180, &[10])]);
    assert_eq!(h.out.pcm()[0].0[0], pcm16(10, 0.5 * MAKE_UP_GAIN), "still the previous stage");
}

#[test]
fn a_stage_that_panics_while_running_is_dropped_and_can_be_requested_again() {
    let h = harness_with(|_| {}, config("boom", None));
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.host.wait_stage("boom", StageLoad::Ready);
    h.capture(CaptureState::Capturing);
    // Three frames' worth: the second frame panics.
    h.audio(&[(0, &[10]), (180, &[10]), (360, &[10]), (540, &[10])]);
    assert!(h.host.events().contains(&Ev::Stopped(PAIR)));
    let pcm = h.out.pcm();
    let written: usize = pcm.iter().map(|(p, _)| p.len()).sum();
    assert_eq!(written, 4 * AU, "audio passes through");
    assert!(pcm.iter().all(|(p, _)| p.iter().all(|&s| s == pcm16(10, MAKE_UP_GAIN))));
    assert_eq!(h.inner().lock().model.requested, None);
    h.p.mic_config_changed(&config("boom", None));
    assert_eq!(h.host.events().iter().filter(|e| matches!(e, Ev::Stage(_, _, Some(i), StageLoad::Loading, _) if i == "boom")).count(), 2);
}

#[test]
fn a_detach_drops_a_load_in_flight() {
    let h = harness_with(|_| {}, config("slow", None));
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.host.wait_stage("slow", StageLoad::Loading);
    h.p.detached(PAIR);
    assert_eq!(h.host.wait_stage("slow", StageLoad::Failed), Ev::Stage(0, MicSlot::Mode, Some("slow".into()), StageLoad::Failed, None));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!h.host.events().iter().any(|e| matches!(e, Ev::Stage(_, _, _, StageLoad::Ready, _))));
    assert!(lock(&h.inner().pending[0].0).is_none(), "nothing published");
}

// ---- queue and buffers ----------------------------------------------------------------------------

#[test]
fn queued_audio_older_than_the_backlog_is_dropped() {
    let mut q = WorkQueue::default();
    q.push(Work::StereoMic { data: vec![1], tick: 0 }, MAX_BACKLOG_MS);
    q.push(Work::StereoMic { data: vec![2], tick: 100 }, MAX_BACKLOG_MS);
    q.push(Work::StereoMic { data: vec![3], tick: MAX_BACKLOG_MS }, MAX_BACKLOG_MS);
    assert_eq!(q.items.len(), 3);
    q.push(Work::Voice { data: vec![4], tick: MAX_BACKLOG_MS + 101 }, MAX_BACKLOG_MS);
    assert_eq!(q.items.len(), 2);
    assert_eq!(q.dropped, 2);
    assert_eq!(q.pool.len(), 2, "buffers are reused");
    // A voice link report stops the dropping.
    let link = link(VoiceLinkState::Up);
    let mut q = WorkQueue::default();
    q.push(Work::VoiceLink { link, tick: 0 }, MAX_BACKLOG_MS);
    q.push(Work::StereoMic { data: vec![1], tick: 1000 }, MAX_BACKLOG_MS);
    assert_eq!(q.items.len(), 2);
}

#[test]
fn the_pcm_buffer_holds_a_partial_frame_plus_the_largest_unit() {
    // Emit leaves less than a frame; the next decode appends at most one unit.
    const { assert!(PCM_CAPACITY >= FRAME - 1 + MAX_UNIT_SAMPLES) };
    // The stereo mic's 480-sample AUs at 64 kHz resample to 360 at 48 kHz.
    const { assert!(PCM_CAPACITY >= FRAME - 1 + 480) };
    // A whole buffer fits one PCM message to the service.
    const { assert!(PCM_CAPACITY <= crate::virtual_mic::MAX_PCM_SAMPLES) };
    assert_eq!(HEADER_LENGTH, 22);
    assert_eq!(FRAME_BUDGET, Duration::from_millis(10));
    assert_eq!(VOICE_NO_AUDIO_MS, 10_000);
}

// ---- real DLLs ----------------------------------------------------------------------------------

#[test]
#[ignore = "needs the FFmpeg DLLs of the C# build"]
fn the_real_decoder_loads_and_rejects_garbage_without_harm() {
    crate::codec::ffmpeg::load(Some(&crate::codec::ffmpeg::test_dir())).unwrap();
    let h = harness_with(|d| d.stereo_mic = Deps::production(PathBuf::new()).stereo_mic, MicConfig::default());
    let s = FakeSession::new(STEREO);
    h.attach(&s, &settings());
    h.capture(CaptureState::Capturing);
    // Random bytes are no AAC-ELD: rejected, counted as lost, the decoder flushed after 8.
    let au = [0x5A_u8; 40];
    for i in 0..20u32 {
        h.audio(&[(i * 180, &au)]);
    }
    assert!(h.inner().mic.lock().unwrap().decoder.is_some(), "the real FFmpeg AAC-ELD decoder");
    assert!(!h.inner().lock().native_failed);
    assert_ne!(h.status(), MicStatus::Problem);
    assert_eq!(h.p.fault_code(), None);
    assert!(h.out.pcm().iter().all(|(p, _)| p.len() <= PCM_CAPACITY));
}
