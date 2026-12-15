//! Global hotkeys (`Hotkeys.cs`, `TrayApp.Hotkeys.cs`). An action is "setting.verb"; actions on
//! different settings may share a shortcut and all run, except noise control with a mic mode.
//! Turn on and Turn off of one setting on one shortcut switch between them. Each press shows the
//! OSD with one line per setting it changed, and with "Play sounds" on, the first group's sound.
//! While the Hotkeys page records a shortcut, every hotkey is let go so its keys reach the page.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use rune::{AppHandle, ShortcutId};
use wair_core::device::{DeviceState, EarStatus, ListeningMode};
use wair_core::models;
use wair_core::settings::{Capabilities, HotkeyConfig, MicConfig, MicMode, Shortcut, StemModes};
use wair_win::runtime::{Connected, Runtime};

use crate::State;
use crate::backend::{self, Core, Snapshot};
use crate::i18n::t;
use crate::osd::{self, Item, Tone};
use crate::sounds::{self, Cue};
use crate::ui;

/// Every action, in the order a shortcut's groups run (and the first one's sound plays).
pub const ACTIONS: [&str; 26] = [
    "noise.cycle", "noise.off", "noise.transparency", "noise.adaptive", "noise.noiseCancellation",
    "mic.cycle", "mic.standard", "mic.voiceIsolation", "mic.wideSpectrum",
    "mixer.on", "mixer.off", "lowLatency.on", "lowLatency.off", "lowLatencyMic.on", "lowLatencyMic.off",
    "handsFree.on", "handsFree.off", "conversation.on", "conversation.off", "hearingAid.on", "hearingAid.off",
    "mediaAssist.on", "mediaAssist.off", "connection.on", "connection.off",
    "window.toggle",
];

pub const ALT: i32 = 1;
pub const CTRL: i32 = 2;
pub const SHIFT: i32 = 4;
pub const WIN: i32 = 8;

/// The C# app's Win+Shift+A for the nearby popup.
const POPUP: Shortcut = Shortcut { vk: 0x41, mods: WIN | SHIFT };

/// Win+Alt combinations are rarely used by apps. Low mic latency gets one key for both, so it
/// toggles.
fn defaults() -> Vec<(&'static str, Shortcut)> {
    let key = |vk| Shortcut { vk, mods: WIN | ALT };
    vec![("noise.cycle", key(0x4E)), ("mic.cycle", key(0x56)), ("lowLatencyMic.on", key(0x4C)), ("lowLatencyMic.off", key(0x4C))]
}

/// The stored bindings, or the defaults while the user never changed one; unknown actions are
/// left out.
pub fn effective(config: &HotkeyConfig) -> Vec<(&'static str, Shortcut)> {
    match &config.bindings {
        None => defaults(),
        Some(b) => ACTIONS.iter().filter_map(|&a| b.get(a).map(|&s| (a, s))).collect(),
    }
}

/// "noise" for "noise.cycle".
pub fn setting_of(action: &str) -> &str { action.split_once('.').map_or(action, |(s, _)| s) }

/// The actions that work in limited mode (an adapter AAP cannot use): none of them needs AAP.
pub fn works_limited(action: &str) -> bool { matches!(setting_of(action), "connection" | "mixer" | "lowLatency" | "window") }

/// Why a bound hotkey may not run as set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Turn on and Turn off of one setting share it: it switches between them.
    Toggle,
    /// Shared with another action on the same setting: neither runs.
    Conflict,
    /// Windows or another app registered it first.
    Taken,
    /// The nearby popup's Win+Shift+A.
    Reserved,
}

/// One shortcut and what it runs: one group per setting, in [`ACTIONS`] order.
#[derive(Debug, PartialEq)]
pub struct Binding {
    pub shortcut: Shortcut,
    pub groups: Vec<Vec<&'static str>>,
}

fn groups(actions: &[&'static str]) -> Vec<Vec<&'static str>> {
    let mut out: Vec<Vec<&'static str>> = Vec::new();
    for &a in ACTIONS.iter().filter(|a| actions.contains(a)) {
        match out.iter_mut().find(|g| setting_of(g[0]) == setting_of(a)) {
            Some(g) => g.push(a),
            None => out.push(vec![a]),
        }
    }
    out
}

fn is_toggle_pair(group: &[&str]) -> bool {
    group.len() == 2 && group.iter().any(|a| a.ends_with(".on")) && group.iter().any(|a| a.ends_with(".off"))
}

/// The shortcuts to register and every bound action's status.
pub fn plan(bindings: &[(&'static str, Shortcut)]) -> (Vec<Binding>, Vec<(&'static str, Status)>) {
    let mut by_shortcut: Vec<(Shortcut, Vec<&'static str>)> = Vec::new();
    for &(action, shortcut) in bindings {
        match by_shortcut.iter_mut().find(|(s, _)| *s == shortcut) {
            Some((_, actions)) => actions.push(action),
            None => by_shortcut.push((shortcut, vec![action])),
        }
    }
    let mut status = Vec::new();
    let mut out = Vec::new();
    for (shortcut, actions) in by_shortcut {
        let gs = groups(&actions);
        // The AirPods' chime would hide the mic mode's sound.
        let noise_and_mic = gs.iter().any(|g| setting_of(g[0]) == "noise") && gs.iter().any(|g| setting_of(g[0]) == "mic");
        for g in &gs {
            let s = if shortcut == POPUP {
                Status::Reserved
            } else if noise_and_mic && matches!(setting_of(g[0]), "noise" | "mic") {
                Status::Conflict
            } else if g.len() == 1 {
                Status::Ok
            } else if is_toggle_pair(g) {
                Status::Toggle
            } else {
                Status::Conflict
            };
            status.extend(g.iter().map(|&a| (a, s)));
        }
        if shortcut != POPUP {
            out.push(Binding { shortcut, groups: gs });
        }
    }
    (out, status)
}

/// The accelerator Rune parses for a Win32 shortcut, if it has a name for the key.
pub fn accelerator(s: Shortcut) -> Option<String> { accelerator_in(s, wair_win::keyboard::scan_code) }

/// Rune names a key by where it sits (its US name) and registers the key there, so letters,
/// digits and punctuation, which move with the layout, go through `scan_of`: the scan code of
/// the key that types the virtual key in the active layout (on AZERTY, A is the US Q key).
fn accelerator_in(s: Shortcut, scan_of: impl Fn(i32) -> Option<u32>) -> Option<String> {
    let key = match s.vk {
        0x41..=0x5A | 0x30..=0x39 | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2 => place_name(scan_of(s.vk)?)?.to_string(),
        0x70..=0x87 => format!("f{}", s.vk - 0x6F),
        0x08 => "backspace".into(),
        0x09 => "tab".into(),
        0x0D => "enter".into(),
        0x1B => "escape".into(),
        0x20 => "space".into(),
        0x21 => "pageup".into(),
        0x22 => "pagedown".into(),
        0x23 => "end".into(),
        0x24 => "home".into(),
        0x25 => "left".into(),
        0x26 => "up".into(),
        0x27 => "right".into(),
        0x28 => "down".into(),
        0x2C => "printscreen".into(),
        0x2D => "insert".into(),
        0x2E => "delete".into(),
        _ => return None,
    };
    let mut parts: Vec<&str> = [(CTRL, "ctrl"), (ALT, "alt"), (SHIFT, "shift"), (WIN, "super")]
        .into_iter()
        .filter(|(bit, _)| s.mods & bit != 0)
        .map(|(_, name)| name)
        .collect();
    parts.push(&key);
    Some(parts.join("+"))
}

/// Rune's name for the key at a scan code, for the keys that move with the layout.
fn place_name(scan: u32) -> Option<&'static str> {
    const ROW_Q: [&str; 10] = ["q", "w", "e", "r", "t", "y", "u", "i", "o", "p"];
    const ROW_A: [&str; 9] = ["a", "s", "d", "f", "g", "h", "j", "k", "l"];
    const ROW_Z: [&str; 7] = ["z", "x", "c", "v", "b", "n", "m"];
    const DIGITS: [&str; 10] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"];
    let at = |row: &[&'static str], first: u32| row.get(usize::try_from(scan.checked_sub(first)?).ok()?).copied();
    Some(match scan {
        0x02..=0x0B => at(&DIGITS, 0x02)?,
        0x10..=0x19 => at(&ROW_Q, 0x10)?,
        0x1E..=0x26 => at(&ROW_A, 0x1E)?,
        0x2C..=0x32 => at(&ROW_Z, 0x2C)?,
        0x0C => "minus",
        0x0D => "equal",
        0x1A => "bracketleft",
        0x1B => "bracketright",
        0x27 => "semicolon",
        0x28 => "quote",
        0x29 => "backquote",
        0x2B => "backslash",
        0x33 => "comma",
        0x34 => "period",
        0x35 => "slash",
        // The key between left Shift and Z (0x56) has no name in Rune: it cannot be registered.
        _ => return None,
    })
}

// ---- registration ------------------------------------------------------------------------------

struct Registered {
    ids: Vec<ShortcutId>,
    bindings: Vec<Binding>,
    status: Vec<(&'static str, Status)>,
}

static REGISTERED: Mutex<Option<Registered>> = Mutex::new(None);
static MAIN: OnceLock<AppHandle<State>> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

fn unregister(main: &AppHandle<State>, registered: &mut Option<Registered>) {
    if let Some(old) = registered.take() {
        for id in old.ids {
            if let Err(e) = main.unregister_shortcut(id) {
                log::warn!("hotkeys: unregister: {e:?}");
            }
        }
    }
}

/// Registers the bindings again after a change on the Hotkeys page, on the app thread.
pub fn reapply(config: &HotkeyConfig) {
    if let Some(main) = MAIN.get() {
        apply(main, config);
    }
}

/// Lets go of every hotkey while the Hotkeys page records one (`Hotkeys.Pause`); registering
/// them again afterwards tells which ones another app took meanwhile.
pub fn pause(recording: bool, config: &HotkeyConfig) {
    let Some(main) = MAIN.get() else { return };
    if recording {
        let mut registered = lock(&REGISTERED);
        let status = registered.as_ref().map(|r| r.status.clone()).unwrap_or_default();
        unregister(main, &mut registered);
        // The statuses stay for the page meanwhile.
        *registered = Some(Registered { ids: Vec::new(), bindings: Vec::new(), status });
        log::info!("hotkeys: paused while recording");
    } else {
        apply(main, config);
    }
}

/// Registers the bindings, replacing the ones registered before. Runs on the app thread, after
/// the host started.
pub fn apply(main: &AppHandle<State>, config: &HotkeyConfig) {
    MAIN.set(main.clone()).ok();
    let mut registered = lock(&REGISTERED);
    unregister(main, &mut registered);
    let (bindings, mut status) = plan(&effective(config));
    let mut ids = Vec::new();
    for (index, b) in bindings.iter().enumerate() {
        let parsed = accelerator(b.shortcut).and_then(|a| a.parse::<rune::Shortcut>().ok());
        let result = parsed.map(|sc| main.register_shortcut(sc, move |_: &mut State, _| press(index)));
        match result {
            Some(Ok(id)) => ids.push(id),
            other => {
                log::info!("hotkeys: vk 0x{:02X} mods {} not registered: {:?}", b.shortcut.vk, b.shortcut.mods, other.map(|r| r.err()));
                for a in b.groups.iter().flatten() {
                    if let Some(s) = status.iter_mut().find(|(x, _)| x == a) {
                        s.1 = Status::Taken;
                    }
                }
            }
        }
    }
    log::info!("hotkeys: {} shortcut(s) registered", ids.len());
    *registered = Some(Registered { ids, bindings, status });
}

/// A bound action's status, as last applied.
pub fn status_of(action: &str) -> Option<Status> {
    lock(&REGISTERED).as_ref()?.status.iter().find(|(a, _)| *a == action).map(|(_, s)| *s)
}

// ---- running ----------------------------------------------------------------------------------

fn fail(title: &str, key: &str) -> Item { Item::new(&ui::WARN16, title, t(key), Tone::Fail) }

/// A shortcut was pressed: runs its groups that do not conflict.
fn press(index: usize) {
    let (groups, conflicted) = {
        let registered = lock(&REGISTERED);
        let Some(r) = registered.as_ref() else { return };
        let Some(b) = r.bindings.get(index) else { return };
        let conflict = |a: &str| r.status.iter().any(|(x, s)| *x == a && *s == Status::Conflict);
        let run: Vec<Vec<&'static str>> = b.groups.iter().filter(|g| !conflict(g[0])).cloned().collect();
        (run, has_conflict(&b.groups, &r.status))
    };
    log::info!("hotkeys: pressed {groups:?}{}", if conflicted { " (conflicting actions skipped)" } else { "" });
    if groups.is_empty() && conflicted {
        osd::show(vec![fail(&t("app.name"), "osd.conflict")]);
        if let Some(core) = backend::get()
            && core.profile().lock().settings.hotkeys.sounds
        {
            sounds::play(Cue::Error);
        }
        return;
    }
    let mut rest = Vec::new();
    for g in groups {
        if setting_of(g[0]) == "window" {
            toggle_main();
        } else {
            rest.push(g);
        }
    }
    if rest.is_empty() {
        return;
    }
    match backend::get() {
        Some(core) => core.spawn("hotkey", move |core, rt| run(core, rt, rest)),
        None => osd::show(vec![fail(&t("app.name"), "osd.notConnected")]),
    }
}

/// Runs one action as its hotkey would, with its notification (`--listening-mode` from a second launch).
pub fn run_action(action: &'static str) {
    log::info!("hotkeys: {action} asked by another launch");
    match backend::get() {
        Some(core) => core.spawn("hotkey", move |core, rt| run(core, rt, vec![vec![action]])),
        None => osd::show(vec![fail(&t("app.name"), "osd.notConnected")]),
    }
}

fn has_conflict(groups: &[Vec<&'static str>], status: &[(&'static str, Status)]) -> bool {
    groups.iter().any(|g| status.iter().any(|(x, s)| *x == g[0] && *s == Status::Conflict))
}

fn toggle_main() {
    let Some(main) = MAIN.get() else { return };
    if main.is_visible() { main.hide() } else { main.open() }
}

/// The card's lines; a pending line shows at once, its result replaces it.
struct Card(Vec<Option<Item>>);

impl Card {
    fn set(&mut self, slot: usize, item: Item) {
        self.0[slot] = Some(item);
        osd::show(self.0.iter().flatten().cloned().collect());
    }
}

fn run(core: &Arc<Core>, rt: &Runtime, groups: Vec<Vec<&'static str>>) {
    let mut card = Card(Vec::new());
    let mut cue = None;
    for group in groups {
        let slot = card.0.len();
        card.0.push(None);
        let setting = setting_of(group[0]);
        let item = match setting {
            _ if !works_limited(group[0]) && core.limited() => fail(&t("app.name"), "osd.limited"),
            "noise" => noise(core, rt, group[0], &mut card, slot),
            "mic" => mic(core, rt, group[0], &mut card, slot),
            "connection" => connection(core, rt, &group, &mut card, slot),
            "mixer" => mixer(core, &group, &mut card, slot),
            setting => toggle(core, rt, setting, &group, &mut card, slot),
        };
        // One sound per press, from the first group in ACTIONS order: noise control (the
        // AirPods' own chime when it worked), then mic modes, then on/off settings.
        if slot == 0 {
            cue = cue_of(setting, &item);
        }
        card.set(slot, item);
    }
    if let Some(cue) = cue
        && core.profile().lock().settings.hotkeys.sounds
    {
        sounds::play(cue);
    }
}

/// The sound for a group's result.
fn cue_of(setting: &str, item: &Item) -> Option<Cue> {
    match item.tone {
        Tone::Fail => Some(Cue::Error),
        Tone::On => Some(Cue::On),
        Tone::Off => Some(Cue::Off),
        Tone::Pending => None,
        Tone::Mode if setting == "mic" => Some(if std::ptr::eq(item.icon, &ui::MIC_VOICE) {
            Cue::VoiceIsolation
        } else if std::ptr::eq(item.icon, &ui::MIC_WIDE) {
            Cue::WideSpectrum
        } else {
            Cue::Standard
        }),
        // The AirPods play their own chime for a new listening mode.
        Tone::Mode => None,
    }
}

// ---- noise control ------------------------------------------------------------------------------

/// The press-and-hold cycle's order.
const NOISE_ORDER: [ListeningMode; 4] =
    [ListeningMode::Off, ListeningMode::Transparency, ListeningMode::Adaptive, ListeningMode::NoiseCancellation];

/// The attached pair, its last listening mode and the one before, from the snapshots.
static MODES: Mutex<(Option<u64>, Option<ListeningMode>, Option<ListeningMode>)> = Mutex::new((None, None, None));
/// The attached pair, its last effective mic mode and the one before.
static MIC_MODES: Mutex<(Option<u64>, Option<MicMode>, Option<MicMode>)> = Mutex::new((None, None, None));
/// The pairs' names, for the Connect line.
static NAMES: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

/// Remembers the previous listening mode, for a hotkey that picks the current one again.
pub fn track(snap: &Snapshot) {
    *lock(&NAMES) = snap.pairs.iter().map(|p| (p.address, p.name.clone())).collect();
    let mode = snap.live.as_ref().and_then(|l| l.listening_mode);
    {
        let mut m = lock(&MODES);
        if m.0 != snap.attached {
            *m = (snap.attached, mode, None);
        } else if mode.is_some() && mode != m.1 {
            m.2 = m.1.or(m.2);
            m.1 = mode;
        }
    }
    let mic = snap.attached.and_then(|a| snap.pair(a)).map(|p| snap.mic.config.effective_mode(p.mic_mode));
    let mut m = lock(&MIC_MODES);
    if m.0 != snap.attached {
        *m = (snap.attached, mic, None);
    } else if mic.is_some() && mic != m.1 {
        m.2 = m.1;
        m.1 = mic;
    }
}

fn noise_key(mode: ListeningMode) -> &'static str {
    match mode {
        ListeningMode::Off => "nc.off",
        ListeningMode::Transparency => "nc.transparency",
        ListeningMode::Adaptive => "nc.adaptive",
        _ => "nc.noiseCancellation",
    }
}

fn noise_icon(mode: ListeningMode) -> &'static rune::Icon {
    match mode {
        ListeningMode::Off => &ui::NC_OFF,
        ListeningMode::Transparency => &ui::NC_TRANSPARENCY,
        ListeningMode::Adaptive => &ui::NC_ADAPTIVE,
        _ => &ui::NC_ANC,
    }
}

fn stem_bit(mode: ListeningMode) -> u8 {
    match mode {
        ListeningMode::Off => StemModes::OFF,
        ListeningMode::Transparency => StemModes::TRANSPARENCY,
        ListeningMode::Adaptive => StemModes::ADAPTIVE,
        _ => StemModes::NOISE_CANCELLATION,
    }
}

fn allowed(s: &DeviceState, mode: ListeningMode) -> bool {
    let caps = s.capabilities();
    match mode {
        ListeningMode::Off => !caps.has(Capabilities::ALLOW_OFF) || s.allow_off() != Some(false),
        ListeningMode::Adaptive => caps.has(Capabilities::ADAPTIVE),
        _ => true,
    }
}

/// The next mode after `from` in the stored cycle, as a stem press would pick it.
fn next_noise(s: &DeviceState, cycle: StemModes, from: ListeningMode) -> ListeningMode {
    let start = NOISE_ORDER.iter().position(|&m| m == from).unwrap_or(0);
    (1..=NOISE_ORDER.len())
        .map(|i| NOISE_ORDER[(start + i) % NOISE_ORDER.len()])
        .find(|&m| cycle.0 & stem_bit(m) != 0 && allowed(s, m))
        .unwrap_or(from)
}

/// The home page's rules: no change with both AirPods out of the ears, and Noise Cancellation or
/// Adaptive need both in unless "Noise cancellation with one AirPod" is on.
fn noise_blocked(s: &DeviceState, target: ListeningMode) -> Option<&'static str> {
    if s.model_number.as_deref().and_then(models::from_model_number).is_some_and(|m| m.single_battery) {
        return None;
    }
    let ears = s.ear_source();
    let batteries = s.battery_source();
    let (left, right) = (ears.left_ear(), ears.right_ear());
    let out = |e: Option<EarStatus>| matches!(e, Some(EarStatus::OutOfEar | EarStatus::InCase));
    if left != Some(EarStatus::InEar) && right != Some(EarStatus::InEar) && (out(left) || out(right)) {
        return Some("nc.outOfEarNote");
    }
    if !matches!(target, ListeningMode::NoiseCancellation | ListeningMode::Adaptive) || s.one_bud_anc() == Some(true) {
        return None;
    }
    let here = |pct: Option<u8>, ear: Option<EarStatus>| usize::from(pct.is_some() && ear != Some(EarStatus::Disconnected));
    let present = here(batteries.left_battery().percent, left) + here(batteries.right_battery().percent, right);
    let in_ear = usize::from(left == Some(EarStatus::InEar)) + usize::from(right == Some(EarStatus::InEar));
    (present < 2 || in_ear == 1).then_some("nc.oneBudNote")
}

fn noise(core: &Arc<Core>, rt: &Runtime, action: &str, card: &mut Card, slot: usize) -> Item {
    let group = t("nc.title");
    let Some(session) = rt.manager.session() else { return fail(&group, "osd.notConnected") };
    let cycle = core.profile().lock().settings.stem_modes.get(&session.address()).copied().unwrap_or(StemModes::DEFAULT);
    let previous = lock(&MODES).2;
    let target = {
        let s = session.state();
        if !s.capabilities().has(Capabilities::LISTENING_MODE) {
            return fail(&group, "osd.notSupported");
        }
        let current = s.listening_mode();
        let target = if action == "noise.cycle" {
            next_noise(&s, cycle, current.unwrap_or(ListeningMode::NoiseCancellation))
        } else {
            // "noise.set.<mode>" (another launch) sets it; the hotkeys go back to the previous one.
            let set = action.strip_prefix("noise.set.");
            let target = match set.unwrap_or(action) {
                "noise.off" | "off" => ListeningMode::Off,
                "noise.transparency" | "transparency" => ListeningMode::Transparency,
                "noise.adaptive" | "adaptive" => ListeningMode::Adaptive,
                _ => ListeningMode::NoiseCancellation,
            };
            if target == ListeningMode::Off && !allowed(&s, target) {
                return fail(&t(noise_key(target)), "osd.offNotAllowed");
            }
            if target == ListeningMode::Adaptive && !allowed(&s, target) {
                return fail(&t(noise_key(target)), "osd.notSupported");
            }
            if current == Some(target) && set.is_none() {
                match previous {
                    Some(p) if p != target && allowed(&s, p) => p,
                    _ => next_noise(&s, cycle, target),
                }
            } else {
                target
            }
        };
        if let Some(reason) = noise_blocked(&s, target) {
            return fail(&t(noise_key(target)), reason);
        }
        target
    };
    let done = Item::new(noise_icon(target), t(noise_key(target)), group, Tone::Mode);
    card.set(slot, done.clone().pending());
    let ok = session.set_listening_mode(target);
    core.mark();
    // The AirPods play their own chime for a new listening mode.
    if ok { done } else { fail(&t(noise_key(target)), "toast.noResponse") }
}

// ---- mic modes ----------------------------------------------------------------------------------

/// The mode's name, as the home page shows it.
pub fn mic_key(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => "mic.standard",
        MicMode::VoiceIsolation => "mic.voiceIsolation",
        MicMode::WideSpectrum => "mic.wideSpectrum",
    }
}

fn mic_icon(mode: MicMode) -> &'static rune::Icon {
    match mode {
        MicMode::Standard => &ui::MIC,
        MicMode::VoiceIsolation => &ui::MIC_VOICE,
        MicMode::WideSpectrum => &ui::MIC_WIDE,
    }
}

/// The enabled mode after `from`, in the home page's order (Standard, Voice Isolation, Wide
/// Spectrum); `from` when it is the only one.
fn next_mic(config: &MicConfig, from: MicMode) -> MicMode {
    let all = MicMode::ALL;
    let start = all.iter().position(|&m| m == from).unwrap_or(0);
    (1..=all.len()).map(|i| all[(start + i) % all.len()]).find(|m| config.modes.contains(m)).unwrap_or(from)
}

/// "mic.cycle" goes to the next enabled mode; a mode's own hotkey picks it, or goes back to the
/// previous one when it is already on (`MicAsync`).
fn mic(core: &Arc<Core>, rt: &Runtime, action: &str, card: &mut Card, slot: usize) -> Item {
    let group = t("mic.mode");
    let Some(session) = rt.manager.session() else { return fail(&group, "osd.notConnected") };
    let address = session.address();
    let config = core.profile().lock().settings.mic.clone();
    let current = config.effective_mode(core.profile().host_settings(address).mic_mode);
    let target = if action == "mic.cycle" {
        if config.modes.len() < 2 {
            return fail(&group, "osd.oneMicMode");
        }
        next_mic(&config, current)
    } else {
        let target = match action {
            "mic.standard" => MicMode::Standard,
            "mic.voiceIsolation" => MicMode::VoiceIsolation,
            _ => MicMode::WideSpectrum,
        };
        let name = t(mic_key(target));
        if !config.modes.contains(&target) {
            return Item::new(&ui::WARN16, name.clone(), crate::i18n::tf("osd.micModeOff", &[("mode", &name)]), Tone::Fail);
        }
        if current == target {
            match lock(&MIC_MODES).2 {
                Some(p) if p != target && config.modes.contains(&p) => p,
                _ => next_mic(&config, target),
            }
        } else {
            target
        }
    };
    let done = Item::new(mic_icon(target), t(mic_key(target)), group, Tone::Mode);
    card.set(slot, done.clone().pending());
    let result = core.change_host(rt, address, |h| h.mic_mode = target);
    core.mark();
    if result { done } else { fail(&t(mic_key(target)), "osd.notConnected") }
}

// ---- on/off settings ----------------------------------------------------------------------------

/// A group is "x.on", "x.off" or both (the same hotkey toggles).
fn toggle(core: &Arc<Core>, rt: &Runtime, setting: &str, group: &[&str], card: &mut Card, slot: usize) -> Item {
    let (title, glyph): (String, &'static rune::Icon) = match setting {
        "handsFree" => (t("hotkeys.handsFree"), &ui::HANDS_FREE),
        "conversation" => (t("features.conversation"), &ui::CONVERSATION),
        "hearingAid" => (t("features.hearingAid"), &ui::EAR),
        "mediaAssist" => (t("hearing.mediaAssist"), &ui::MEDIA_ASSIST),
        "lowLatency" => (t("windows.latency"), &ui::LATENCY),
        "lowLatencyMic" => (t("windows.latencyMic"), &ui::MIC),
        _ => return fail(&t("app.name"), "osd.notSupported"),
    };
    if setting == "lowLatency" && core.limited() {
        return limited_low_latency(core, rt, &title, glyph, group, card, slot);
    }
    let Some(session) = rt.manager.session() else { return fail(&title, "osd.notConnected") };
    let address = session.address();
    let current = {
        let s = session.state();
        let caps = s.capabilities();
        let hearing = match setting {
            "hearingAid" => Some(Capabilities::HEARING_AID),
            "mediaAssist" => Some(Capabilities::MEDIA_ASSIST),
            _ => None,
        };
        if hearing.is_some_and(|h| caps.has(h)) && s.hearing_aid_enrolled() != Some(true) {
            return fail(&title, "hearing.setup");
        }
        match setting {
            "handsFree" => Some(!core.profile().host_settings(address).disable_hands_free),
            "lowLatency" => Some(core.profile().host_settings(address).low_latency),
            // Only for a pair whose mic comes through wair-pods.
            "lowLatencyMic" => {
                let host = core.profile().host_settings(address);
                let stereo_mic = models::has_stereo_mic(s.model_number.as_deref());
                (stereo_mic || host.hd_voice).then_some(host.low_latency_mic)
            }
            "conversation" if caps.has(Capabilities::CONVERSATION_AWARENESS) => Some(s.conversation_awareness() == Some(true)),
            "hearingAid" if caps.has(Capabilities::HEARING_AID) => Some(s.hearing_aid_enabled()),
            "mediaAssist" if caps.has(Capabilities::MEDIA_ASSIST) => s.media_assist_media(),
            _ => None,
        }
    };
    let Some(was) = current else { return fail(&title, "osd.notSupported") };
    let on = if group.len() == 2 { !was } else { group[0].ends_with(".on") };
    let done = Item::new(glyph, title.clone(), t(if on { "osd.on" } else { "osd.off" }), if on { Tone::On } else { Tone::Off });
    card.set(slot, done.clone().pending());
    let (ok, failure) = match setting {
        // Through the host settings change, which drops Hands-Free first while it is in use.
        "handsFree" => (core.change_host(rt, address, |h| h.disable_hands_free = !on), "toast.handsFreeFailed"),
        "lowLatency" => (core.apply_low_latency(rt, address, on), if on { "toast.lowLatencyFailed" } else { "toast.noResponse" }),
        "lowLatencyMic" => (core.change_host(rt, address, |h| h.low_latency_mic = on), "toast.noResponse"),
        "conversation" => (session.set_conversation_awareness(on), "toast.noResponse"),
        "hearingAid" => (session.set_hearing_aid(on).unwrap_or(false), "toast.noResponse"),
        _ => (session.set_media_assist_media(on).unwrap_or(false), "toast.noResponse"),
    };
    core.mark();
    if ok { done } else { fail(&title, failure) }
}

/// Low audio latency in limited mode: the pair Windows has linked, with no session.
fn limited_low_latency(core: &Arc<Core>, rt: &Runtime, title: &str, glyph: &'static rune::Icon, group: &[&str], card: &mut Card, slot: usize) -> Item {
    let Some(address) = core.connected_pair(rt) else { return fail(title, "osd.notConnected") };
    let was = core.profile().host_settings(address).low_latency;
    let on = if group.len() == 2 { !was } else { group[0].ends_with(".on") };
    let done = Item::new(glyph, title.to_string(), t(if on { "osd.on" } else { "osd.off" }), if on { Tone::On } else { Tone::Off });
    card.set(slot, done.clone().pending());
    let ok = core.apply_low_latency(rt, address, on);
    core.mark();
    if ok { done } else { fail(title, if on { "toast.lowLatencyFailed" } else { "toast.noResponse" }) }
}

/// The mixer's on/off: needs no pair, as the Mixer page's switch.
fn mixer(core: &Arc<Core>, group: &[&str], card: &mut Card, slot: usize) -> Item {
    let title = t("mixer.title");
    if core.media().is_none() {
        return fail(&title, "osd.notSupported");
    }
    let was = core.profile().lock().settings.mixer.enabled;
    let on = if group.len() == 2 { !was } else { group[0].ends_with(".on") };
    let done = Item::new(&ui::MIXER, title, t(if on { "osd.on" } else { "osd.off" }), if on { Tone::On } else { Tone::Off });
    card.set(slot, done.clone().pending());
    core.set_mixer_enabled(on);
    done
}

// ---- connection ---------------------------------------------------------------------------------

/// Connect: the last used pair; Disconnect: the attached one. One hotkey for both switches.
fn connection(core: &Arc<Core>, rt: &Runtime, group: &[&str], card: &mut Card, slot: usize) -> Item {
    let here = core.connected_pair(rt);
    let connect = if group.len() == 2 { here.is_none() } else { group[0] == "connection.on" };
    let address = here.or(core.profile().lock().settings.last_used).unwrap_or(0);
    let name = lock(&NAMES).iter().find(|(a, _)| *a == address).map(|(_, n)| n.clone()).filter(|n| !n.is_empty());
    let title = name.unwrap_or_else(|| t("app.name"));
    let done = Item::new(
        &ui::BLUETOOTH,
        title.clone(),
        t(if connect { "status.connected" } else { "status.notConnected" }),
        if connect { Tone::On } else { Tone::Off },
    );
    // Disconnect during a connect cancels it, like the home page's Cancel.
    if !connect && here.is_none() && rt.is_connecting(address) {
        rt.cancel_connect(address);
        core.mark();
        return done;
    }
    if connect == here.is_some() {
        return done;
    }
    if address == 0 {
        return fail(&title, "toast.connectFailed");
    }
    let connecting = Item::new(&ui::BLUETOOTH, title.clone(), t("status.connecting"), Tone::Pending);
    // A connect under way: this press only shows it.
    if connect && rt.is_connecting(address) {
        return connecting;
    }
    if !connect {
        let ok = core.disconnect_pair(rt, address);
        core.mark();
        return if ok { done } else { fail(&title, "toast.disconnectFailed") };
    }
    card.set(slot, connecting);
    core.mark();
    let result = rt.connect(address, !core.limited());
    core.mark();
    match result {
        Connected::Failed => fail(&title, "toast.connectFailed"),
        Connected::Dropped => fail(&title, "toast.connectDropped"),
        Connected::BluetoothOff => fail(&title, "toast.bluetoothOff"),
        _ if core.connected_pair(rt) == Some(address) => done,
        // Cancelled from the window or by a Disconnect hotkey.
        _ => Item { detail: t("status.notConnected"), tone: Tone::Off, ..done },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NC: Shortcut = Shortcut { vk: 0x4E, mods: WIN | ALT };

    #[test]
    fn defaults_apply_until_the_user_changes_one() {
        let actions: Vec<_> = effective(&HotkeyConfig::default()).into_iter().map(|(a, _)| a).collect();
        assert_eq!(actions, ["noise.cycle", "mic.cycle", "lowLatencyMic.on", "lowLatencyMic.off"]);
        let mut bindings = std::collections::BTreeMap::new();
        bindings.insert("conversation.on".to_string(), NC);
        bindings.insert("nonsense".to_string(), NC);
        let config = HotkeyConfig { bindings: Some(bindings), sounds: true };
        assert_eq!(effective(&config), [("conversation.on", NC)]);
    }

    #[test]
    fn a_toggle_pair_toggles_and_other_shared_settings_all_run() {
        let (plan, status) = plan(&[("conversation.on", NC), ("conversation.off", NC), ("noise.cycle", NC)]);
        assert_eq!(plan, [Binding { shortcut: NC, groups: vec![vec!["noise.cycle"], vec!["conversation.on", "conversation.off"]] }]);
        assert!(status.contains(&("conversation.on", Status::Toggle)));
        assert!(status.contains(&("noise.cycle", Status::Ok)));
    }

    #[test]
    fn two_actions_of_one_setting_and_noise_with_a_mic_mode_conflict() {
        let (_, status) = plan(&[("noise.off", NC), ("noise.adaptive", NC)]);
        assert!(status.iter().all(|(_, s)| *s == Status::Conflict));
        let (_, status) = plan(&[("noise.off", NC), ("mic.standard", NC)]);
        assert!(status.iter().all(|(_, s)| *s == Status::Conflict));
    }

    #[test]
    fn the_popup_shortcut_is_reserved() {
        let (plan, status) = plan(&[("window.toggle", POPUP)]);
        assert!(plan.is_empty());
        assert_eq!(status, [("window.toggle", Status::Reserved)]);
    }

    /// The US layout's scan codes for the keys these tests use.
    fn us(vk: i32) -> Option<u32> {
        Some(match vk {
            0x41 => 0x1E,
            0x4E => 0x31,
            0x51 => 0x10,
            0x37 => 0x08,
            0x30 => 0x0B,
            0xBA => 0x27,
            0xDE => 0x28,
            0xC0 => 0x29,
            0xE2 => 0x56,
            _ => return None,
        })
    }

    #[test]
    fn accelerators_name_rune_keys() {
        assert_eq!(accelerator_in(NC, us).as_deref(), Some("alt+super+n"));
        assert_eq!(accelerator_in(Shortcut { vk: 0x71, mods: CTRL | SHIFT }, us).as_deref(), Some("ctrl+shift+f2"));
        assert_eq!(accelerator_in(Shortcut { vk: 0x37, mods: ALT }, us).as_deref(), Some("alt+7"));
        assert_eq!(accelerator_in(Shortcut { vk: 0xFF, mods: ALT }, us), None);
        // Rune has no name for the key next to left Shift.
        assert_eq!(accelerator_in(Shortcut { vk: 0xE2, mods: ALT }, us), None);
        for vk in [0x41, 0x30, 0x70, 0x20, 0x25, 0xBA, 0xDE, 0xC0] {
            let a = accelerator_in(Shortcut { vk, mods: CTRL | ALT }, us).unwrap();
            assert!(a.parse::<rune::Shortcut>().is_ok(), "{a}");
        }
    }

    #[test]
    fn accelerators_follow_the_layout() {
        // AZERTY: A is typed by the US Q key; the Italian ò (VK_OEM_3) sits on the US ; key.
        let azerty = |vk: i32| match vk {
            0x41 => Some(0x10),
            _ => us(vk),
        };
        assert_eq!(accelerator_in(Shortcut { vk: 0x41, mods: CTRL }, azerty).as_deref(), Some("ctrl+q"));
        let italian = |vk: i32| match vk {
            0xC0 => Some(0x27),
            _ => us(vk),
        };
        assert_eq!(accelerator_in(Shortcut { vk: 0xC0, mods: CTRL }, italian).as_deref(), Some("ctrl+semicolon"));
        // A virtual key no key of the layout types is not registered.
        assert_eq!(accelerator_in(Shortcut { vk: 0xDF, mods: CTRL }, us), None);
    }

    #[test]
    fn place_names_cover_the_moving_keys() {
        assert_eq!(place_name(0x02), Some("1"));
        assert_eq!(place_name(0x0B), Some("0"));
        assert_eq!(place_name(0x19), Some("p"));
        assert_eq!(place_name(0x26), Some("l"));
        assert_eq!(place_name(0x32), Some("m"));
        assert_eq!(place_name(0x56), None);
        assert_eq!(place_name(0x01), None);
    }
}
