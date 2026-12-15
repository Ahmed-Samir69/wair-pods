//! The app's core (`wair_win::runtime`) as the interface sees it: snapshots of the pairs, the
//! attached session, the nearby offers and the case popup, and the user's commands.
//!
//! Core events arrive on many threads, often from inside the core's own locks, so they only mark
//! the snapshot dirty; one thread builds it 40 ms later and hands it to the windows. Commands that
//! block (connect, disconnect, AAP writes) run on their own threads.
//!
//! The audio helpers ([`crate::audio`]: mic pipeline, mixer, ear pause, ducking, low-latency
//! keep-alive) are created before the connection manager starts and fed its attach, detach, device
//! and session events, as `Program.cs` wires them; they stop with the core.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use wair_core::connection::{IdleReason, ManagerEvent};
use wair_core::device::{Battery, EarStatus, ListeningMode};
use wair_core::models::{self, AirPodsModel};
use wair_core::nearby::{CaseAdvertisement, NearbyEvent, NearbyOffer, OfferState};
use wair_core::profile::Profile;
use wair_audio::mixer::{MixerFlow, MixerState};
use wair_audio::pipeline::MicStatus;
use wair_core::session::{Event, Session, Timings};
use wair_core::settings::{Capabilities, HostSettings, MicConfig, MicMode, MicSide, SettingsStore};
use wair_win::runtime::{AppEvent, Connected, Runtime};

use crate::audio::{Media, MicLoading};
use crate::case_popup::CasePopup;

/// How a pair stands, for its status line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conn {
    Connected,
    /// The user's Connect is under way.
    Connecting,
    /// The link is up and the manager is (re)trying to attach.
    Reconnecting,
    NotConnected,
    /// Seen nearby while connected to another device.
    Elsewhere,
    /// Every attach failed with the link up.
    AttachFailed,
}

#[derive(Clone, Debug)]
pub struct Pair {
    pub address: u64,
    pub name: String,
    pub model: &'static AirPodsModel,
    pub conn: Conn,
    /// Windows' Hands-Free is turned off for the pair (`HostSettings.disable_hands_free`).
    pub hands_free_off: bool,
    /// The pair can send its microphone in stereo, so it has one with Hands-Free off.
    pub stereo_mic: bool,
    /// `HostSettings.low_latency`: Windows' sound stream to the pair is kept running.
    pub low_latency: bool,
    /// `HostSettings.duck_percent`: media volume during a conversation, in percent (10 to 90).
    pub duck_percent: i32,
    /// `HostSettings.low_latency_mic`: the mic streams all the time.
    pub low_latency_mic: bool,
    /// `HostSettings.mic_mode`, as saved (the mic config may have turned it off).
    pub mic_mode: MicMode,
    /// `HostSettings.hd_voice`, as saved; it applies only to a pair without the stereo mic.
    pub hd_voice: bool,
}

impl Pair {
    /// HD voice is offered: the pair has no stereo mic stream.
    pub fn hd_voice_offered(&self) -> bool { !self.stereo_mic }

    /// HD voice runs for the pair: offered and turned on.
    pub fn hd_voice_on(&self) -> bool { self.hd_voice_offered() && self.hd_voice }

    /// The pair's mic comes through wair-pods: its stereo stream, or HD voice.
    pub fn mic_processed(&self) -> bool { self.stereo_mic || self.hd_voice_on() }
}

/// The mic pipeline and the mic settings (`TrayApp.SendMic`, the `micStage` messages).
#[derive(Clone, Debug)]
pub struct MicView {
    pub status: MicStatus,
    /// A Problem's cause ("M1", "M2", "M5", "M6").
    pub fault: Option<&'static str>,
    pub config: MicConfig,
    pub loading: MicLoading,
}

impl Default for MicView {
    fn default() -> Self { Self { status: MicStatus::NotActive, fault: None, config: MicConfig::default(), loading: MicLoading::default() } }
}

/// One endpoint on the Mixer page.
#[derive(Clone, Debug, PartialEq)]
pub struct MixerItem {
    pub id: String,
    pub name: String,
    pub input: bool,
    pub state: MixerState,
    /// Ticked: it plays in the AirPods while the mixer is on.
    pub on: bool,
    /// Percent, 0 to 100.
    pub volume: i32,
}

/// The Mixer page: Windows' endpoints with their picks and volumes, and the page's switches.
#[derive(Clone, Debug, Default)]
pub struct MixerView {
    /// The engine runs; without it only the list and the settings work.
    pub available: bool,
    pub enabled: bool,
    pub hide_disconnected: bool,
    pub hide_disabled: bool,
    /// Inputs first, then outputs; in each, active endpoints first, then by name.
    pub devices: Vec<MixerItem>,
}

/// The app's own settings.
#[derive(Clone, Debug, Default)]
pub struct Prefs {
    /// The case card for a pair connected here.
    pub case_popup: bool,
    /// The battery percentage in the tray icon.
    pub tray_percent: bool,
    /// Connect a pair whose case opens nearby.
    pub connect_on_open: bool,
    /// The heart-rate overlay (defaults while the file has none).
    pub heart_overlay: wair_core::settings::HeartOverlay,
    /// "system" or a locale code.
    pub language: String,
    /// "Start with Windows".
    pub startup: bool,
    /// The welcome page shows until its terms are accepted.
    pub first_run: bool,
    /// "auto", "light" or "dark".
    pub theme: String,
}

/// The attached pair's state.
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub caps: Capabilities,
    pub listening_mode: Option<ListeningMode>,
    pub left: Battery,
    pub right: Battery,
    pub case: Battery,
    pub headphone: Battery,
    /// Both buds sit in the case, so the tray shows the case's battery.
    pub buds_in_case: bool,
    /// Each bud is in an ear; `None` while unknown (and for over-ear models).
    pub left_in_ear: Option<bool>,
    pub right_in_ear: Option<bool>,
    /// The last heart-rate reading while it streams.
    pub heart_rate: Option<u8>,
    /// Heart rate is switched on (starting, streaming or waiting for a reading).
    pub heart_rate_on: bool,
    pub ear_detection: Option<bool>,
    pub conversation_awareness: Option<bool>,
    pub personalized_volume: Option<bool>,
    pub one_bud_anc: Option<bool>,
    pub allow_off: Option<bool>,
    pub mic_side: Option<MicSide>,
    /// 0 default, 1 slower, 2 slowest.
    pub press_speed: Option<u8>,
    /// 0 default, 1 shorter, 2 shortest.
    pub hold_duration: Option<u8>,
    /// Percent, 15 to 100.
    pub tone_volume: Option<u8>,
    /// [`wair_core::settings::StemModes`] bits.
    pub stem_modes: Option<u8>,
    /// Hearing set up on an iPhone or iPad; `None` until the AirPods say.
    pub hearing_aid_enrolled: Option<bool>,
    pub hearing_aid_enabled: bool,
    pub media_assist_media: Option<bool>,
    pub media_assist_calls: Option<bool>,
}

/// Issue #29: once Windows has set the pair's audio up, logs whether its speaker endpoint opens;
/// a stored format that differs from the link's leaves it silent. Logged only, for now.
fn check_render_format(address: u64) {
    let started = thread::Builder::new().name("render-format".into()).spawn(move || {
        thread::sleep(Duration::from_secs(8));
        let mac = wair_core::mac::format(address);
        match wair_win::audio::check_render_format(address) {
            Ok(wair_win::audio::RenderFormat::Mismatch { rate, link_rates }) => log::warn!(
                "audio {mac}: the speaker endpoint does not open at its stored {rate} Hz (AUDCLNT_E_UNSUPPORTED_FORMAT); it takes {link_rates:?} Hz.                  Setting its format in Sound settings to that rate brings the sound back (issue #29)"
            ),
            Ok(found) => log::info!("audio {mac}: speaker endpoint {found:?}"),
            Err(e) => log::info!("audio {mac}: speaker endpoint not checked: {e}"),
        }
    });
    if let Err(e) = started {
        log::warn!("render-format: no thread: {e}");
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub pairs: Vec<Pair>,
    pub attached: Option<u64>,
    pub live: Option<Live>,
    pub offers: Vec<NearbyOffer>,
    /// The case popup: the pair's last advert and the presentation number.
    pub case: Option<(CaseAdvertisement, u64)>,
    pub prefs: Prefs,
    pub mixer: MixerView,
    pub mic: MicView,
}

impl Snapshot {
    pub fn pair(&self, address: u64) -> Option<&Pair> { self.pairs.iter().find(|p| p.address == address) }
}

/// A command's failure the interface tells the user about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toast {
    ConnectFailed,
    /// The link closed right after it came up.
    ConnectDropped,
    BluetoothOff,
    DisconnectFailed,
    NoResponse,
    /// Windows refused the low-latency keep-alive's sound.
    LowLatencyFailed,
    /// The mic became a Problem while an app captures; its fault code.
    MicFailed(Option<&'static str>),
    /// A mic model or enhancement failed to load ("M4" file missing or damaged, "M0").
    MicModelFailed(Option<&'static str>),
    /// A running mic stage failed and was dropped (M3).
    MicModeStopped,
}

type Sink = Box<dyn Fn(&Snapshot) + Send + Sync>;
type ToastSink = Box<dyn Fn(Toast, u64) + Send + Sync>;

#[derive(Default)]
struct Dirty {
    dirty: bool,
    stopped: bool,
}

pub struct Core {
    profile: Arc<Profile>,
    runtime: Mutex<Option<Arc<Runtime>>>,
    media: Mutex<Option<Arc<Media>>>,
    dirty: Mutex<Dirty>,
    wake: Condvar,
    case: Mutex<(CasePopup, Option<CaseAdvertisement>)>,
    sinks: Mutex<Vec<Sink>>,
    toasts: Mutex<Vec<ToastSink>>,
}

static CORE: OnceLock<Arc<Core>> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The running core, once [`start`] ran.
pub fn get() -> Option<&'static Arc<Core>> { CORE.get() }

/// The profile folder: the C# app's own with `--real-profile`, else a copy, so this app never
/// writes the settings the installed app uses while both exist.
fn profile_dir() -> Option<PathBuf> {
    let source = SettingsStore::default_dir()?;
    if std::env::args().any(|a| a == "--real-profile") {
        return Some(source);
    }
    let copy = std::env::temp_dir().join("wair-pods-profile");
    std::fs::create_dir_all(&copy).ok()?;
    for f in ["settings.json", "keys.bin"] {
        if let Err(e) = std::fs::copy(source.join(f), copy.join(f)) {
            log::warn!("profile copy: {f} not copied: {e}");
        }
    }
    Some(copy)
}

/// Starts the core; [`Core::subscribe`] then delivers its snapshots. Returns the settings'
/// interface language ("system" or a code).
pub fn start() -> io::Result<String> {
    let dir = profile_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA"))?;
    log::info!("profile: {}", dir.display());
    let store = SettingsStore::open(&dir, None, |b| wair_win::dpapi::unprotect(b).ok());
    for w in &store.warnings {
        log::warn!("settings: {w}");
    }
    let language = store.settings.ui.language.clone();
    let profile = Arc::new(Profile::new(store, |b| wair_win::dpapi::protect(b).ok()));

    let core = Arc::new(Core {
        profile: profile.clone(),
        runtime: Mutex::new(None),
        media: Mutex::new(None),
        dirty: Mutex::default(),
        wake: Condvar::new(),
        case: Mutex::default(),
        sinks: Mutex::default(),
        toasts: Mutex::default(),
    });
    CORE.set(core.clone()).map_err(|_| io::Error::other("core started twice"))?;
    // Before the manager starts, so they see its first attach.
    *lock(&core.media) = Some(Media::start(profile.clone()));

    let c = core.clone();
    let runtime = Runtime::start(profile, |w| Arc::new(w), Timings::default(), move |e| c.on_event(e));
    *lock(&core.runtime) = Some(Arc::new(runtime));
    if let Some(m) = core.media() {
        m.resync();
    }
    let c = core.clone();
    thread::Builder::new().name("snapshots".into()).spawn(move || c.snapshots())?;
    core.mark();
    Ok(language)
}

impl Core {
    /// Gets every snapshot, starting with the next.
    pub fn subscribe(&self, sink: impl Fn(&Snapshot) + Send + Sync + 'static) {
        lock(&self.sinks).push(Box::new(sink));
        self.mark();
    }

    pub fn on_toast(&self, sink: impl Fn(Toast, u64) + Send + Sync + 'static) { lock(&self.toasts).push(Box::new(sink)); }

    pub(crate) fn toast_for(&self, t: Toast, address: u64) { self.toast(t, address); }

    fn toast(&self, t: Toast, address: u64) {
        for s in lock(&self.toasts).iter() {
            s(t, address);
        }
    }

    /// A toast about the attached pair (any pair while none is).
    pub(crate) fn toast_attached(&self, t: Toast) {
        let address = self.session().map_or(0, |s| s.address());
        self.toast(t, address);
    }

    pub fn mark(&self) {
        lock(&self.dirty).dirty = true;
        self.wake.notify_all();
    }

    fn on_event(&self, e: AppEvent) {
        match e {
            AppEvent::Manager(ManagerEvent::Session(a, e @ (Event::Packet(_) | Event::VoiceData(_) | Event::CallAudio(_) | Event::VoiceLink(_)))) => {
                if let Some(m) = self.media() {
                    m.session_audio(a, &e);
                }
            }
            // Before the pipeline starts or stops the voice link: the service runs Hands-Free for it.
            AppEvent::Manager(ManagerEvent::HdVoiceChanged(a, on)) => {
                match wair_win::pipe::send_hd_voice(a, on) {
                    Ok(()) => log::info!("hd voice {}: {} sent to the service", wair_core::mac::format(a), if on { "on" } else { "off" }),
                    Err(e) => log::warn!("hd voice {}: not sent to the service: {e}", wair_core::mac::format(a)),
                }
                self.mark();
            }
            AppEvent::Manager(ManagerEvent::Attached(a)) => {
                if let Some(m) = self.media() {
                    m.attached(a);
                }
                check_render_format(a);
                self.heart_overlay_auto_start(a);
                self.mark();
            }
            AppEvent::Manager(ManagerEvent::Detached(a)) => {
                if let Some(m) = self.media() {
                    m.detached(a);
                }
                self.mark();
            }
            AppEvent::Manager(ManagerEvent::DevicesChanged) => {
                if let Some(m) = self.media() {
                    m.pairs_changed();
                }
                self.mark();
            }
            AppEvent::Manager(ManagerEvent::Session(a, Event::Changed(c))) => {
                if let Some(m) = self.media() {
                    m.changed(a, c);
                }
                self.mark();
            }
            AppEvent::Nearby(NearbyEvent::CaseOpened(a)) => {
                self.connect_on_case_open(a);
                self.mark();
            }
            AppEvent::Nearby(NearbyEvent::CaseUpdated(c)) => {
                let mut case = lock(&self.case);
                let (popup, last) = &mut *case;
                let (shown, presentation) = (popup.address, popup.presentation);
                popup.observe(c.address, c.lid_open, c.bud_in_case, Instant::now());
                let changed = popup.address != shown || popup.presentation != presentation;
                let follows = popup.address == Some(c.address) && last.as_ref() != Some(c);
                if popup.address == Some(c.address) {
                    *last = Some(c.clone());
                } else if popup.address.is_none() {
                    *last = None;
                }
                drop(case);
                if changed || follows {
                    self.mark();
                }
            }
            _ => self.mark(),
        }
    }

    fn snapshots(self: Arc<Self>) {
        loop {
            {
                let mut d = lock(&self.dirty);
                loop {
                    if d.stopped {
                        return;
                    }
                    if d.dirty {
                        break;
                    }
                    let next = lock(&self.case).0.next_deadline();
                    match next {
                        Some(due) => {
                            let wait = due.saturating_duration_since(Instant::now());
                            d = self.wake.wait_timeout(d, wait).unwrap_or_else(|e| e.into_inner()).0;
                            if Instant::now() >= due {
                                break;
                            }
                        }
                        None => d = self.wake.wait(d).unwrap_or_else(|e| e.into_inner()),
                    }
                }
                d.dirty = false;
            }
            // Coalesces a burst of events into one snapshot.
            thread::sleep(Duration::from_millis(40));
            lock(&self.dirty).dirty = false;
            let snap = self.snapshot();
            for s in lock(&self.sinks).iter() {
                s(&snap);
            }
        }
    }

    fn snapshot(&self) -> Snapshot {
        let Some(rt) = self.runtime() else { return Snapshot::default() };
        let session = rt.manager.session();
        let attached = session.as_ref().map(|s| s.address());
        let offers = rt.nearby.offers();
        let pairs: Vec<Pair> = rt
            .manager
            .devices()
            .into_iter()
            .map(|d| {
                // As TrayApp.Conn picks it.
                let offer_connecting = offers.iter().any(|o| o.address == d.address && o.state == OfferState::Connecting);
                let conn = if d.attached {
                    Conn::Connected
                } else if rt.is_connecting(d.address) || offer_connecting {
                    Conn::Connecting
                } else if d.idle == IdleReason::UserDisconnected {
                    // Never "reconnecting" after a Disconnect, even while Windows keeps the link up.
                    Conn::NotConnected
                } else if d.idle == IdleReason::AttachGaveUp {
                    Conn::AttachFailed
                } else if d.link_up {
                    // "Reconnecting" only while retrying; otherwise a link just brought up is being joined.
                    if rt.manager.is_retrying(d.address) { Conn::Reconnecting } else { Conn::Connecting }
                } else if rt.nearby.is_nearby(d.address) {
                    // Advertising nearby while its link to Windows is down: connected to another device.
                    Conn::Elsewhere
                } else {
                    Conn::NotConnected
                };
                let model = d.model_number.as_deref().and_then(models::from_model_number).unwrap_or(&models::UNKNOWN);
                let host = self.profile.host_settings(d.address);
                let stereo_mic = models::has_stereo_mic(d.model_number.as_deref());
                Pair {
                    address: d.address,
                    name: d.name,
                    model,
                    conn,
                    hands_free_off: host.disable_hands_free,
                    stereo_mic,
                    low_latency: host.low_latency,
                    duck_percent: host.duck_percent,
                    low_latency_mic: host.low_latency_mic,
                    mic_mode: host.mic_mode,
                    hd_voice: host.hd_voice,
                }
            })
            .collect();
        let live = session.map(|s| {
            let st = s.state();
            let b = st.battery_source();
            Live {
                caps: st.capabilities(),
                listening_mode: st.listening_mode(),
                left: b.left_battery(),
                right: b.right_battery(),
                case: b.case_battery(),
                headphone: b.headphone_battery(),
                buds_in_case: {
                    let ear = st.ear_source();
                    ear.primary_ear == Some(EarStatus::InCase) && ear.secondary_ear == Some(EarStatus::InCase)
                },
                left_in_ear: st.ear_source().left_ear().map(|e| e == EarStatus::InEar),
                right_in_ear: st.ear_source().right_ear().map(|e| e == EarStatus::InEar),
                heart_rate: st.heart_rate_bpm.filter(|_| st.heart_rate == wair_core::device::HeartRateStatus::Streaming),
                heart_rate_on: st.heart_rate != wair_core::device::HeartRateStatus::Off,
                ear_detection: st.ear_detection(),
                conversation_awareness: st.conversation_awareness(),
                personalized_volume: st.personalized_volume(),
                one_bud_anc: st.one_bud_anc(),
                allow_off: st.allow_off(),
                mic_side: st.mic_side(),
                press_speed: st.press_speed(),
                hold_duration: st.hold_duration(),
                tone_volume: st.tone_volume(),
                stem_modes: st.stem_modes(),
                hearing_aid_enrolled: st.hearing_aid_enrolled(),
                hearing_aid_enabled: st.hearing_aid_enabled(),
                media_assist_media: st.media_assist_media(),
                media_assist_calls: st.media_assist_calls(),
            }
        });

        let prefs = {
            let store = self.profile.lock();
            let ui = &store.settings.ui;
            Prefs {
                case_popup: ui.show_case_popup != Some(false),
                tray_percent: ui.tray_percent == Some(true),
                connect_on_open: ui.connect_on_case_open == Some(true),
                heart_overlay: store.settings.heart_overlay.clone().unwrap_or_default(),
                language: ui.language.clone(),
                startup: wair_win::startup::is_enabled(),
                first_run: !ui.first_run_done,
                theme: ui.theme.clone(),
            }
        };

        let mut case = lock(&self.case);
        let (popup, last) = &mut *case;
        if popup.expire(Instant::now()) {
            *last = None;
        }
        // Only for a pair connected here: the others get the nearby offer instead.
        let case_card = match (popup.address, last.as_ref()) {
            (Some(a), Some(adv)) if prefs.case_popup && adv.address == a && pairs.iter().any(|p| p.address == a && p.conn == Conn::Connected) => {
                Some((adv.clone(), popup.presentation))
            }
            _ => None,
        };
        drop(case);
        let mixer = self.mixer_view();
        let mic = self.mic_view();
        Snapshot { pairs, attached, live, offers, case: case_card, prefs, mixer, mic }
    }

    fn mic_view(&self) -> MicView {
        let config = self.profile.lock().settings.mic.clone();
        let Some(media) = self.media() else { return MicView { config, ..MicView::default() } };
        MicView { status: media.mic.status(), fault: media.mic.fault_code(), config, loading: media.mic_loading() }
    }

    /// As `MessageWriter.WriteMixer` lists it: a pair's Hands-Free mic shows only while Windows'
    /// Hands-Free is on for that pair, or while it is ticked.
    fn mixer_view(&self) -> MixerView {
        let Some(media) = self.media() else { return MixerView::default() };
        let devices = media.mixer.devices();
        let store = self.profile.lock();
        let config = &store.settings.mixer;
        let hands_free_off = |pair: u64| store.settings.devices.get(&pair).is_none_or(|h| h.disable_hands_free);
        let devices = devices
            .iter()
            .filter_map(|d| {
                let on = config.sources.contains(&d.id);
                if d.pair != 0 && !on && hands_free_off(d.pair) {
                    return None;
                }
                Some(MixerItem {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    input: d.flow == MixerFlow::Input,
                    state: d.state,
                    on,
                    volume: config.volumes.get(&d.id).copied().unwrap_or(100),
                })
            })
            .collect();
        MixerView {
            available: media.mixer.available(),
            enabled: config.enabled,
            hide_disconnected: store.settings.ui.mixer_hide_disconnected,
            hide_disabled: store.settings.ui.mixer_hide_disabled,
            devices,
        }
    }

    fn runtime(&self) -> Option<Arc<Runtime>> { lock(&self.runtime).clone() }

    pub(crate) fn media(&self) -> Option<Arc<Media>> { lock(&self.media).clone() }

    /// The attached pair's session.
    pub(crate) fn session(&self) -> Option<Arc<Session>> { self.runtime().and_then(|rt| rt.manager.session()) }

    /// The pair's Windows name, for the virtual mic's "Headset (A2DP, name)".
    pub(crate) fn pair_name(&self, address: u64) -> String {
        self.runtime().and_then(|rt| rt.manager.devices().into_iter().find(|d| d.address == address)).map(|d| d.name).unwrap_or_default()
    }

    /// The connection manager's pairs.
    pub(crate) fn pair_addresses(&self) -> Vec<u64> {
        self.runtime().map(|rt| rt.manager.devices().into_iter().map(|d| d.address).collect()).unwrap_or_default()
    }

    fn with_runtime<T>(&self, f: impl FnOnce(&Runtime) -> T) -> Option<T> { self.runtime().map(|rt| f(&rt)) }

    /// Runs `f` with the runtime on a thread of its own: it may block for seconds.
    pub(crate) fn profile(&self) -> &Arc<Profile> { &self.profile }

    pub(crate) fn spawn(self: &Arc<Self>, what: &'static str, f: impl FnOnce(&Arc<Self>, &Runtime) + Send + 'static) {
        let core = self.clone();
        let started = thread::Builder::new().name(what.into()).spawn(move || {
            if let Some(rt) = core.runtime() {
                f(&core, &rt);
            }
        });
        if let Err(e) = started {
            log::error!("{what}: no thread: {e}");
        }
    }

    pub fn connect(self: &Arc<Self>, address: u64) {
        self.spawn("connect", move |core, rt| {
            core.mark();
            let result = rt.connect(address);
            core.mark();
            match result {
                Connected::Failed => core.toast(Toast::ConnectFailed, address),
                Connected::Dropped => core.toast(Toast::ConnectDropped, address),
                Connected::BluetoothOff => core.toast(Toast::BluetoothOff, address),
                Connected::Yes | Connected::Quiet => {}
            }
        });
    }

    pub fn cancel_connect(&self, address: u64) { self.with_runtime(|rt| rt.cancel_connect(address)); }

    pub fn disconnect(self: &Arc<Self>, address: u64) {
        self.spawn("disconnect", move |core, rt| {
            if rt.manager.session().is_some_and(|s| s.address() == address) && !core.disconnect_attached(rt) {
                core.toast(Toast::DisconnectFailed, address);
            }
            core.mark();
        });
    }

    /// Stops the mic stream, then detaches the attached pair (`DisconnectAsync`); false when the
    /// manager could not.
    pub(crate) fn disconnect_attached(&self, rt: &Runtime) -> bool {
        if let Some(m) = self.media() {
            m.stop_mic_stream();
        }
        rt.manager.disconnect()
    }

    /// The popup's Connect on a nearby offer.
    pub fn connect_offer(self: &Arc<Self>, address: u64) {
        self.spawn("connect-offer", move |core, rt| {
            rt.nearby.connect(address);
            core.mark();
        });
    }

    pub fn cancel_offer(&self) { self.with_runtime(|rt| rt.nearby.cancel_connect()); }

    /// "Not now" or closing the popup: hides the offers and the case card until the next opening.
    pub fn dismiss(&self, addresses: &[u64]) {
        {
            let mut case = lock(&self.case);
            for &a in addresses {
                case.0.dismiss(a);
            }
        }
        self.with_runtime(|rt| addresses.iter().for_each(|&a| rt.nearby.dismiss(a)));
        self.mark();
    }

    /// Writes to the attached pair; a write it does not answer toasts.
    pub fn command(self: &Arc<Self>, what: &'static str, f: impl FnOnce(&wair_core::session::Session) -> bool + Send + 'static) {
        self.spawn(what, move |core, rt| {
            let Some(session) = rt.manager.session() else { return };
            if !f(&session) {
                log::warn!("{what}: not written");
                core.toast(Toast::NoResponse, session.address());
            }
            core.mark();
        });
    }

    /// Turns Windows' Hands-Free off or on for a pair; applies at once while it is attached. Blocks
    /// on its own thread.
    pub fn set_hands_free_off(self: &Arc<Self>, address: u64, off: bool) {
        self.spawn("hands-free", move |core, rt| {
            if let Err(e) = core.change_host_settings(rt, address, |h| h.disable_hands_free = off) {
                log::warn!("hands-free {off}: {e}");
                core.toast(Toast::NoResponse, address);
            }
            core.mark();
        });
    }

    /// Changes a pair's host settings through the manager (Windows' side applies at once while it
    /// is attached) and tells the audio helpers, as `SettingsStore.HostSettingsChanged` did.
    fn change_host_settings(&self, rt: &Runtime, address: u64, f: impl FnOnce(&mut HostSettings)) -> io::Result<()> {
        let before = self.profile.host_settings(address);
        let mut settings = before.clone();
        f(&mut settings);
        if settings == before {
            return Ok(());
        }
        rt.manager.set_host_settings(address, settings.clone())?;
        if let Some(m) = self.media() {
            m.host_settings_changed(address, &settings);
        }
        Ok(())
    }

    /// [`Core::change_host_settings`] for the attached pair only, for the hotkeys: false when it is
    /// not attached or the change failed.
    pub(crate) fn change_host(&self, rt: &Runtime, address: u64, f: impl FnOnce(&mut HostSettings)) -> bool {
        if !rt.manager.session().is_some_and(|s| s.address() == address) {
            return false;
        }
        match self.change_host_settings(rt, address, f) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("host settings of {}: {e}", wair_core::mac::format(address));
                false
            }
        }
    }

    /// Low audio latency for the attached pair (`ApplyHostSettingsAsync`): false when the pair is
    /// not attached, or when Windows refused the keep-alive's sound (the setting goes back off;
    /// the keep-alive's toast says why).
    pub(crate) fn apply_low_latency(&self, rt: &Runtime, address: u64, on: bool) -> bool {
        if !rt.manager.session().is_some_and(|s| s.address() == address) {
            return false;
        }
        let failures = |m: &Media| m.keep_alive_failures.load(Ordering::SeqCst);
        let before = self.media().map(|m| failures(&m));
        if let Err(e) = self.change_host_settings(rt, address, |h| h.low_latency = on) {
            log::warn!("low latency {on}: {e}");
            return false;
        }
        let refused = on && self.media().zip(before).is_some_and(|(m, n)| failures(&m) != n);
        if refused && let Err(e) = self.change_host_settings(rt, address, |h| h.low_latency = false) {
            log::warn!("low latency: not turned back off: {e}");
        }
        self.mark();
        !refused
    }

    /// The Windows page's Low audio latency switch.
    pub fn set_low_latency(self: &Arc<Self>, address: u64, on: bool) {
        self.spawn("low-latency", move |core, rt| {
            core.apply_low_latency(rt, address, on);
            core.mark();
        });
    }

    /// Conversation awareness' "Lower media to", in percent (10 to 90); ducking reads it at its
    /// next level change.
    pub fn set_duck_percent(self: &Arc<Self>, address: u64, percent: i32) {
        let percent = percent.clamp(wair_core::settings::MIN_DUCK_PERCENT, wair_core::settings::MAX_DUCK_PERCENT);
        self.spawn("duck-percent", move |core, rt| {
            if let Err(e) = core.change_host_settings(rt, address, |h| h.duck_percent = percent) {
                log::warn!("duck percent {percent}: {e}");
            }
            core.mark();
        });
    }

    /// Changes one of a pair's host settings on a thread of its own; only the attached pair's
    /// (`ApplyHostSettingsAsync`), as the switches are locked for the others.
    fn set_host(self: &Arc<Self>, what: &'static str, address: u64, f: impl FnOnce(&mut HostSettings) + Send + 'static) {
        self.spawn(what, move |core, rt| {
            if !rt.manager.session().is_some_and(|s| s.address() == address) {
                log::info!("{what}: the pair is not attached");
            } else if let Err(e) = core.change_host_settings(rt, address, f) {
                log::warn!("{what}: {e}");
                core.toast(Toast::NoResponse, address);
            }
            core.mark();
        });
    }

    /// The home page's mic mode; the pipeline loads the new effective mode's model.
    pub fn set_mic_mode(self: &Arc<Self>, address: u64, mode: MicMode) { self.set_host("mic-mode", address, move |h| h.mic_mode = mode); }

    /// Low mic latency: the mic streams all the time.
    pub fn set_low_latency_mic(self: &Arc<Self>, address: u64, on: bool) {
        self.set_host("low-latency-mic", address, move |h| h.low_latency_mic = on);
    }

    /// HD voice for a pair without the stereo mic: the service runs Hands-Free with it.
    pub fn set_hd_voice(self: &Arc<Self>, address: u64, on: bool) { self.set_host("hd-voice", address, move |h| h.hd_voice = on); }

    /// Saves the mic config and hands it to the pipeline (`SaveMicConfig`); a failed save keeps
    /// it for this run.
    fn save_mic(&self, f: impl FnOnce(&mut MicConfig)) {
        let mut config = self.profile.lock().settings.mic.clone();
        f(&mut config);
        let saved = config.clone();
        if let Err(e) = self.profile.update(|store| {
            let changed = store.settings.mic != saved;
            store.settings.mic = saved;
            changed
        }) {
            log::warn!("mic config not saved: {e}");
        }
        if let Some(m) = self.media() {
            m.mic_config_changed(&config);
        }
        self.mark();
    }

    /// The Mic modes page's checkboxes: the modes the home page offers (at least one).
    pub fn set_mic_modes(&self, modes: std::collections::BTreeSet<MicMode>) {
        if !modes.is_empty() {
            self.save_mic(|c| c.modes = modes);
        }
    }

    /// The model a mode runs (`setMicModel`); an id the catalog lacks is ignored.
    pub fn set_mic_model(&self, mode: MicMode, id: &str) {
        if wair_audio::models::catalog::find_model(mode, id).is_some() {
            self.save_mic(|c| {
                c.models.insert(mode, id.to_string());
            });
        }
    }

    /// The voice enhancement, `None` for Off.
    pub fn set_enhancement(&self, id: Option<&str>) {
        if id.is_none_or(|id| wair_audio::models::catalog::find_enhancement(id).is_some()) {
            self.save_mic(|c| c.enhancement = id.map(str::to_string));
        }
    }

    /// Runs `f` with the mixer, then rebuilds the snapshot.
    fn with_mixer(&self, f: impl FnOnce(&wair_audio::mixer::Mixer)) {
        if let Some(m) = self.media() {
            f(&m.mixer);
        }
        self.mark();
    }

    /// The Mixer page's "Play ticked devices" (also its hotkeys).
    pub fn set_mixer_enabled(&self, on: bool) { self.with_mixer(|m| m.set_enabled(on)); }

    /// Ticks or unticks an endpoint on the Mixer page.
    pub fn set_mixer_picked(&self, id: &str, on: bool) { self.with_mixer(|m| m.set_picked(id, on)); }

    /// An endpoint's volume (0 to 100): heard at once, saved when `save` (the slider let go).
    pub fn set_mixer_volume(&self, id: &str, percent: i32, save: bool) {
        if let Some(m) = self.media() {
            m.mixer.set_volume(id, percent.clamp(0, 100), save);
        }
        if save {
            self.mark();
        }
    }

    /// The Mixer page's "Show disconnected devices" (`disabled` false) and "Show disabled devices".
    pub fn set_mixer_filter(&self, disabled: bool, show: bool) {
        self.save_ui("mixer filter", |ui| {
            let hide = if disabled { &mut ui.mixer_hide_disabled } else { &mut ui.mixer_hide_disconnected };
            let changed = *hide == show;
            *hide = !show;
            changed
        });
    }

    /// Saves one of the app's settings in settings.json.
    fn save_ui(&self, what: &str, f: impl FnOnce(&mut wair_core::settings::UiPrefs) -> bool) {
        if let Err(e) = self.profile.update(|store| f(&mut store.settings.ui)) {
            log::warn!("{what} not saved: {e}");
        }
        self.mark();
    }

    pub fn set_case_popup(&self, on: bool) {
        self.save_ui("case popup", |ui| {
            let changed = ui.show_case_popup != Some(on);
            ui.show_case_popup = Some(on);
            changed
        });
    }

    /// Changes the heart-rate overlay's settings (created on first change).
    pub fn set_heart_overlay(&self, f: impl FnOnce(&mut wair_core::settings::HeartOverlay)) {
        let mut cfg = self.profile.lock().settings.heart_overlay.clone().unwrap_or_default();
        f(&mut cfg);
        let cfg = cfg.normalized();
        if let Err(e) = self.profile.update(|store| {
            let changed = store.settings.heart_overlay.as_ref() != Some(&cfg);
            store.settings.heart_overlay = Some(cfg);
            changed
        }) {
            log::warn!("heart overlay not saved: {e}");
        }
        self.mark();
    }

    /// With the overlay on and its auto start, heart rate starts once the pair has attached.
    fn heart_overlay_auto_start(&self, address: u64) {
        let on = self.profile.lock().settings.heart_overlay.as_ref().is_some_and(|h| h.enabled && h.auto_start);
        let Some(core) = get().cloned().filter(|_| on) else { return };
        core.spawn("heart-auto-start", move |_, rt| {
            thread::sleep(Duration::from_secs(2));
            let Some(session) = rt.manager.session().filter(|s| s.address() == address) else { return };
            let idle = {
                let st = session.state();
                st.heart_rate_supported() && st.heart_rate == wair_core::device::HeartRateStatus::Off
            };
            if idle {
                log::info!("heart overlay: starting heart rate");
                if let Err(e) = session.set_heart_rate(true) {
                    log::info!("heart overlay: heart rate not started: {e:?}");
                }
            }
        });
    }

    pub fn set_connect_on_open(&self, on: bool) {
        self.save_ui("connect on case open", |ui| {
            let changed = ui.connect_on_case_open != Some(on);
            ui.connect_on_case_open = Some(on);
            changed
        });
    }

    /// Issue #55: the case of a pair connected elsewhere opened nearby; connects it here when the
    /// setting is on. The nearby lid is debounced (#61), so a flickering flag starts no connects.
    /// A failure says nothing: the popup's offer shows it.
    fn connect_on_case_open(&self, address: u64) {
        if self.profile.lock().settings.ui.connect_on_case_open != Some(true) {
            return;
        }
        let Some(core) = get().cloned() else { return };
        core.spawn("connect-on-open", move |core, rt| {
            let here = rt.manager.session().is_some_and(|s| s.address() == address);
            let up = rt.manager.devices().iter().any(|d| d.address == address && d.link_up);
            if here || up {
                return;
            }
            log::info!("connect {}: the case opened (connect on case open)", wair_core::mac::format(address));
            core.mark();
            let result = rt.connect(address);
            core.mark();
            log::info!("connect on case open: {result:?}");
        });
    }

    pub fn set_tray_percent(&self, on: bool) {
        self.save_ui("tray percent", |ui| {
            let changed = ui.tray_percent != Some(on);
            ui.tray_percent = Some(on);
            changed
        });
    }

    /// "system" or a locale code.
    pub fn set_language(&self, code: &str) {
        self.save_ui("language", |ui| {
            let changed = ui.language != code;
            ui.language = code.to_string();
            changed
        });
    }

    /// "Agree and get started" on the welcome page.
    pub fn finish_first_run(&self) {
        self.save_ui("first run", |ui| {
            let changed = !ui.first_run_done;
            ui.first_run_done = true;
            changed
        });
    }

    /// "auto", "light" or "dark".
    pub fn set_theme(&self, theme: &str) {
        self.save_ui("theme", |ui| {
            let changed = ui.theme != theme;
            ui.theme = theme.to_string();
            changed
        });
    }

    pub fn set_startup(&self, on: bool) {
        if let Err(e) = wair_win::startup::set_enabled(on) {
            log::warn!("startup {on}: {e}");
        }
        self.mark();
    }

    pub fn stop(&self) {
        lock(&self.dirty).stopped = true;
        self.wake.notify_all();
        // The mic's STOP first, while the session is up.
        if let Some(m) = self.media() {
            m.stop_mic_stream();
        }
        if let Some(rt) = lock(&self.runtime).take() {
            rt.stop();
        }
        // After the manager, so its last detach reached them: ducking restores the volume, the
        // keep-alive and the mixer stop.
        let media = lock(&self.media).take();
        if let Some(m) = media {
            m.stop();
        }
    }
}
