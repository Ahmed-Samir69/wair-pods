//! The session against a fake pair: a transport that answers writes the way AirPods do, and an
//! in-memory store.

use std::sync::Mutex;

use wair_ipc::aap::FromService;

use super::*;
use crate::testing::*;

const ADDRESS: u64 = 0x00AA_BBCC_DDEE;
const FAST: Timings = Timings { scale: 0.01 };
#[derive(Default)]
struct Stored {
    model_number: Option<String>,
    capabilities: Capabilities,
    pod_settings: PodSettings,
    ear_detection: Option<bool>,
    mic_side: MicSide,
    allow_off: Option<bool>,
    stem_modes: Option<StemModes>,
    heart_rate: bool,
    keys: Option<ProximityKeys>,
    saves: Vec<&'static str>,
}

#[derive(Default)]
struct FakeStore(Mutex<Stored>);

impl FakeStore {
    fn with(model: &str, f: impl FnOnce(&mut Stored)) -> Arc<Self> {
        let mut s = Stored { model_number: Some(model.into()), ..Stored::default() };
        f(&mut s);
        Arc::new(Self(Mutex::new(s)))
    }

    fn get(&self) -> MutexGuard<'_, Stored> { lock(&self.0) }

    fn saved(&self, what: &'static str) -> bool { self.get().saves.contains(&what) }
}

impl Persist for FakeStore {
    fn capabilities(&self, _: u64) -> Capabilities { self.get().capabilities }
    fn pod_settings(&self, _: u64) -> PodSettings { self.get().pod_settings.clone() }
    fn model_number(&self, _: u64) -> Option<String> { self.get().model_number.clone() }
    fn ear_detection(&self, _: u64) -> bool { self.get().ear_detection.unwrap_or(true) }
    fn mic_side(&self, _: u64) -> MicSide { self.get().mic_side }
    fn allow_off(&self, _: u64) -> bool { self.get().allow_off.unwrap_or(false) }
    fn stem_modes(&self, _: u64) -> StemModes { self.get().stem_modes.unwrap_or(StemModes::DEFAULT) }
    fn heart_rate(&self, _: u64) -> bool { self.get().heart_rate }

    fn set_heart_rate(&self, _: u64, on: bool) -> io::Result<()> {
        let mut s = self.get();
        s.heart_rate = on;
        s.saves.push("heart rate");
        Ok(())
    }

    fn set_ear_detection(&self, _: u64, on: bool) -> io::Result<()> {
        let mut s = self.get();
        s.ear_detection = Some(on);
        s.saves.push("ear detection");
        Ok(())
    }

    fn set_mic_side(&self, _: u64, side: MicSide) -> io::Result<()> {
        let mut s = self.get();
        s.mic_side = side;
        s.saves.push("mic side");
        Ok(())
    }

    fn set_allow_off(&self, _: u64, on: bool) -> io::Result<()> {
        let mut s = self.get();
        s.allow_off = Some(on);
        s.saves.push("allow off");
        Ok(())
    }

    fn set_stem_modes(&self, _: u64, modes: StemModes) -> io::Result<()> {
        let mut s = self.get();
        s.stem_modes = Some(modes);
        s.saves.push("stem modes");
        Ok(())
    }

    fn set_pod_settings(&self, _: u64, settings: PodSettings) -> io::Result<()> {
        let mut s = self.get();
        s.pod_settings = settings;
        s.saves.push("pod settings");
        Ok(())
    }

    fn set_capabilities(&self, _: u64, capabilities: Capabilities) -> io::Result<()> {
        let mut s = self.get();
        s.capabilities = capabilities;
        s.saves.push("capabilities");
        Ok(())
    }

    fn set_keys(&self, _: u64, keys: ProximityKeys) -> io::Result<bool> {
        let mut s = self.get();
        let new = s.keys.as_ref() != Some(&keys);
        s.keys = Some(keys);
        s.saves.push("keys");
        Ok(new)
    }
}

/// What the listener saw, owned.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Changed(Change),
    Packet(Vec<u8>),
    CallAudio(bool),
    Ended(SessionEnd),
    Other,
}

struct Rig {
    pair: Arc<FakePair>,
    store: Arc<FakeStore>,
    seen: Arc<Mutex<Vec<Seen>>>,
    session: Session,
}

impl Rig {
    fn start(reply: Reply, store: Arc<FakeStore>) -> Rig { Self::start_with(reply, store, None) }

    fn start_with(reply: Reply, store: Arc<FakeStore>, carry_over: Option<DeviceState>) -> Rig {
        let pair = FakePair::new(reply);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let options = SessionOptions { address: ADDRESS, product_id: 0, carry_over, timings: FAST };
        let session = Session::start(options, pair.clone(), store.clone(), move |e| {
            lock(&log).push(match e {
                Event::Changed(c) => Seen::Changed(c),
                Event::Packet(p) => Seen::Packet(p.to_vec()),
                Event::CallAudio(on) => Seen::CallAudio(on),
                Event::Ended(end) => Seen::Ended(end),
                Event::VoiceLink(_) | Event::VoiceData(_) => Seen::Other,
            })
        });
        Rig { pair, store, seen, session }
    }

    fn seen(&self) -> Vec<Seen> { lock(&self.seen).clone() }

    fn changed(&self, c: Change) -> bool { self.seen().iter().any(|s| matches!(s, Seen::Changed(x) if x.contains(c))) }

    /// Attached: Ready, initial report over, keys requested.
    fn attached(&self) {
        eventually("attach", || {
            self.session.state().initial_report_done() && self.pair.written().contains(&aap::REQUEST_KEYS.to_vec())
        });
    }
}

#[test]
fn attaches_and_writes_the_stored_settings() {
    let store = FakeStore::with("A3048", |s| {
        s.ear_detection = Some(false);
        s.mic_side = MicSide::Left;
        s.allow_off = Some(false);
        s.stem_modes = Some(StemModes(StemModes::OFF | StemModes::NOISE_CANCELLATION | StemModes::TRANSPARENCY));
    });
    let rig = Rig::start(airpods(), store);
    rig.attached();
    eventually("keys saved", || rig.store.saved("keys") && rig.changed(Change::KEYS));

    let w = rig.pair.written();
    assert_eq!(w[0], aap::HANDSHAKE);
    assert_eq!(w[1], aap::FEATURE_FLAGS);
    assert_eq!(w[2], aap::request_notifications(false));
    assert_eq!(*w.last().unwrap(), aap::REQUEST_KEYS);
    // Allow Off is stored off, so Off leaves the stem cycle before it is written.
    assert_eq!(
        rig.pair.settings_written(),
        [(setting::ALLOW_OFF, 0x02), (setting::STEM_MODES, 0x06), (setting::EAR_DETECTION, 0x02), (setting::MIC_SIDE, 0x02)]
    );
    eventually("stem modes saved", || rig.store.get().stem_modes == Some(StemModes(0x06)));
    assert!(rig.changed(Change::STEM_MODES));

    let st = rig.session.state();
    assert_eq!(st.status, SessionStatus::Ready);
    assert_eq!(st.listening_mode(), Some(ListeningMode::NoiseCancellation));
    assert_eq!(st.ear_detection(), Some(false));
    assert_eq!(st.mic_side(), Some(MicSide::Left));
    assert_eq!(st.right_battery().percent, Some(90));
    drop(st);
    assert_eq!(rig.store.get().keys, Some(ProximityKeys { irk: IRK, enc_key: ENC_KEY }));
    eventually("capabilities saved", || rig.store.get().capabilities.has(Capabilities::CONVERSATION_AWARENESS));
    eventually("pod settings saved", || rig.store.saved("pod settings"));
    assert!(rig.changed(Change::INITIAL_REPORT));

    // Every inbound packet reaches the listener before it is parsed.
    assert!(rig.seen().contains(&Seen::Packet(keys_reply())));
    assert_eq!(rig.session.close(), SessionEnd::Closed);
    assert_eq!(rig.seen().last(), Some(&Seen::Ended(SessionEnd::Closed)));
    assert!(!rig.session.write(&aap::REQUEST_KEYS));
}

#[test]
fn no_reply_to_the_handshake_closes_the_session() {
    let rig = Rig::start(Box::new(|_| vec![]), FakeStore::with("A3048", |_| {}));
    assert_eq!(rig.session.wait(), SessionEnd::NoInitialReport);
    assert_eq!(rig.session.state().status, SessionStatus::NoResponse);
    assert_eq!(rig.pair.written(), [aap::HANDSHAKE.to_vec()]);
    assert_eq!(rig.seen().last(), Some(&Seen::Ended(SessionEnd::NoInitialReport)));
}

#[test]
fn no_settings_report_closes_the_session() {
    // Answers the handshake, never reports a 0x09 setting.
    let reply: Reply = Box::new(|m| if m == aap::HANDSHAKE { vec![data(&packet(0x06, &[0x00, 0x00]))] } else { vec![] });
    let rig = Rig::start(reply, FakeStore::with("A3048", |_| {}));
    assert_eq!(rig.session.wait(), SessionEnd::NoInitialReport);
    assert!(!rig.session.state().initial_report_done());
}

#[test]
fn the_service_ending_the_channel() {
    for (error, end) in [(1167, SessionEnd::LinkLost), (0, SessionEnd::Failed), (121, SessionEnd::Failed)] {
        let reply: Reply = Box::new(move |m| if m == aap::HANDSHAKE { vec![FromService::Ended(error).encode()] } else { vec![] });
        let rig = Rig::start(reply, FakeStore::with("A3048", |_| {}));
        assert_eq!(rig.session.wait(), end);
        assert_eq!(rig.session.close(), end);
    }
}

#[test]
fn call_audio_and_unknown_messages() {
    let rig = Rig::start(airpods(), FakeStore::with("A3048", |_| {}));
    rig.attached();
    rig.pair.send(vec![0x77, 1, 2]);
    rig.pair.send(FromService::CallAudio(true).encode());
    eventually("call audio", || rig.session.call_audio());
    assert!(rig.seen().contains(&Seen::CallAudio(true)));
    // A short ENDED message still ends the session.
    rig.pair.send(vec![0x01]);
    assert_eq!(rig.session.wait(), SessionEnd::Failed);
}

#[test]
fn listening_mode_is_shown_at_once() {
    let store = FakeStore::with("A3048", |_| {});
    let rig = Rig::start(airpods(), store);
    rig.attached();
    assert!(rig.session.set_listening_mode(ListeningMode::Transparency));
    assert_eq!(rig.session.state().listening_mode(), Some(ListeningMode::Transparency));
    // A late echo of the mode shown before does not bring it back while the request is pending.
    rig.pair.send(data(&set(setting::LISTENING_MODE, 2)));
    rig.pair.send(data(&set(setting::LISTENING_MODE, 3)));
    eventually("echo", || rig.session.state().listening_mode() == Some(ListeningMode::Transparency));
    assert!(rig.pair.settings_written().contains(&(setting::LISTENING_MODE, 3)));
    eventually("pod settings follow", || rig.store.get().pod_settings.listening_mode == Some(ListeningMode::Transparency as u8));
}

#[test]
fn turning_allow_off_off_moves_off_out_of_the_cycle() {
    let store = FakeStore::with("A3048", |s| {
        s.allow_off = Some(true);
        s.stem_modes = Some(StemModes(StemModes::OFF | StemModes::NOISE_CANCELLATION));
    });
    let rig = Rig::start(airpods(), store);
    rig.attached();
    assert!(rig.pair.settings_written().contains(&(setting::STEM_MODES, 0x03)));
    assert!(rig.session.set_listening_mode(ListeningMode::Off));
    let before = rig.pair.settings_written().len();
    assert_eq!(rig.session.set_allow_off(false), Ok(true));
    // Off and Noise Cancellation: Off leaves, Transparency joins; the Off mode moves to Transparency.
    assert_eq!(
        rig.pair.settings_written()[before..],
        [(setting::ALLOW_OFF, 0x02), (setting::STEM_MODES, 0x06), (setting::LISTENING_MODE, 0x03)]
    );
    assert_eq!(rig.session.state().listening_mode(), Some(ListeningMode::Transparency));
    let s = rig.store.get();
    assert_eq!(s.stem_modes, Some(StemModes(0x06)));
    drop(s);
    eventually("allow off saved", || rig.store.get().allow_off == Some(false));
}

#[test]
fn stored_adaptive_is_dropped_for_a_pair_without_it() {
    let store = FakeStore::with("A2084", |s| s.stem_modes = Some(StemModes(StemModes::NOISE_CANCELLATION | StemModes::ADAPTIVE)));
    let rig = Rig::start(airpods(), store);
    rig.attached();
    assert!(rig.pair.settings_written().contains(&(setting::STEM_MODES, StemModes::DEFAULT.0)));
    // Not stored: the pair may be swapped for one with Adaptive.
    assert!(!rig.store.saved("stem modes"));
    assert_eq!(
        rig.session.set_stem_modes(StemModes(StemModes::NOISE_CANCELLATION | StemModes::ADAPTIVE)),
        Err(CommandError::Unsupported("this pair has no Adaptive listening mode"))
    );
    assert_eq!(rig.session.set_stem_modes(StemModes(StemModes::OFF)), Err(CommandError::Invalid("pick at least two of Off, Noise Cancellation, Transparency and Adaptive")));
    assert_eq!(rig.session.set_stem_modes(StemModes(StemModes::OFF | StemModes::TRANSPARENCY)), Ok(true));
    assert_eq!(rig.store.get().stem_modes, Some(StemModes(0x05)));
}

#[test]
fn commands_a_pair_cannot_take() {
    // AirPods 2 report no listening mode, so no stem cycle is written on attach.
    let reply: Reply = Box::new(|m| {
        if m.get(4) == Some(&0x0F) { vec![data(&set(setting::EAR_DETECTION, 0x01))] } else { (airpods())(m) }
    });
    let rig = Rig::start(reply, FakeStore::with("A2032", |_| {}));
    rig.attached();
    assert!(!rig.pair.settings_written().iter().any(|(id, _)| *id == setting::STEM_MODES || *id == setting::ALLOW_OFF));
    assert!(matches!(rig.session.set_stem_modes(StemModes::DEFAULT), Err(CommandError::Unsupported(_))));
    assert!(matches!(rig.session.set_allow_off(true), Err(CommandError::Unsupported(_))));
    assert!(matches!(rig.session.set_heart_rate(true), Err(CommandError::Unsupported(_))));
    assert!(matches!(rig.session.set_hearing_aid(true), Err(CommandError::Unsupported(_))));
    assert!(matches!(rig.session.set_tone_volume(101), Err(CommandError::Invalid(_))));
    assert!(matches!(rig.session.set_press_speed(3), Err(CommandError::Invalid(_))));
    assert!(matches!(rig.session.set_hold_duration(3), Err(CommandError::Invalid(_))));
    assert_eq!(rig.session.set_tone_volume(60), Ok(true));
    assert_eq!(rig.session.state().tone_volume(), Some(60));
}

#[test]
fn settings_the_pair_reports_are_stored() {
    let rig = Rig::start(airpods(), FakeStore::with("A3048", |_| {}));
    rig.attached();
    rig.pair.send(data(&set(setting::EAR_DETECTION, 0x02)));
    rig.pair.send(data(&set(setting::MIC_SIDE, 0x01)));
    eventually("stored", || {
        let s = rig.store.get();
        s.ear_detection == Some(false) && s.mic_side == MicSide::Right
    });
    assert!(rig.session.set_ear_detection(true));
    eventually("ear detection on", || rig.store.get().ear_detection == Some(true));
}

#[test]
fn hearing_assist_follows_its_modes() {
    let reply: Reply = Box::new(|m| {
        let mut r = (airpods())(m);
        if m.get(4) == Some(&0x0F) {
            // Hearing Aid set up but off, Hearing Assist off.
            r.push(data(&aap::setting(setting::HEARING_AID, 0x01, 0x02)));
            r.push(data(&set(setting::HEARING_ASSIST, 0x02)));
        }
        r
    });
    let rig = Rig::start(reply, FakeStore::with("A3048", |_| {}));
    rig.attached();
    let before = rig.pair.settings_written().len();
    assert_eq!(rig.session.set_hearing_aid(true), Ok(true));
    // On: the mode first, then 0x33.
    assert_eq!(rig.pair.settings_written()[before..], [(setting::HEARING_AID, 0x01), (setting::HEARING_ASSIST, 0x01)]);
    assert!(rig.session.state().hearing_aid_enabled());
    // Media Assist was never reported.
    assert!(matches!(rig.session.set_media_assist_calls(true), Err(CommandError::Unsupported(_))));
    let before = rig.pair.settings_written().len();
    assert_eq!(rig.session.set_hearing_aid(false), Ok(true));
    // Off: 0x33 first.
    assert_eq!(rig.pair.settings_written()[before..], [(setting::HEARING_ASSIST, 0x02), (setting::HEARING_AID, 0x01)]);
    assert_eq!(rig.session.state().hearing_assist(), Some(false));
}

#[test]
fn heart_rate_without_a_reading_gives_up() {
    // Heart rate ran in the session this one replaces, which also had batteries.
    let mut previous = DeviceState::new(Capabilities(0), Capabilities(0), PodSettings::default());
    previous.heart_rate = HeartRateStatus::Streaming;
    previous.set_battery(aap::component::LEFT, crate::device::Battery::new(Some(40), crate::device::BatteryStatus::Discharging));
    let rig = Rig::start_with(Box::new(|m| if m == aap::HANDSHAKE { vec![data(&set(setting::LISTENING_MODE, 2))] } else { (airpods())(m) }), FakeStore::with("A3063", |_| {}), Some(previous));
    // Until this session reports batteries the replaced one's are shown.
    eventually("ready", || rig.session.state().status == SessionStatus::Ready);
    assert_eq!(rig.session.state().battery_source().left_battery().percent, Some(40));
    rig.attached();
    eventually("no reading", || rig.session.state().heart_rate == HeartRateStatus::NoReading);
    let starts = rig.pair.written().iter().filter(|p| **p == aap::HEART_RATE_POWER_ON).count();
    // Then it tries again later, while heart rate stays on.
    assert!(starts >= HEART_RATE_ATTEMPTS);
    assert_eq!(rig.session.set_heart_rate(false), Ok(true));
    assert_eq!(rig.session.state().heart_rate, HeartRateStatus::Off);
    let w = rig.pair.written();
    let stops: Vec<_> = w.iter().rev().take(2).collect();
    assert!(stops.iter().all(|p| p.len() == 29 && p[25..] == [0, 0, 0, 0]));
    assert_eq!((stops[1][19], stops[0][19]), (aap::HEART_RATE_SERVICE, aap::HEART_RATE_LEGACY_SERVICE));
}

/// Issue #53: the pair ends the stream when the buds leave the ears; it is requested again.
#[test]
fn a_stream_that_goes_quiet_is_requested_again() {
    let rig = Rig::start(airpods(), FakeStore::with("A3063", |_| {}));
    rig.attached();
    let power_ons = || rig.pair.written().iter().filter(|p| **p == aap::HEART_RATE_POWER_ON).count();
    assert_eq!(rig.session.set_heart_rate(true), Ok(true));
    eventually("first start", || power_ons() == 1);
    rig.pair.send(data(&heart_rate_frame(70, 0x90, 1)));
    eventually("streaming", || rig.session.state().heart_rate == HeartRateStatus::Streaming);
    // Readings keep it streaming without a new request.
    for _ in 0..4 {
        std::thread::sleep(FAST.ms(HEART_RATE_STALE_MS / 2));
        rig.pair.send(data(&heart_rate_frame(71, 0x90, 1)));
    }
    assert_eq!(power_ons(), 1);
    // Quiet: the reading is cleared and the stream requested again.
    eventually("restart", || power_ons() == 2);
    let s = rig.session.state();
    assert_eq!((s.heart_rate, s.heart_rate_bpm), (HeartRateStatus::Starting, None));
    drop(s);
    rig.pair.send(data(&heart_rate_frame(68, 0x90, 1)));
    eventually("streaming again", || rig.session.state().heart_rate_bpm == Some(68));
    assert_eq!(rig.session.state().heart_rate, HeartRateStatus::Streaming);
    assert_eq!(rig.session.set_heart_rate(false), Ok(true));
}

/// Issue #34: the switch is remembered and heart rate starts again on the next attach.
#[test]
fn the_heart_rate_switch_is_remembered() {
    let store = FakeStore::with("A3063", |_| {});
    let rig = Rig::start(airpods(), store.clone());
    rig.attached();
    assert_eq!(rig.session.set_heart_rate(true), Ok(true));
    assert!(store.get().heart_rate);
    rig.session.close();

    let rig = Rig::start(airpods(), store.clone());
    eventually("resumed", || rig.pair.written().contains(&aap::HEART_RATE_POWER_ON.to_vec()));
    assert_eq!(rig.session.set_heart_rate(false), Ok(true));
    assert!(!store.get().heart_rate);
}

#[test]
fn no_heart_rate_thread_starts_after_close() {
    let rig = Rig::start(airpods(), FakeStore::with("A3063", |_| {}));
    rig.attached();
    rig.session.close();
    assert_eq!(rig.session.set_heart_rate(true), Ok(false));
    assert!(lock(&rig.session.inner.heart_rate).is_none());
}

#[test]
fn a_stop_ends_a_running_start() {
    let rig = Rig::start(airpods(), FakeStore::with("A3063", |_| {}));
    rig.attached();
    assert_eq!(rig.session.set_heart_rate(true), Ok(true));
    assert_eq!(rig.session.state().heart_rate, HeartRateStatus::Starting);
    assert_eq!(rig.session.set_heart_rate(false), Ok(true));
    let s = rig.session.state();
    assert_eq!(s.heart_rate, HeartRateStatus::Off);
    drop(s);
    // The stopped start writes nothing more.
    let count = rig.pair.written().len();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.pair.written().len(), count);
}

#[test]
fn without_off_keeps_two_modes() {
    assert_eq!(without_off(StemModes(0x07)), StemModes(0x06));
    assert_eq!(without_off(StemModes(0x03)), StemModes(0x06));
    assert_eq!(without_off(StemModes(0x05)), StemModes(0x06));
    assert_eq!(without_off(StemModes(0x09)), StemModes(0x0C));
    assert_eq!(without_off(StemModes(0x0E)), StemModes(0x0E));
}
