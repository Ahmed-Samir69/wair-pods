//! What one attached pair reports over AAP (`DeviceState.cs`): batteries, ear status, settings,
//! identity, heart rate and the features seen. [`crate::aap::apply`] updates it from packets.
//!
//! Time is passed in (milliseconds on any monotonic clock), so the listening-mode bookkeeping can
//! be tested without waiting.

use std::ops::{BitOr, BitOrAssign};

use crate::aap::{component, setting};
use crate::settings::{Capabilities, MicSide, PodSettings};

/// What one update changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Change(pub u32);

impl Change {
    pub const NONE: Change = Change(0);
    /// [`DeviceState::status`] changed.
    pub const CONNECTION: Change = Change(1 << 0);
    /// Name or model (AAP 0x1D).
    pub const IDENTITY: Change = Change(1 << 1);
    pub const BATTERY: Change = Change(1 << 2);
    /// Primary/secondary ear status, or which bud is left.
    pub const EAR: Change = Change(1 << 3);
    pub const LISTENING_MODE: Change = Change(1 << 4);
    /// Any setting on the pair other than the listening mode.
    pub const SETTINGS: Change = Change(1 << 5);
    pub const CONVERSATION_LEVEL: Change = Change(1 << 6);
    pub const HEART_RATE: Change = Change(1 << 7);
    /// Proximity keys arrived and differ from the stored ones.
    pub const KEYS: Change = Change(1 << 8);
    pub const CAPABILITIES: Change = Change(1 << 9);
    /// The report window after attaching ended.
    pub const INITIAL_REPORT: Change = Change(1 << 10);
    /// The stored stem press-and-hold cycle changed (written by the session itself).
    pub const STEM_MODES: Change = Change(1 << 11);

    pub fn contains(self, other: Change) -> bool { self.0 & other.0 == other.0 && other.0 != 0 }
    pub fn is_empty(self) -> bool { self.0 == 0 }
}

impl BitOr for Change {
    type Output = Change;
    fn bitor(self, rhs: Change) -> Change { Change(self.0 | rhs.0) }
}

impl BitOrAssign for Change {
    fn bitor_assign(&mut self, rhs: Change) { self.0 |= rhs.0; }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionStatus {
    #[default]
    Initializing,
    Ready,
    /// The pair did not answer the handshake within 10 s.
    NoResponse,
}

/// Listening mode (setting 0x0D), as its AAP value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ListeningMode {
    Off = 1,
    NoiseCancellation = 2,
    Transparency = 3,
    Adaptive = 4,
}

impl ListeningMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Off,
            2 => Self::NoiseCancellation,
            3 => Self::Transparency,
            4 => Self::Adaptive,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EarStatus {
    InEar,
    OutOfEar,
    InCase,
    Disconnected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BatteryStatus {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Disconnected,
}

/// One battery; the default is "not reported".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Battery {
    pub percent: Option<u8>,
    pub status: BatteryStatus,
}

impl Battery {
    pub const fn new(percent: Option<u8>, status: BatteryStatus) -> Self { Self { percent, status } }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeartRateStatus {
    #[default]
    Off,
    Starting,
    Streaming,
    /// No sensor reading after every start attempt.
    NoReading,
    /// A start packet could not be written.
    Failed,
}

const NOT_REPORTED: u8 = 0xFF;
const LEFT: usize = 0;
const RIGHT: usize = 1;
const CASE: usize = 2;
const HEADPHONE: usize = 3;

/// How long sent listening modes wait for their reports, counted from the last request or report.
pub const LISTENING_MODE_QUIET_MS: u64 = 3000;

/// The state one AAP session reports. Settings are indexed by their AAP id and stay "not
/// reported" until the pair sends them.
#[derive(Clone, Debug)]
pub struct DeviceState {
    pub status: SessionStatus,
    capabilities: Capabilities,
    /// Features reported on any attach (persisted); only grows.
    reported: Capabilities,
    baseline: Capabilities,
    initial_report_done: bool,
    /// Pod settings seen on an earlier attach, shown only until the initial report.
    pub remembered_settings: PodSettings,

    pub name: Option<String>,
    pub model_number: Option<String>,
    pub model_name: Option<String>,

    settings: [u8; 0x40],
    batteries: [Battery; 4],
    hearing_aid_enabled: u8,
    /// The latest valid 0x53 record, replaced whole.
    media_assist: Option<Vec<u8>>,
    /// AAP battery component of the primary bud; 0 = unknown.
    primary_pod: u8,
    bud_role_seen: bool,
    /// Sent listening modes not yet reported back, oldest first (id, mode).
    sent_modes: Vec<(u32, u8)>,
    sent_mode_id: u32,
    sent_modes_until: u64,
    /// The latest listening mode the pair reported; 0 = none yet.
    device_mode: u8,
    battery_reported: bool,

    pub primary_ear: Option<EarStatus>,
    pub secondary_ear: Option<EarStatus>,
    /// Conversation-awareness level (0x4B byte 9).
    pub conversation_level: Option<u8>,
    pub heart_rate: HeartRateStatus,
    pub heart_rate_bpm: Option<u8>,
    pub heart_rate_confidence: u8,
    /// A heart-rate reading arrived at least once in this session.
    pub heart_rate_available: bool,
    /// The replaced session's state in an automatic re-attach, for display only.
    previous: Option<Box<DeviceState>>,
}

impl DeviceState {
    /// `remembered`: features reported on earlier attaches; `baseline`: the last known model's.
    pub fn new(remembered: Capabilities, baseline: Capabilities, remembered_settings: PodSettings) -> Self {
        Self {
            status: SessionStatus::Initializing,
            capabilities: remembered | baseline,
            reported: remembered,
            baseline,
            initial_report_done: false,
            remembered_settings,
            name: None,
            model_number: None,
            model_name: None,
            settings: [NOT_REPORTED; 0x40],
            batteries: [Battery::default(); 4],
            hearing_aid_enabled: NOT_REPORTED,
            media_assist: None,
            primary_pod: 0,
            bud_role_seen: false,
            sent_modes: Vec::new(),
            sent_mode_id: 0,
            sent_modes_until: 0,
            device_mode: 0,
            battery_reported: false,
            primary_ear: None,
            secondary_ear: None,
            conversation_level: None,
            heart_rate: HeartRateStatus::Off,
            heart_rate_bpm: None,
            heart_rate_confidence: 0,
            heart_rate_available: false,
            previous: None,
        }
    }

    /// Reported features plus the model's baseline; features in neither are hidden.
    pub fn capabilities(&self) -> Capabilities { self.capabilities }
    /// Features reported on any attach, to persist.
    pub fn reported(&self) -> Capabilities { self.reported }
    /// The initial report ended: 1 s after the pair's first 0x09 setting.
    pub fn initial_report_done(&self) -> bool { self.initial_report_done }
    pub fn finish_initial_report(&mut self) { self.initial_report_done = true; }

    pub fn left_battery(&self) -> Battery { self.batteries[LEFT] }
    pub fn right_battery(&self) -> Battery { self.batteries[RIGHT] }
    pub fn case_battery(&self) -> Battery { self.batteries[CASE] }
    /// Over-ear models (AirPods Max).
    pub fn headphone_battery(&self) -> Battery { self.batteries[HEADPHONE] }
    /// A battery packet arrived in this session.
    pub fn battery_reported(&self) -> bool { self.battery_reported }

    /// This session replaced one of the same pair in an automatic re-attach.
    pub fn carry_over(&mut self, mut previous: DeviceState) {
        // One level is enough: the replaced state's own predecessor only showed what it now has.
        previous.previous = None;
        self.previous = Some(Box::new(previous));
    }

    pub fn is_carry_over(&self) -> bool { self.previous.is_some() }

    /// Display only: this state, or the replaced session's until the first battery report.
    pub fn battery_source(&self) -> &DeviceState {
        match &self.previous {
            Some(p) if !self.battery_reported => p,
            _ => self,
        }
    }

    /// Display only: this state, or the replaced session's until a bud's ear status is known.
    pub fn ear_source(&self) -> &DeviceState {
        match &self.previous {
            Some(p) if self.left_ear().is_none() && self.right_ear().is_none() => p,
            _ => self,
        }
    }

    /// `None` while the primary bud is unknown, and for over-ear models.
    pub fn left_ear(&self) -> Option<EarStatus> {
        match self.primary_pod {
            component::LEFT => self.primary_ear,
            component::RIGHT => self.secondary_ear,
            _ => None,
        }
    }

    pub fn right_ear(&self) -> Option<EarStatus> {
        match self.primary_pod {
            component::LEFT => self.secondary_ear,
            component::RIGHT => self.primary_ear,
            _ => None,
        }
    }

    fn raw(&self, id: u8) -> u8 { self.settings.get(id as usize).copied().unwrap_or(NOT_REPORTED) }

    fn flag(&self, id: u8) -> Option<bool> {
        match self.raw(id) {
            NOT_REPORTED => None,
            v => Some(v == 1),
        }
    }

    /// A setting's raw value as last reported or written; `None` until then.
    pub fn setting(&self, id: u8) -> Option<u8> { Some(self.raw(id)).filter(|&v| v != NOT_REPORTED) }

    pub fn listening_mode(&self) -> Option<ListeningMode> { ListeningMode::from_u8(self.raw(setting::LISTENING_MODE)) }
    pub fn ear_detection(&self) -> Option<bool> { self.flag(setting::EAR_DETECTION) }
    pub fn conversation_awareness(&self) -> Option<bool> { self.flag(setting::CONVERSATION_AWARENESS) }
    pub fn personalized_volume(&self) -> Option<bool> { self.flag(setting::PERSONALIZED_VOLUME) }
    pub fn allow_off(&self) -> Option<bool> { self.flag(setting::ALLOW_OFF) }
    pub fn one_bud_anc(&self) -> Option<bool> { self.flag(setting::ONE_BUD_ANC) }
    /// The stem press-and-hold cycle (0x1A bitmask) as last written or reported.
    pub fn stem_modes(&self) -> Option<u8> { self.setting(setting::STEM_MODES) }

    pub fn mic_side(&self) -> Option<MicSide> {
        match self.raw(setting::MIC_SIDE) {
            0 => Some(MicSide::Automatic),
            1 => Some(MicSide::Right),
            2 => Some(MicSide::Left),
            _ => None,
        }
    }

    /// 0 Default, 1 Slower, 2 Slowest.
    pub fn press_speed(&self) -> Option<u8> { Some(self.raw(setting::PRESS_SPEED)).filter(|&v| v <= 2) }
    /// 0 Default, 1 Shorter, 2 Shortest.
    pub fn hold_duration(&self) -> Option<u8> { Some(self.raw(setting::HOLD_DURATION)).filter(|&v| v <= 2) }
    pub fn tone_volume(&self) -> Option<u8> { self.setting(setting::TONE_VOLUME).map(|v| v.min(100)) }
    pub fn hearing_aid_enrolled(&self) -> Option<bool> { self.flag(setting::HEARING_AID) }
    /// Hearing aid (0x2C enabled byte) and Hearing Assist (0x33) both on.
    pub fn hearing_aid_enabled(&self) -> bool {
        self.hearing_aid_enabled == 1 && self.raw(setting::HEARING_ASSIST) == 1
    }
    /// The raw 0x2C enabled byte (01 on, 02 off); 0xFF until reported.
    pub fn hearing_aid_enabled_byte(&self) -> u8 { self.hearing_aid_enabled }
    /// Hearing Assist (0x33), shared by Hearing Aid and Media Assist.
    pub fn hearing_assist(&self) -> Option<bool> { self.flag(setting::HEARING_ASSIST) }
    pub fn media_assist_record(&self) -> Option<&[u8]> { self.media_assist.as_deref() }

    fn media_assist_on(&self, offset: usize) -> Option<bool> {
        self.media_assist.as_ref().map(|r| r[offset] == 1 && self.raw(setting::HEARING_ASSIST) == 1)
    }

    /// Media Assist for calls: the 0x53 calls flag and Hearing Assist both on; `None` until 0x53 arrives.
    pub fn media_assist_calls(&self) -> Option<bool> { self.media_assist_on(crate::aap::MEDIA_ASSIST_CALLS_OFFSET) }
    pub fn media_assist_media(&self) -> Option<bool> { self.media_assist_on(crate::aap::MEDIA_ASSIST_MEDIA_OFFSET) }

    /// Heart rate may be started: reported, or in the model's baseline.
    pub fn heart_rate_supported(&self) -> bool { self.capabilities.has(Capabilities::HEART_RATE) }

    /// Pod settings this session reported or wrote, the rest from `fallback`.
    pub fn pod_settings(&self, fallback: &PodSettings) -> PodSettings {
        let enrolled = self.hearing_aid_enrolled();
        PodSettings {
            listening_mode: self.listening_mode().map(|m| m as u8).or(fallback.listening_mode),
            conversation_awareness: self.conversation_awareness().or(fallback.conversation_awareness),
            personalized_volume: self.personalized_volume().or(fallback.personalized_volume),
            one_bud_anc: self.one_bud_anc().or(fallback.one_bud_anc),
            press_speed: self.press_speed().or(fallback.press_speed),
            hold_duration: self.hold_duration().or(fallback.hold_duration),
            tone_volume: self.tone_volume().or(fallback.tone_volume),
            hearing_aid_enrolled: enrolled.or(fallback.hearing_aid_enrolled),
            // The enabled byte comes with 0x2C (enrolment).
            hearing_aid_enabled: if enrolled.is_none() { fallback.hearing_aid_enabled } else { self.hearing_aid_enabled() },
            media_assist_calls: self.media_assist_calls().or(fallback.media_assist_calls),
            media_assist_media: self.media_assist_media().or(fallback.media_assist_media),
        }
    }

    // ---- updates (from packets, or from writes the session made) ----

    pub fn observe(&mut self, capabilities: Capabilities) -> Change {
        self.reported = self.reported | capabilities;
        self.update_capabilities()
    }

    pub fn set_baseline(&mut self, baseline: Capabilities) -> Change {
        self.baseline = baseline;
        self.update_capabilities()
    }

    fn update_capabilities(&mut self) -> Change {
        let c = self.reported | self.baseline;
        if c == self.capabilities {
            return Change::NONE;
        }
        self.capabilities = c;
        Change::CAPABILITIES
    }

    /// Returns whether the value changed. Ids outside the known range are ignored.
    pub fn set_setting(&mut self, id: u8, value: u8) -> bool {
        let Some(slot) = self.settings.get_mut(id as usize) else { return false };
        let changed = *slot != value;
        *slot = value;
        changed
    }

    pub fn set_hearing_aid_enabled(&mut self, value: u8) -> bool {
        let changed = self.hearing_aid_enabled != value;
        self.hearing_aid_enabled = value;
        changed
    }

    pub fn set_media_assist(&mut self, record: &[u8]) -> bool {
        if self.media_assist.as_deref() == Some(record) {
            return false;
        }
        self.media_assist = Some(record.to_vec());
        true
    }

    /// Sets the primary bud; once seen, the 0x08 bud role wins over the 0x04 battery order.
    pub fn set_primary_pod(&mut self, component: u8, from_bud_role: bool) -> Change {
        if !from_bud_role && self.bud_role_seen {
            if component != self.primary_pod {
                log::warn!(
                    "0x04 battery order says primary={}, bud role 0x08 says {}; keeping the bud role",
                    pod_name(component),
                    pod_name(self.primary_pod)
                );
            }
            return Change::NONE;
        }
        self.bud_role_seen |= from_bud_role;
        if component == self.primary_pod {
            return Change::NONE;
        }
        let (left, right) = (self.left_ear(), self.right_ear());
        log::info!(
            "primary bud {} -> {} (source: {})",
            pod_name(self.primary_pod),
            pod_name(component),
            if from_bud_role { "0x08 bud role" } else { "first pod in 0x04 battery packet" }
        );
        self.primary_pod = component;
        if left == self.left_ear() && right == self.right_ear() { Change::NONE } else { Change::EAR }
    }

    /// The session's first battery entry always counts as a change.
    pub fn set_battery(&mut self, component: u8, battery: Battery) -> bool {
        let slot = match component {
            component::HEADPHONE => HEADPHONE,
            component::RIGHT => RIGHT,
            component::LEFT => LEFT,
            component::CASE => CASE,
            _ => return false,
        };
        let first = !self.battery_reported;
        self.battery_reported = true;
        if self.batteries[slot] == battery && !first {
            return false;
        }
        self.batteries[slot] = battery;
        true
    }

    // ---- listening mode: sent modes are shown until the pair reports them ----

    /// Records a listening mode being sent; returns its id.
    pub fn push_listening_mode(&mut self, mode: u8, now_ms: u64) -> u32 {
        self.sent_mode_id += 1;
        self.sent_modes.push((self.sent_mode_id, mode));
        self.sent_modes_until = now_ms + LISTENING_MODE_QUIET_MS;
        self.sent_mode_id
    }

    pub fn is_newest_listening_mode(&self, id: u32) -> bool { self.sent_modes.last().is_some_and(|(i, _)| *i == id) }

    /// Removes a sent mode that was not written; shows the newest one left or the pair's latest report.
    pub fn drop_listening_mode(&mut self, id: u32) -> bool {
        let Some(index) = self.sent_modes.iter().position(|(i, _)| *i == id) else { return false };
        self.sent_modes.remove(index);
        let shown = self.sent_modes.last().map_or(self.device_mode, |(_, m)| *m);
        shown != 0 && self.set_setting(setting::LISTENING_MODE, shown)
    }

    /// Clears the matching sent mode and all older ones. The report is shown only once no sent
    /// mode is left, otherwise it is remembered until the list times out.
    pub fn report_listening_mode(&mut self, value: u8, now_ms: u64) -> bool {
        self.device_mode = value;
        if !self.sent_modes.is_empty() {
            let index = self.sent_modes.iter().position(|(_, m)| *m == value);
            if let Some(i) = index {
                self.sent_modes.drain(..=i);
            }
            if !self.sent_modes.is_empty() {
                self.sent_modes_until = now_ms + LISTENING_MODE_QUIET_MS;
                log::info!(
                    "listening mode report {value} {}, {} sent modes still waiting",
                    if index.is_some() { "matched" } else { "not requested" },
                    self.sent_modes.len()
                );
                return false;
            }
            log::info!("listening mode {value} reported, all sent modes confirmed");
        }
        self.set_setting(setting::LISTENING_MODE, value)
    }

    /// Drops timed-out sent modes for the pair's latest report. Returns (changed, ms to the next
    /// check, 0 if none).
    pub fn expire_listening_modes(&mut self, now_ms: u64) -> (bool, u64) {
        if self.sent_modes.is_empty() {
            return (false, 0);
        }
        if self.sent_modes_until > now_ms {
            return (false, self.sent_modes_until - now_ms);
        }
        log::info!("{} sent listening modes not reported back, showing the pair's {}", self.sent_modes.len(), self.device_mode);
        self.sent_modes.clear();
        (self.device_mode != 0 && self.set_setting(setting::LISTENING_MODE, self.device_mode), 0)
    }
}

fn pod_name(component: u8) -> &'static str {
    match component {
        component::LEFT => "left",
        component::RIGHT => "right",
        component::HEADPHONE => "headphone",
        _ => "unknown",
    }
}
