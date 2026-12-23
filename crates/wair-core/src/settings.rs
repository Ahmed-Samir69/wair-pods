//! `%LOCALAPPDATA%\WPods\settings.json` and `keys.bin`, read and written as the C# app does
//! (`src/WPods/Core/SettingsStore.cs`), so both apps can share one profile.
//!
//! Reading is forgiving: a bad value falls back to its default on its own and leaves a warning,
//! instead of resetting the others. Only a file that is not JSON, or not an object, fails as a
//! whole (`load_failed`), and then every setting is the default, never a partial load. The C# app
//! resets the whole file for a bad `micMode` or a value of the wrong type; here only that value
//! falls back.
//!
//! Writing produces what the C# writer produces: camelCase properties in its order, every field
//! (nulls included), enums by name (`[Flags]` as "A, B"), 2-space indentation, CRLF line breaks,
//! and an atomic replace.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::{dotnet, mac};

// ---- value types ------------------------------------------------------------------------------

/// Apple's mic modes, in Apple's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum MicMode {
    #[default]
    Standard,
    VoiceIsolation,
    WideSpectrum,
}

impl MicMode {
    pub const ALL: [MicMode; 3] = [MicMode::Standard, MicMode::VoiceIsolation, MicMode::WideSpectrum];

    /// As a device's `micMode` is written.
    pub fn name(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::VoiceIsolation => "VoiceIsolation",
            Self::WideSpectrum => "WideSpectrum",
        }
    }

    /// As the `mic` section writes it (lower camel case).
    pub fn key(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::VoiceIsolation => "voiceIsolation",
            Self::WideSpectrum => "wideSpectrum",
        }
    }

    /// A mode name in any case; numbers are refused.
    pub fn parse(s: &str) -> Option<Self> { Self::ALL.into_iter().find(|m| m.name().eq_ignore_ascii_case(s)) }

    /// A device's stored `micMode`, including the names of older versions.
    fn parse_stored(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "voiceiso1" | "voiceiso2" => Some(Self::Standard),
            "voiceiso3" | "voiceiso4" => Some(Self::VoiceIsolation),
            _ => Self::parse(s),
        }
    }

    /// The models this mode can run (`MicCatalog.cs`), default first.
    pub fn models(self) -> &'static [&'static str] {
        match self {
            Self::Standard => &["gtcrn-vd", "gtcrn-hbpass"],
            Self::VoiceIsolation => &[
                "dpdfnet8", "dpdfnet8-t4", "dpdfnet2", "nsnet2", "fastenhancer-l", "fastenhancer-m", "fastenhancer-s",
                "fastenhancer-b", "fastenhancer-t", "dfn3-residual",
            ],
            Self::WideSpectrum => &["webrtc-ns", "wiener", "raw"],
        }
    }

    pub fn default_model(self) -> &'static str { self.models()[0] }
}

/// Voice enhancements (`MicCatalog.Enhancements`); none means Off.
pub const ENHANCEMENTS: [&str; 3] = ["appleInspired", "clearAuto", "clearFull"];

/// Host-side settings of one pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSettings {
    pub disable_hands_free: bool,
    /// Windows' sound stream to the pair is kept running.
    pub low_latency: bool,
    /// The AirPods mic (or HD voice link) streams all the time.
    pub low_latency_mic: bool,
    pub mic_mode: MicMode,
    /// Media volume during a conversation, in percent of the previous volume (10..=90).
    pub duck_percent: i32,
    /// HD voice (experimental): the app runs Hands-Free with the pair instead of Windows.
    pub hd_voice: bool,
}

pub const DEFAULT_DUCK_PERCENT: i32 = 40;
pub const MIN_DUCK_PERCENT: i32 = 10;
pub const MAX_DUCK_PERCENT: i32 = 90;

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            disable_hands_free: true,
            low_latency: false,
            low_latency_mic: false,
            mic_mode: MicMode::Standard,
            duck_percent: DEFAULT_DUCK_PERCENT,
            hd_voice: false,
        }
    }
}

/// Interface preferences (`ui`).
#[derive(Clone, Debug, PartialEq)]
pub struct UiPrefs {
    /// "light", "dark" or "auto".
    pub theme: String,
    pub use_accent: bool,
    /// `None` (older settings) means on.
    pub show_case_popup: Option<bool>,
    /// "system" or a locale file's code.
    pub language: String,
    /// Main window height in DIPs.
    pub window_height: f64,
    pub first_run_done: bool,
    /// Version whose "update available" note was dismissed.
    pub dismissed_update: Option<String>,
    pub mixer_hide_disconnected: bool,
    pub mixer_hide_disabled: bool,
    /// Connect a pair whose case opens nearby while it is connected elsewhere (issue #55); ours
    /// only, `None` means off.
    pub connect_on_case_open: Option<bool>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme: "auto".into(),
            use_accent: false,
            show_case_popup: None,
            language: "system".into(),
            window_height: 640.0,
            first_run_done: false,
            dismissed_update: None,
            mixer_hide_disconnected: false,
            mixer_hide_disabled: false,
            connect_on_case_open: None,
        }
    }
}

/// Mic settings (`mic`): enabled modes (at least one), the model per mode, the enhancement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicConfig {
    pub modes: BTreeSet<MicMode>,
    pub models: BTreeMap<MicMode, String>,
    pub enhancement: Option<String>,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            modes: MicMode::ALL.into_iter().collect(),
            models: MicMode::ALL.into_iter().map(|m| (m, m.default_model().to_string())).collect(),
            enhancement: None,
        }
    }
}

impl MicConfig {
    /// The mode that runs: `saved` when enabled, else the next enabled one in the cycle
    /// Voice Isolation, Standard, Wide Spectrum.
    pub fn effective_mode(&self, saved: MicMode) -> MicMode {
        let mut mode = saved;
        for _ in 0..MicMode::ALL.len() {
            if self.modes.contains(&mode) {
                return mode;
            }
            mode = match mode {
                MicMode::VoiceIsolation => MicMode::Standard,
                MicMode::Standard => MicMode::WideSpectrum,
                MicMode::WideSpectrum => MicMode::VoiceIsolation,
            };
        }
        saved
    }
}

/// Mixer settings (`mixer`): picked endpoint IDs, each endpoint's volume (0..=100), on or off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixerConfig {
    pub sources: Vec<String>,
    pub volumes: BTreeMap<String, i32>,
    pub enabled: bool,
}

impl Default for MixerConfig {
    fn default() -> Self { Self { sources: Vec::new(), volumes: BTreeMap::new(), enabled: true } }
}

/// A global shortcut: Win32 virtual-key code and MOD_* flags (Alt 1, Ctrl 2, Shift 4, Win 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub vk: i32,
    pub mods: i32,
}

/// The heart-rate overlay (`heartOverlay`, upstream PR #49): the pulse of AirPods Pro 3 above
/// games and other apps. Same names and limits as upstream, so its files round-trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeartOverlay {
    pub enabled: bool,
    /// Clicks pass through. Unlocked, the readout can be dragged.
    pub locked: bool,
    /// Where it was dragged to, in physical pixels of the virtual screen; `None` is `corner`.
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// "topLeft", "topRight", "bottomLeft" or "bottomRight" of the primary screen (not in upstream).
    pub corner: String,
    /// Percent, 50 to 300.
    pub scale: i32,
    /// Percent, 20 to 100.
    pub opacity: i32,
    /// "heartBpm", "bpm" or "graph".
    pub style: String,
    /// "fixed" (`color`) or "zones" (the colour follows the pulse).
    pub color_mode: String,
    /// "#RRGGBB".
    pub color: String,
    pub show_unit: bool,
    /// The heart beats at the measured pulse.
    pub pulse: bool,
    /// A dark rounded backdrop.
    pub background: bool,
    pub hide_when_no_reading: bool,
    /// Heart rate starts by itself when the AirPods attach while the overlay is on.
    pub auto_start: bool,
}

impl HeartOverlay {
    pub const CORNERS: [&str; 4] = ["topLeft", "topRight", "bottomLeft", "bottomRight"];
    pub const MIN_SCALE: i32 = 50;
    pub const MAX_SCALE: i32 = 300;
    pub const MIN_OPACITY: i32 = 20;
    pub const MAX_OPACITY: i32 = 100;

    /// Every field in its range; unknown names and colours fall back to the defaults.
    pub fn normalized(mut self) -> Self {
        let d = Self::default();
        self.scale = self.scale.clamp(Self::MIN_SCALE, Self::MAX_SCALE);
        self.opacity = self.opacity.clamp(Self::MIN_OPACITY, Self::MAX_OPACITY);
        if !matches!(self.style.as_str(), "heartBpm" | "bpm" | "graph") {
            self.style = d.style;
        }
        if !Self::CORNERS.contains(&self.corner.as_str()) {
            self.corner = d.corner;
        }
        if !matches!(self.color_mode.as_str(), "fixed" | "zones") {
            self.color_mode = d.color_mode;
        }
        if self.rgb().is_none() {
            self.color = d.color;
        }
        self
    }

    /// The fixed colour as 0xRRGGBB.
    pub fn rgb(&self) -> Option<u32> {
        let hex = self.color.strip_prefix('#').filter(|h| h.len() == 6)?;
        u32::from_str_radix(hex, 16).ok()
    }
}

impl Default for HeartOverlay {
    fn default() -> Self {
        Self {
            enabled: false,
            locked: true,
            x: None,
            y: None,
            corner: "topRight".into(),
            scale: 100,
            opacity: 100,
            style: "heartBpm".into(),
            color_mode: "fixed".into(),
            color: "#FF3B5C".into(),
            show_unit: true,
            pulse: true,
            background: true,
            hide_when_no_reading: false,
            auto_start: true,
        }
    }
}

/// Hotkeys (`hotkeys`): bindings are `None` until the user first changes one (the defaults apply).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotkeyConfig {
    pub bindings: Option<BTreeMap<String, Shortcut>>,
    pub sounds: bool,
}

impl Default for HotkeyConfig {
    fn default() -> Self { Self { bindings: None, sounds: true } }
}

/// The model a pair reported over AAP (0x1D), kept for pairs that are not attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceModel {
    pub number: String,
    pub name: String,
}

/// Features a pair has (`[Flags] DeviceCapabilities`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const LISTENING_MODE: u32 = 1 << 0;
    pub const ADAPTIVE: u32 = 1 << 1;
    pub const EAR_DETECTION: u32 = 1 << 2;
    pub const CONVERSATION_AWARENESS: u32 = 1 << 3;
    pub const ONE_BUD_ANC: u32 = 1 << 4;
    pub const PERSONALIZED_VOLUME: u32 = 1 << 5;
    pub const ALLOW_OFF: u32 = 1 << 6;
    pub const MIC_SIDE: u32 = 1 << 7;
    pub const PRESS_SPEED: u32 = 1 << 8;
    pub const HOLD_DURATION: u32 = 1 << 9;
    pub const TONE_VOLUME: u32 = 1 << 10;
    pub const HEARING_AID: u32 = 1 << 11;
    pub const HEART_RATE: u32 = 1 << 12;
    pub const MEDIA_ASSIST: u32 = 1 << 13;

    const NAMES: &'static [(u32, &'static str)] = &[
        (0, "None"),
        (Self::LISTENING_MODE, "ListeningMode"),
        (Self::ADAPTIVE, "Adaptive"),
        (Self::EAR_DETECTION, "EarDetection"),
        (Self::CONVERSATION_AWARENESS, "ConversationAwareness"),
        (Self::ONE_BUD_ANC, "OneBudAnc"),
        (Self::PERSONALIZED_VOLUME, "PersonalizedVolume"),
        (Self::ALLOW_OFF, "AllowOff"),
        (Self::MIC_SIDE, "MicSide"),
        (Self::PRESS_SPEED, "PressSpeed"),
        (Self::HOLD_DURATION, "HoldDuration"),
        (Self::TONE_VOLUME, "ToneVolume"),
        (Self::HEARING_AID, "HearingAid"),
        (Self::HEART_RATE, "HeartRate"),
        (Self::MEDIA_ASSIST, "MediaAssist"),
    ];

    pub fn has(self, flag: u32) -> bool { self.0 & flag == flag }
}

impl std::ops::BitOr for Capabilities {
    type Output = Capabilities;
    fn bitor(self, rhs: Capabilities) -> Capabilities { Capabilities(self.0 | rhs.0) }
}

/// Listening modes the stem's press and hold cycles through (`[Flags] StemModes`, setting 0x1A).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StemModes(pub u8);

impl StemModes {
    pub const OFF: u8 = 0x01;
    pub const NOISE_CANCELLATION: u8 = 0x02;
    pub const TRANSPARENCY: u8 = 0x04;
    pub const ADAPTIVE: u8 = 0x08;
    /// Apple's default: Noise Cancellation and Transparency.
    pub const DEFAULT: StemModes = StemModes(Self::NOISE_CANCELLATION | Self::TRANSPARENCY);

    const NAMES: &'static [(u32, &'static str)] =
        &[(0, "None"), (1, "Off"), (2, "NoiseCancellation"), (4, "Transparency"), (8, "Adaptive")];

    /// Only the four modes, and at least two of them.
    pub fn is_valid(self) -> bool { self.0 & !0x0F == 0 && self.0.count_ones() >= 2 }
}

/// Which bud's microphone is used (setting 0x01).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MicSide {
    #[default]
    Automatic = 0,
    Right = 1,
    Left = 2,
}

const MIC_SIDE_NAMES: &[(u32, &str)] = &[(0, "Automatic"), (1, "Right"), (2, "Left")];
const LISTENING_MODE_NAMES: &[(u32, &str)] = &[(1, "Off"), (2, "NoiseCancellation"), (3, "Transparency"), (4, "Adaptive")];
const PRESS_SPEED_NAMES: &[(u32, &str)] = &[(0, "Default"), (1, "Slower"), (2, "Slowest")];
const HOLD_DURATION_NAMES: &[(u32, &str)] = &[(0, "Default"), (1, "Shorter"), (2, "Shortest")];

/// The settings a pair last reported it keeps itself, for display while it is away. Enum fields
/// hold the AAP values (listening mode 1..=4, press speed and hold duration 0..=2).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PodSettings {
    pub listening_mode: Option<u8>,
    pub conversation_awareness: Option<bool>,
    pub personalized_volume: Option<bool>,
    pub one_bud_anc: Option<bool>,
    pub press_speed: Option<u8>,
    pub hold_duration: Option<u8>,
    pub tone_volume: Option<u8>,
    pub hearing_aid_enrolled: Option<bool>,
    pub hearing_aid_enabled: bool,
    pub media_assist_calls: Option<bool>,
    pub media_assist_media: Option<bool>,
}

/// A pair's proximity keys (from AAP), to read its BLE advertisements.
#[derive(Clone, PartialEq, Eq)]
pub struct ProximityKeys {
    pub irk: [u8; 16],
    pub enc_key: [u8; 16],
}

impl std::fmt::Debug for ProximityKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("ProximityKeys(..)") }
}

/// Everything in settings.json. Per-pair maps are keyed by Bluetooth address.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Settings {
    /// Last pair that attached.
    pub last_used: Option<u64>,
    pub ui: UiPrefs,
    pub mic: MicConfig,
    pub mixer: MixerConfig,
    pub hotkeys: HotkeyConfig,
    /// `None` while the file has no `heartOverlay` (the C# app's files then round-trip).
    pub heart_overlay: Option<HeartOverlay>,
    pub devices: BTreeMap<u64, HostSettings>,
    pub models: BTreeMap<u64, DeviceModel>,
    pub capabilities: BTreeMap<u64, Capabilities>,
    pub stem_modes: BTreeMap<u64, StemModes>,
    /// Missing means on.
    pub ear_detection: BTreeMap<u64, bool>,
    /// Missing means off.
    pub allow_off: BTreeMap<u64, bool>,
    /// The heart-rate switch (issue #34). Missing means off.
    pub heart_rate: BTreeMap<u64, bool>,
    pub mic_side: BTreeMap<u64, MicSide>,
    pub pod_settings: BTreeMap<u64, PodSettings>,
    /// Install date (UTC, ISO 8601 as .NET writes it) of each pair's Windows device entry.
    pub pairing_dates: BTreeMap<u64, String>,
}

// ---- reading ----------------------------------------------------------------------------------

/// Field readers that note what they had to skip.
struct Reader {
    warnings: Vec<String>,
}

impl Reader {
    fn warn(&mut self, w: String) { self.warnings.push(w); }

    fn bool(&mut self, o: &Map<String, Value>, key: &str, default: bool, at: &str) -> bool {
        match o.get(key) {
            None => default,
            Some(Value::Bool(b)) => *b,
            Some(v) => {
                self.warn(format!("{at}.{key}: {v} is not true or false, using {default}"));
                default
            }
        }
    }

    fn opt_bool(&mut self, o: &Map<String, Value>, key: &str, at: &str) -> Option<bool> {
        match o.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(v) => {
                self.warn(format!("{at}.{key}: {v} is not true or false, ignored"));
                None
            }
        }
    }

    fn string(&mut self, o: &Map<String, Value>, key: &str, default: &str, at: &str) -> String {
        match o.get(key) {
            None | Some(Value::Null) => default.into(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => {
                self.warn(format!("{at}.{key}: {v} is not text, using \"{default}\""));
                default.into()
            }
        }
    }

    fn heart_overlay(&mut self, v: Option<&Value>) -> Option<HeartOverlay> {
        let o = v?.as_object()?;
        let d = HeartOverlay::default();
        let at = "heartOverlay";
        let int = |r: &mut Self, key: &str, default: i32| r.int(o, key, at).and_then(|n| i32::try_from(n).ok()).unwrap_or(default);
        let h = HeartOverlay {
            enabled: self.bool(o, "enabled", d.enabled, at),
            locked: self.bool(o, "locked", d.locked, at),
            x: self.int(o, "x", at).and_then(|n| i32::try_from(n).ok()),
            y: self.int(o, "y", at).and_then(|n| i32::try_from(n).ok()),
            corner: self.string(o, "corner", &d.corner, at),
            scale: int(self, "scale", d.scale),
            opacity: int(self, "opacity", d.opacity),
            style: self.string(o, "style", &d.style, at),
            color_mode: self.string(o, "colorMode", &d.color_mode, at),
            color: self.string(o, "color", &d.color, at),
            show_unit: self.bool(o, "showUnit", d.show_unit, at),
            pulse: self.bool(o, "pulse", d.pulse, at),
            background: self.bool(o, "background", d.background, at),
            hide_when_no_reading: self.bool(o, "hideWhenNoReading", d.hide_when_no_reading, at),
            auto_start: self.bool(o, "autoStart", d.auto_start, at),
        };
        Some(h.normalized())
    }

    fn opt_string(o: &Map<String, Value>, key: &str) -> Option<String> { o.get(key).and_then(Value::as_str).map(str::to_owned) }

    fn int(&mut self, o: &Map<String, Value>, key: &str, at: &str) -> Option<i64> {
        match o.get(key) {
            None | Some(Value::Null) => None,
            Some(v) => v.as_i64().or_else(|| {
                self.warn(format!("{at}.{key}: {v} is not a whole number, ignored"));
                None
            }),
        }
    }

    fn opt_enum(&mut self, o: &Map<String, Value>, key: &str, names: &[(u32, &str)], at: &str) -> Option<u8> {
        match o.get(key) {
            None | Some(Value::Null) => None,
            Some(v) => dotnet::read_enum(v, names).map(|n| n as u8).or_else(|| {
                self.warn(format!("{at}.{key}: {v} unknown, ignored"));
                None
            }),
        }
    }

    /// The entries of a per-pair map whose keys are addresses, skipping bad keys.
    fn per_pair<'v>(&mut self, root: &'v Map<String, Value>, key: &str) -> Vec<(u64, &'v Value)> {
        let Some(map) = root.get(key) else { return Vec::new() };
        let Some(map) = map.as_object() else {
            if !map.is_null() {
                self.warn(format!("{key}: not an object, ignored"));
            }
            return Vec::new();
        };
        map.iter()
            .filter_map(|(k, v)| match mac::parse(k) {
                Some(a) if !v.is_null() => Some((a, v)),
                Some(_) => None,
                None => {
                    self.warn(format!("{key}: \"{k}\" is not a Bluetooth address, ignored"));
                    None
                }
            })
            .collect()
    }

    fn host(&mut self, v: &Value, at: &str) -> Option<HostSettings> {
        let Some(o) = v.as_object() else {
            self.warn(format!("{at}: not an object, ignored"));
            return None;
        };
        let d = HostSettings::default();
        let mic_mode = match o.get("micMode") {
            None | Some(Value::Null) => d.mic_mode,
            Some(Value::String(s)) => MicMode::parse_stored(s).unwrap_or_else(|| {
                self.warn(format!("{at}.micMode: \"{s}\" unknown, using Standard"));
                d.mic_mode
            }),
            Some(v) => {
                self.warn(format!("{at}.micMode: {v} unknown, using Standard"));
                d.mic_mode
            }
        };
        // Missing or 0 (what the C# reader leaves for a missing value) is the default.
        let duck = match self.int(o, "duckPercent", at) {
            None | Some(0) => DEFAULT_DUCK_PERCENT,
            Some(n) => {
                let clamped = n.clamp(MIN_DUCK_PERCENT.into(), MAX_DUCK_PERCENT.into()) as i32;
                if i64::from(clamped) != n {
                    self.warn(format!("{at}.duckPercent: {n} out of range, clamped to {clamped}"));
                }
                clamped
            }
        };
        Some(HostSettings {
            disable_hands_free: self.bool(o, "disableHandsFree", d.disable_hands_free, at),
            low_latency: self.bool(o, "lowLatency", d.low_latency, at),
            low_latency_mic: self.bool(o, "lowLatencyMic", d.low_latency_mic, at),
            mic_mode,
            duck_percent: duck,
            hd_voice: self.bool(o, "hdVoice", d.hd_voice, at),
        })
    }

    fn ui(&mut self, v: Option<&Value>) -> UiPrefs {
        let d = UiPrefs::default();
        let Some(o) = v.and_then(Value::as_object) else { return d };
        UiPrefs {
            theme: self.string(o, "theme", &d.theme, "ui"),
            use_accent: self.bool(o, "useAccent", d.use_accent, "ui"),
            show_case_popup: self.opt_bool(o, "showCasePopup", "ui"),
            language: self.string(o, "language", &d.language, "ui"),
            window_height: o.get("windowHeight").and_then(Value::as_f64).filter(|h| h.is_finite()).unwrap_or(d.window_height),
            first_run_done: self.bool(o, "firstRunDone", d.first_run_done, "ui"),
            dismissed_update: Self::opt_string(o, "dismissedUpdate"),
            mixer_hide_disconnected: self.bool(o, "mixerHideDisconnected", false, "ui"),
            mixer_hide_disabled: self.bool(o, "mixerHideDisabled", false, "ui"),
            connect_on_case_open: self.opt_bool(o, "connectOnCaseOpen", "ui"),
        }
    }

    // Each field falls back on its own, as in the C# LoadMic.
    fn mic(&mut self, v: Option<&Value>) -> MicConfig {
        let d = MicConfig::default();
        let Some(o) = v.and_then(Value::as_object) else { return d };
        let modes = o.get("modes").and_then(Value::as_array).and_then(|names| {
            let modes: Option<BTreeSet<_>> = names.iter().map(|n| n.as_str().and_then(MicMode::parse)).collect();
            modes.filter(|m| !m.is_empty())
        });
        let modes = modes.unwrap_or_else(|| {
            self.warn(format!("mic.modes: {} invalid, enabling all", o.get("modes").unwrap_or(&Value::Null)));
            d.modes.clone()
        });
        let models = MicMode::ALL.into_iter().map(|mode| {
            let id = o.get("models").and_then(|m| m.get(mode.key())).and_then(Value::as_str);
            let id = match id {
                Some(id) if mode.models().contains(&id) => id.to_string(),
                other => {
                    self.warn(format!("mic.models.{}: {} unknown, using {}", mode.key(), other.unwrap_or("none"), mode.default_model()));
                    mode.default_model().to_string()
                }
            };
            (mode, id)
        }).collect();
        let enhancement = Self::opt_string(o, "enhancement").filter(|e| {
            let known = ENHANCEMENTS.contains(&e.as_str());
            if !known {
                self.warn(format!("mic.enhancement: {e} unknown, using Off"));
            }
            known
        });
        MicConfig { modes, models, enhancement }
    }

    fn mixer(&mut self, v: Option<&Value>) -> MixerConfig {
        let Some(o) = v.and_then(Value::as_object) else { return MixerConfig::default() };
        let mut sources: Vec<String> = Vec::new();
        for id in o.get("sources").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !sources.iter().any(|s| s == id) {
                sources.push(id.to_string());
            }
        }
        let volumes = o.get("volumes").and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(id, v)| v.as_i64().map(|v| (id.clone(), v.clamp(0, 100) as i32)))
            .collect();
        MixerConfig { sources, volumes, enabled: self.bool(o, "enabled", true, "mixer") }
    }

    fn hotkeys(&mut self, v: Option<&Value>) -> HotkeyConfig {
        let Some(o) = v.and_then(Value::as_object) else { return HotkeyConfig::default() };
        let bindings = o.get("bindings").and_then(Value::as_object).map(|b| {
            b.iter().filter_map(|(action, s)| {
                let vk = s.get("vk").and_then(Value::as_i64)?;
                let mods = s.get("mods").and_then(Value::as_i64)?;
                // Out-of-range or null shortcuts are dropped, as in the C# LoadHotkeys.
                ((1..0xFF).contains(&vk) && (0..=0xF).contains(&mods))
                    .then(|| (action.clone(), Shortcut { vk: vk as i32, mods: mods as i32 }))
            }).collect()
        });
        HotkeyConfig { bindings, sounds: self.bool(o, "sounds", true, "hotkeys") }
    }

    fn pod(&mut self, v: &Value, at: &str) -> Option<PodSettings> {
        let o = v.as_object()?;
        Some(PodSettings {
            listening_mode: self.opt_enum(o, "listeningMode", LISTENING_MODE_NAMES, at),
            conversation_awareness: self.opt_bool(o, "conversationAwareness", at),
            personalized_volume: self.opt_bool(o, "personalizedVolume", at),
            one_bud_anc: self.opt_bool(o, "oneBudAnc", at),
            press_speed: self.opt_enum(o, "pressSpeed", PRESS_SPEED_NAMES, at),
            hold_duration: self.opt_enum(o, "holdDuration", HOLD_DURATION_NAMES, at),
            tone_volume: self.int(o, "toneVolume", at).and_then(|n| u8::try_from(n).ok()),
            hearing_aid_enrolled: self.opt_bool(o, "hearingAidEnrolled", at),
            hearing_aid_enabled: self.bool(o, "hearingAidEnabled", false, at),
            media_assist_calls: self.opt_bool(o, "mediaAssistCalls", at),
            media_assist_media: self.opt_bool(o, "mediaAssistMedia", at),
        })
    }
}

/// settings.json could not be read at all.
#[derive(Debug)]
pub enum LoadError {
    Json(serde_json::Error),
    NotAnObject,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(e) => write!(f, "not JSON: {e}"),
            Self::NotAnObject => write!(f, "not a JSON object"),
        }
    }
}

impl std::error::Error for LoadError {}

impl Settings {
    /// Reads settings.json text. The warnings name each value that fell back to its default.
    pub fn from_json(text: &str) -> Result<(Self, Vec<String>), LoadError> {
        let root: Value = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).map_err(LoadError::Json)?;
        let Value::Object(root) = root else { return Err(LoadError::NotAnObject) };
        let mut r = Reader { warnings: Vec::new() };
        let mut s = Settings {
            last_used: root.get("lastUsed").and_then(Value::as_str).and_then(mac::parse),
            ui: r.ui(root.get("ui")),
            mic: r.mic(root.get("mic")),
            mixer: r.mixer(root.get("mixer")),
            hotkeys: r.hotkeys(root.get("hotkeys")),
            heart_overlay: r.heart_overlay(root.get("heartOverlay")),
            ..Settings::default()
        };
        for (a, v) in r.per_pair(&root, "devices") {
            if let Some(h) = r.host(v, &format!("devices.{}", mac::format(a))) {
                s.devices.insert(a, h);
            }
        }
        for (a, v) in r.per_pair(&root, "models") {
            match (v.get("number").and_then(Value::as_str), v.get("name").and_then(Value::as_str)) {
                (Some(number), Some(name)) => {
                    s.models.insert(a, DeviceModel { number: number.into(), name: name.into() });
                }
                _ => r.warn(format!("models.{}: needs a number and a name, ignored", mac::format(a))),
            }
        }
        for (a, v) in r.per_pair(&root, "capabilities") {
            match dotnet::read_flags(v, Capabilities::NAMES) {
                Some(c) => {
                    s.capabilities.insert(a, Capabilities(c));
                }
                None => r.warn(format!("capabilities.{}: {v} unknown, ignored", mac::format(a))),
            }
        }
        for (a, v) in r.per_pair(&root, "stemModes") {
            match dotnet::read_flags(v, StemModes::NAMES).and_then(|m| u8::try_from(m).ok()).map(StemModes) {
                Some(m) if m.is_valid() => {
                    s.stem_modes.insert(a, m);
                }
                _ => r.warn(format!("stemModes.{}: {v} invalid (needs 2+ of Off, NC, Transparency, Adaptive), using the default", mac::format(a))),
            }
        }
        for (key, map) in [("earDetection", &mut s.ear_detection), ("allowOff", &mut s.allow_off), ("heartRate", &mut s.heart_rate)] {
            for (a, v) in r.per_pair(&root, key) {
                match v.as_bool() {
                    Some(b) => {
                        map.insert(a, b);
                    }
                    None => r.warn(format!("{key}.{}: {v} is not true or false, ignored", mac::format(a))),
                }
            }
        }
        for (a, v) in r.per_pair(&root, "micSide") {
            match dotnet::read_enum(v, MIC_SIDE_NAMES) {
                Some(0) => {
                    s.mic_side.insert(a, MicSide::Automatic);
                }
                Some(1) => {
                    s.mic_side.insert(a, MicSide::Right);
                }
                Some(2) => {
                    s.mic_side.insert(a, MicSide::Left);
                }
                _ => r.warn(format!("micSide.{}: {v} invalid, using Automatic", mac::format(a))),
            }
        }
        for (a, v) in r.per_pair(&root, "podSettings") {
            let at = format!("podSettings.{}", mac::format(a));
            if let Some(p) = r.pod(v, &at) {
                s.pod_settings.insert(a, p);
            }
        }
        for (a, v) in r.per_pair(&root, "pairingDates") {
            if let Some(d) = v.as_str() {
                s.pairing_dates.insert(a, d.to_string());
            }
        }
        Ok((s, r.warnings))
    }

    /// Imports the first versions' `%UserProfile%\.wpods\device_settings.jsonl` (one JSON object a line).
    pub fn from_legacy(text: &str) -> Self {
        let mut s = Settings::default();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(Value::Object(o)) = serde_json::from_str::<Value>(line) else { continue };
            let Some(address) = o.get("mac").and_then(Value::as_str).and_then(mac::parse) else { continue };
            s.devices.insert(address, HostSettings {
                disable_hands_free: o.get("disableHandsFreeMode").and_then(Value::as_bool).unwrap_or(true),
                low_latency_mic: o.get("lowLatencyMode").and_then(Value::as_bool).unwrap_or(false),
                mic_mode: if o.get("micMode").and_then(Value::as_str) == Some("noiseCancelling") { MicMode::VoiceIsolation } else { MicMode::Standard },
                ..HostSettings::default()
            });
        }
        s
    }

    /// settings.json text, as the C# writer lays it out.
    pub fn to_json(&self) -> String {
        let mut root = Map::new();
        root.insert("lastUsed".into(), self.last_used.map_or(Value::Null, |a| mac::format(a).into()));
        root.insert("ui".into(), ui_json(&self.ui));
        root.insert("mic".into(), mic_json(&self.mic));
        root.insert("mixer".into(), Value::Object(Map::from_iter([
            ("sources".into(), Value::from(self.mixer.sources.clone())),
            ("volumes".into(), Value::Object(self.mixer.volumes.iter().map(|(k, v)| (k.clone(), Value::from(*v))).collect())),
            ("enabled".into(), Value::from(self.mixer.enabled)),
        ])));
        root.insert("hotkeys".into(), Value::Object(Map::from_iter([
            ("bindings".into(), self.hotkeys.bindings.as_ref().map_or(Value::Null, |b| {
                Value::Object(b.iter().map(|(k, s)| {
                    (k.clone(), Value::Object(Map::from_iter([("vk".into(), s.vk.into()), ("mods".into(), s.mods.into())])))
                }).collect())
            })),
            ("sounds".into(), Value::from(self.hotkeys.sounds)),
        ])));
        if let Some(h) = &self.heart_overlay {
            root.insert("heartOverlay".into(), heart_overlay_json(h));
        }
        root.insert("devices".into(), per_pair_json(&self.devices, host_json));
        root.insert("models".into(), per_pair_json(&self.models, |m| {
            Value::Object(Map::from_iter([("number".into(), m.number.clone().into()), ("name".into(), m.name.clone().into())]))
        }));
        root.insert("capabilities".into(), per_pair_json(&self.capabilities, |c| dotnet::write_flags(c.0, Capabilities::NAMES)));
        root.insert("stemModes".into(), per_pair_json(&self.stem_modes, |m| dotnet::write_flags(m.0.into(), StemModes::NAMES)));
        root.insert("earDetection".into(), per_pair_json(&self.ear_detection, |b| Value::from(*b)));
        root.insert("allowOff".into(), per_pair_json(&self.allow_off, |b| Value::from(*b)));
        // Ours only (the C# app has no such field): written once set, so its files round-trip.
        if !self.heart_rate.is_empty() {
            root.insert("heartRate".into(), per_pair_json(&self.heart_rate, |b| Value::from(*b)));
        }
        root.insert("micSide".into(), per_pair_json(&self.mic_side, |m| dotnet::write_enum(*m as u32, MIC_SIDE_NAMES)));
        root.insert("podSettings".into(), per_pair_json(&self.pod_settings, pod_json));
        root.insert("pairingDates".into(), per_pair_json(&self.pairing_dates, |d| Value::from(d.clone())));
        let text = serde_json::to_string_pretty(&Value::Object(root)).expect("settings serialize");
        dotnet_escape(&text).replace('\n', "\r\n")
    }
}

/// Escapes what .NET's default `JavaScriptEncoder` escapes: everything outside ASCII and the
/// HTML-sensitive `< > & ' + \``, as `\uXXXX` in uppercase hex. Outside strings the JSON text
/// holds none of these characters, so the whole text can be passed.
fn dotnet_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() && !matches!(c, '<' | '>' | '&' | '\'' | '+' | '`') {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for u in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{u:04X}"));
            }
        }
    }
    out
}

fn per_pair_json<T>(map: &BTreeMap<u64, T>, f: impl Fn(&T) -> Value) -> Value {
    Value::Object(map.iter().map(|(a, v)| (mac::format(*a), f(v))).collect())
}

/// A whole number of DIPs is written as an integer, as .NET writes 640.0.
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 { Value::from(n as i64) } else { Value::from(n) }
}

fn opt<T: Into<Value>>(v: Option<T>) -> Value { v.map_or(Value::Null, Into::into) }

fn heart_overlay_json(h: &HeartOverlay) -> Value {
    Value::Object(Map::from_iter([
        ("enabled".into(), h.enabled.into()),
        ("locked".into(), h.locked.into()),
        ("x".into(), opt(h.x)),
        ("y".into(), opt(h.y)),
        ("corner".into(), h.corner.clone().into()),
        ("scale".into(), h.scale.into()),
        ("opacity".into(), h.opacity.into()),
        ("style".into(), h.style.clone().into()),
        ("colorMode".into(), h.color_mode.clone().into()),
        ("color".into(), h.color.clone().into()),
        ("showUnit".into(), h.show_unit.into()),
        ("pulse".into(), h.pulse.into()),
        ("background".into(), h.background.into()),
        ("hideWhenNoReading".into(), h.hide_when_no_reading.into()),
        ("autoStart".into(), h.auto_start.into()),
    ]))
}

fn ui_json(u: &UiPrefs) -> Value {
    let mut map = Map::from_iter([
        ("theme".into(), u.theme.clone().into()),
        ("useAccent".into(), u.use_accent.into()),
        ("showCasePopup".into(), opt(u.show_case_popup)),
        ("language".into(), u.language.clone().into()),
        ("windowHeight".into(), number(u.window_height)),
        ("firstRunDone".into(), u.first_run_done.into()),
        ("dismissedUpdate".into(), opt(u.dismissed_update.clone())),
        ("mixerHideDisconnected".into(), u.mixer_hide_disconnected.into()),
        ("mixerHideDisabled".into(), u.mixer_hide_disabled.into()),
    ]);
    // Ours only: written once set, so the C# app's files round-trip.
    if let Some(on) = u.connect_on_case_open {
        map.insert("connectOnCaseOpen".into(), on.into());
    }
    Value::Object(map)
}

fn mic_json(m: &MicConfig) -> Value {
    let modes: Vec<Value> = MicMode::ALL.into_iter().filter(|x| m.modes.contains(x)).map(|x| x.key().into()).collect();
    let models: Map<String, Value> = MicMode::ALL.into_iter()
        .map(|x| (x.key().to_string(), m.models.get(&x).map_or(x.default_model(), String::as_str).into()))
        .collect();
    Value::Object(Map::from_iter([
        ("modes".into(), Value::Array(modes)),
        ("models".into(), Value::Object(models)),
        ("enhancement".into(), opt(m.enhancement.clone())),
    ]))
}

fn host_json(h: &HostSettings) -> Value {
    Value::Object(Map::from_iter([
        ("disableHandsFree".into(), h.disable_hands_free.into()),
        ("lowLatency".into(), h.low_latency.into()),
        ("lowLatencyMic".into(), h.low_latency_mic.into()),
        ("micMode".into(), h.mic_mode.name().into()),
        ("duckPercent".into(), h.duck_percent.into()),
        ("hdVoice".into(), h.hd_voice.into()),
    ]))
}

fn pod_json(p: &PodSettings) -> Value {
    let named = |v: Option<u8>, names| v.map_or(Value::Null, |v| dotnet::write_enum(v.into(), names));
    Value::Object(Map::from_iter([
        ("listeningMode".into(), named(p.listening_mode, LISTENING_MODE_NAMES)),
        ("conversationAwareness".into(), opt(p.conversation_awareness)),
        ("personalizedVolume".into(), opt(p.personalized_volume)),
        ("oneBudAnc".into(), opt(p.one_bud_anc)),
        ("pressSpeed".into(), named(p.press_speed, PRESS_SPEED_NAMES)),
        ("holdDuration".into(), named(p.hold_duration, HOLD_DURATION_NAMES)),
        ("toneVolume".into(), opt(p.tone_volume)),
        ("hearingAidEnrolled".into(), opt(p.hearing_aid_enrolled)),
        ("hearingAidEnabled".into(), p.hearing_aid_enabled.into()),
        ("mediaAssistCalls".into(), opt(p.media_assist_calls)),
        ("mediaAssistMedia".into(), opt(p.media_assist_media)),
    ]))
}

// ---- keys.bin -----------------------------------------------------------------------------------

const KEY_RECORD: usize = 8 + 16 + 16;

/// keys.bin's plain text (after DPAPI): records of address u64 LE, IRK, ENC_KEY.
pub fn parse_keys(plain: &[u8]) -> BTreeMap<u64, ProximityKeys> {
    let (records, _) = plain.as_chunks::<KEY_RECORD>();
    records.iter().map(|r| {
        let (address, keys) = r.split_first_chunk::<8>().unwrap();
        let (irk, enc_key) = keys.split_first_chunk::<16>().unwrap();
        (u64::from_le_bytes(*address), ProximityKeys { irk: *irk, enc_key: enc_key.try_into().unwrap() })
    }).collect()
}

pub fn keys_plain(keys: &BTreeMap<u64, ProximityKeys>) -> Vec<u8> {
    let mut plain = Vec::with_capacity(keys.len() * KEY_RECORD);
    for (address, k) in keys {
        plain.extend_from_slice(&address.to_le_bytes());
        plain.extend_from_slice(&k.irk);
        plain.extend_from_slice(&k.enc_key);
    }
    plain
}

// ---- pairing dates -----------------------------------------------------------------------------

const TICKS_PER_DAY: u64 = 864_000_000_000;
/// Days from 1601-01-01 (FILETIME's epoch) to 1970-01-01.
const DAYS_1601_TO_1970: i64 = 134_774;

/// A FILETIME (100 ns since 1601-01-01 UTC) as System.Text.Json writes a UTC `DateTime`:
/// `2025-01-15T10:20:30.1234567Z`, trailing zeros of the fraction dropped.
pub fn pairing_date_text(filetime: u64) -> String {
    let days = (filetime / TICKS_PER_DAY) as i64 - DAYS_1601_TO_1970;
    let rest = filetime % TICKS_PER_DAY;
    let (y, m, d) = civil_from_days(days);
    let seconds = rest / 10_000_000;
    let fraction = rest % 10_000_000;
    let mut text = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60);
    if fraction != 0 {
        let digits = format!("{fraction:07}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    text.push('Z');
    text
}

/// Reads a date [`pairing_date_text`] or the C# app wrote, as a FILETIME; `None` if malformed.
pub fn parse_pairing_date(text: &str) -> Option<u64> {
    let text = text.strip_suffix('Z').or_else(|| text.strip_suffix("+00:00")).unwrap_or(text);
    let (date, time) = text.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut t = clock.splitn(3, ':').map(|p| p.parse::<u64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || h > 23 || min > 59 || sec > 59 || fraction.len() > 7 {
        return None;
    }
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ticks = if fraction.is_empty() { 0 } else { format!("{fraction:0<7}").parse::<u64>().ok()? };
    let days = u64::try_from(days_from_civil(y, m, day) + DAYS_1601_TO_1970).ok()?;
    Some(days * TICKS_PER_DAY + (h * 3600 + min * 60 + sec) * 10_000_000 + ticks)
}

// Howard Hinnant's civil calendar algorithms, days relative to 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

// ---- the store on disk --------------------------------------------------------------------------

/// The settings folder and its two files. Not synchronized: the app owns it behind one lock.
pub struct SettingsStore {
    dir: PathBuf,
    pub settings: Settings,
    pub keys: BTreeMap<u64, ProximityKeys>,
    /// settings.json exists but could not be read, so every setting is the default.
    pub load_failed: bool,
    /// Values that fell back to their defaults while loading, for the log.
    pub warnings: Vec<String>,
}

impl SettingsStore {
    /// `%LOCALAPPDATA%\WPods`.
    pub fn default_dir() -> Option<PathBuf> { std::env::var_os("LOCALAPPDATA").map(|d| Path::new(&d).join("WPods")) }

    /// `%USERPROFILE%\.wpods\device_settings.jsonl`, the first versions' settings.
    pub fn legacy_file() -> Option<PathBuf> {
        std::env::var_os("USERPROFILE").map(|d| Path::new(&d).join(".wpods").join("device_settings.jsonl"))
    }

    pub fn settings_path(&self) -> PathBuf { self.dir.join("settings.json") }
    pub fn keys_path(&self) -> PathBuf { self.dir.join("keys.bin") }

    /// Loads the folder. `unprotect` decrypts keys.bin (DPAPI on Windows); `None` from it leaves no keys.
    /// Without settings.json, the legacy file is imported once and saved.
    pub fn open(dir: impl Into<PathBuf>, legacy: Option<&Path>, unprotect: impl FnOnce(&[u8]) -> Option<Vec<u8>>) -> Self {
        let mut store = SettingsStore { dir: dir.into(), settings: Settings::default(), keys: BTreeMap::new(), load_failed: false, warnings: Vec::new() };
        let path = store.settings_path();
        match fs::read_to_string(&path) {
            Ok(text) => match Settings::from_json(&text) {
                Ok((s, w)) => {
                    store.settings = s;
                    store.warnings = w;
                }
                Err(e) => {
                    store.load_failed = true;
                    store.warnings.push(format!("settings.json unreadable ({e}), using defaults"));
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(text) = legacy.and_then(|l| fs::read_to_string(l).ok()) {
                    store.settings = Settings::from_legacy(&text);
                    if let Err(e) = store.save() {
                        store.warnings.push(format!("migrated settings not saved: {e}"));
                    }
                }
            }
            Err(e) => {
                store.load_failed = true;
                store.warnings.push(format!("settings.json unreadable ({e}), using defaults"));
            }
        }
        if let Ok(sealed) = fs::read(store.keys_path()) {
            match unprotect(&sealed) {
                Some(mut plain) => {
                    store.keys = parse_keys(&plain);
                    plain.fill(0);
                }
                None => store.warnings.push("keys.bin could not be decrypted".into()),
            }
        }
        store
    }

    pub fn save(&self) -> io::Result<()> { write_atomic(&self.settings_path(), self.settings.to_json().as_bytes()) }

    /// Writes keys.bin; `protect` encrypts it (DPAPI on Windows).
    pub fn save_keys(&self, protect: impl FnOnce(&[u8]) -> Option<Vec<u8>>) -> io::Result<()> {
        let mut plain = keys_plain(&self.keys);
        let sealed = protect(&plain);
        plain.fill(0);
        let sealed = sealed.ok_or_else(|| io::Error::other("keys could not be encrypted"))?;
        write_atomic(&self.keys_path(), &sealed)
    }
}

/// Writes `data` to a temporary file, flushes it to disk, then renames it over `path`: after a
/// power loss NTFS can keep a rename but lose unflushed data.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut f = fs::File::create(&temp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&temp, path)
}

#[cfg(test)]
mod tests;
