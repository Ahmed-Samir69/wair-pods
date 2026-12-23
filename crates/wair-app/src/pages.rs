//! The home screen's settings groups and the pages below it, from the TS interface's
//! `pages/home.tsx` and `pages/controls.tsx`: each group shows only what the AirPods support.
//!
//! A change shows at once on the snapshot the window holds; the next snapshot from the core has
//! what the AirPods reported.

use rune::tok::motion;
use rune::{Align, Color, Drag, El, Phase, Shadow, TextStyle, Tx, col, el, icon, row, text};

use crate::backend::{Conn, Live, MicView, MixerItem, MixerView, Pair, Prefs, ServiceView};
use crate::i18n::{self, t, tf};
use crate::ui::{self, Pal, blue, label, surface};
use crate::{Page, State, command, switch};
use wair_core::session::Session;
use wair_audio::mixer::MixerState;
use wair_audio::models::catalog::{self, MicOption};
use wair_audio::pipeline::MicStatus;
use wair_core::settings::{Capabilities, HeartOverlay, MAX_DUCK_PERCENT, MIN_DUCK_PERCENT, MicMode, MicSide, StemModes};

mod hotkeys_page;
mod service;

pub use hotkeys_page::{Recording, hotkeys, stop as stop_recording};
pub use service::{limited_note, restart_needed, update_note};

const TONE_MIN: u8 = 15;
/// "Lower media to" moves in steps of 5, as the TS slider does.
const DUCK_STEP: i32 = 5;
/// A slider's knob, in points.
const KNOB: f32 = 22.0;
const TONE_MAX: u8 = 100;
const TONE_STEP: u8 = 5;
/// The press-and-hold cycle keeps at least this many modes, as on iPhone.
const STEM_MIN: u32 = 2;

/// Changes the window's copy of the live settings.
fn edit(s: &mut State, f: impl FnOnce(&mut Live)) {
    if let Some(live) = s.snap.live.as_mut() {
        f(live);
    }
}

/// Writes a setting on the session's thread; a write the AirPods don't take shows a toast.
fn write(what: &'static str, f: impl FnOnce(&Session) -> bool + Send + 'static) { command(move |c| c.command(what, f)); }

// ---- building blocks --------------------------------------------------------------------------

/// A titled group of rows on one surface, hairlines between them (an inset grouped list);
/// nothing when it has no rows.
fn group(key: &str, title: Option<&str>, rows: Vec<El>, p: &Pal) -> Option<El> {
    group_with(key, title.map(|title| label(&t(title), 13.0, 600.0, p.label2).px(16.0)), rows, p)
}

/// [`group`] under any header.
fn group_with(key: &str, head: Option<El>, rows: Vec<El>, p: &Pal) -> Option<El> {
    if rows.is_empty() {
        return None;
    }
    let g = col().key(key.to_string()).w_full().gap(7.0).children(head);
    let n = rows.len();
    let mut body = surface(col().w_full(), 12.0, p);
    for (i, r) in rows.into_iter().enumerate() {
        body = body.child(r);
        if i + 1 < n {
            body = body.child(row().w_full().pl(16.0).child(el().grow(1.0).h(0.5).fill(p.sep)));
        }
    }
    Some(g.child(body))
}

/// A row's title over its description.
fn texts(title: &str, desc: Option<&str>) -> El {
    // Both wrap: translated titles can be longer than the row.
    let mut c = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(text(title).font(TextStyle::new(15.0, 500.0)).color(ui::ink().alpha(0.92)).wrap());
    if let Some(desc) = desc {
        c = c.child(text(desc).font(TextStyle::new(13.0, 450.0)).color(ui::ink().alpha(0.56)).wrap());
    }
    c
}

fn switch_row(key: &str, title: &str, desc: Option<&str>, on: bool, press: impl Fn(&mut State) + 'static) -> El {
    switch_base(key, title, desc, on).on_press(press)
}

fn switch_base(key: &str, title: &str, desc: Option<&str>, on: bool) -> El {
    row().key(key.to_string()).w_full().min_h(48.0).px(16.0).py(11.0).gap(14.0).center_y()
        .role("switch").label(title).checked(on)
        .child(texts(title, desc))
        .child(switch(on))
}

/// A switch that can't change now: dimmed, and presses do nothing.
fn switch_disabled(key: &str, title: &str, desc: Option<&str>, on: bool) -> El { switch_base(key, title, desc, on).opacity(0.45).disabled(true) }

/// Equal options side by side, the picked one raised.
fn segmented(key: &str, names: &[String], at: Option<usize>, pick: fn(&mut State, usize)) -> El {
    let options = names.iter().enumerate().map(|(i, name)| {
        let on = at == Some(i);
        let size = if names.len() > 2 && name.chars().count() > 14 { 12.0 } else { 13.0 };
        let mut o = row().key(format!("{key}-{i}")).grow(1.0).flex_basis(0.0).min_w(0.0).h(28.0).px(6.0).center().radius(7.0)
            .continuous_corners().role("radio").label(name.as_str()).checked(on)
            .on_press(move |s: &mut State| pick(s, i))
            .motion(motion::SNAPPY)
            .child(label(name, size, if on { 600.0 } else { 500.0 }, ui::ink().alpha(if on { 0.92 } else { 0.7 })).max_lines(1));
        if on {
            o = o.fill(ui::knob()).box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, ui::shade(0.12)));
        }
        o
    });
    row().key(key.to_string()).w_full().padding(2.0).gap(2.0).radius(9.0).continuous_corners()
        .fill(ui::fill()).role("radiogroup").children(options)
}

/// A row with a title and description over a segmented choice.
fn choice_row(key: &str, title: &str, desc: &str, names: &[String], at: Option<usize>, pick: fn(&mut State, usize)) -> El {
    col().key(format!("{key}-row")).w_full().px(16.0).py(12.0).gap(10.0)
        .child(texts(title, Some(desc)))
        .child(segmented(key, names, at, pick))
}

/// A row that opens a page.
fn nav_row(key: &str, title: &str, desc: Option<&str>, to: Page) -> El {
    row().key(key.to_string()).w_full().min_h(48.0).px(16.0).py(11.0).gap(12.0).center_y()
        .hover_fill(ui::ink().alpha(0.04)).role("link").label(title)
        .on_press(move |s: &mut State| s.page = to)
        .child(texts(title, desc))
        .child(icon(&ui::CHEVRON, 14.0).color(ui::ink().alpha(0.3)))
}

fn names(keys: &[&str]) -> Vec<String> { keys.iter().map(|k| t(k)).collect() }

/// A value between `min` and `max` in steps of `step`.
#[derive(Clone, Copy)]
struct Range {
    min: i32,
    max: i32,
    step: i32,
}

impl Range {
    fn share(self, value: i32) -> f32 { ((value - self.min) as f32 / (self.max - self.min) as f32).clamp(0.0, 1.0) }

    fn snap(self, value: f32) -> i32 {
        let steps = ((value - self.min as f32) / self.step as f32).round() as i32;
        (self.min + steps * self.step).clamp(self.min, self.max)
    }

    /// The value under `x` on a slider `w` points wide (the knob's centre travels inside it).
    fn at(self, x: f32, w: f32) -> i32 {
        let share = ((x - KNOB / 2.0) / (w - KNOB).max(1.0)).clamp(0.0, 1.0);
        self.snap(self.min as f32 + share * (self.max - self.min) as f32)
    }
}

/// A slider in the tone volume row's look (a 6-point track, blue up to the value) with Apple's
/// white knob: drag or click it, or step it with the arrow keys. `change(state, value, done)`
/// runs while dragging with `done` false, and once more when the value is let go (or stepped).
fn slider(key: &str, a11y: &str, value: i32, range: Range, change: impl Fn(&mut State, i32, bool) + Clone + 'static) -> El {
    let share = range.share(value);
    let drag = change.clone();
    let track = |part: &str, grow: f32, fill: Color| {
        el().key(format!("{key}-{part}")).grow(grow).flex_basis(0.0).h(6.0).radius(3.0).fill(fill)
    };
    row().key(key.to_string()).grow(1.0).min_w(0.0).h(28.0).center_y()
        .role("slider").label(a11y).range_value(f64::from(value), f64::from(range.min), f64::from(range.max))
        .on_drag(move |s: &mut State, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => {
                d.data = value as f32;
                drag(s, range.at(d.x, d.w), false);
            }
            Phase::Move => {
                drag(s, range.at(d.x, d.w), false);
                tx.instant();
            }
            Phase::Up if d.cancelled() => drag(s, d.data as i32, true),
            Phase::Up => drag(s, range.at(d.x, d.w), true),
        })
        .on_step(move |s: &mut State, delta, _| change(s, (value + delta * range.step).clamp(range.min, range.max), true))
        .child(track("fill", share, blue()))
        .child(el().key(format!("{key}-knob")).size(KNOB, KNOB).radius(KNOB / 2.0).fill(Color::WHITE)
            .box_shadow(Shadow::core_animation(0.0, 1.5, 4.0, Color::BLACK.alpha(0.22))))
        .child(track("rest", 1.0 - share, ui::ink().alpha(0.1)))
}

/// A slider row's value at its end, as the tone row shows it.
fn slider_value(value: i32) -> El {
    label(&tf("battery.pct", &[("pct", &value.to_string())]), 13.0, 600.0, ui::ink().alpha(0.7)).w(44.0).align(Align::End)
}

/// A group's footnote, under its surface.
fn foot(key: &str, words: &str, p: &Pal) -> El {
    text(words).key(key.to_string()).font(TextStyle::new(12.0, 500.0)).color(p.label2).wrap().px(16.0)
}

/// A dimmed note inside a group, under the row it belongs to; `warning` adds the warning sign.
fn note_row(key: &str, words: &str, warning: bool) -> El {
    let mut r = row().key(key.to_string()).w_full().px(16.0).pb(12.0).gap(8.0);
    if warning {
        r = r.child(icon(&ui::WARN16, 14.0).color(ui::amber()));
    }
    r.child(text(words).font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.55)).wrap().grow(1.0).min_w(0.0))
}

// ---- home -------------------------------------------------------------------------------------

/// The mic status as the home page names it ("mic.status.<key>", "mic.desc.<key>").
fn status_key(status: MicStatus) -> &'static str {
    match status {
        MicStatus::NotActive => "notActive",
        MicStatus::Starting => "starting",
        MicStatus::Live => "live",
        MicStatus::Problem => "problem",
        MicStatus::Unsupported => "unsupported",
    }
}

/// The status chip beside the group title: a hollow dot while not active, a spinner while
/// starting, a green dot while live, the warning sign on a problem.
fn mic_chip(status: MicStatus, p: &Pal) -> El {
    let words = t(&format!("mic.status.{}", status_key(status)));
    let dark = p.dark;
    let (fill, ink) = match status {
        MicStatus::Live => (ui::green().alpha(0.16), if dark { ui::green() } else { Color::srgb_u8(0x24, 0x8A, 0x3D) }),
        MicStatus::Problem => (ui::amber().alpha(0.18), if dark { ui::amber() } else { Color::srgb_u8(0xC9, 0x34, 0x00) }),
        _ => (ui::fill(), ui::ink().alpha(0.7)),
    };
    let mark = match status {
        MicStatus::Starting => Some(ui::small_spinner(ink)),
        MicStatus::Problem => Some(icon(&ui::WARN16, 12.0).color(ui::amber())),
        MicStatus::Live => Some(el().size(6.0, 6.0).radius(3.0).fill(ui::green())),
        MicStatus::NotActive => Some(el().size(6.0, 6.0).radius(3.0).border(1.5, ink)),
        MicStatus::Unsupported => None,
    };
    row().key("mic-chip").h(22.0).px(9.0).gap(5.0).center_y().radius(11.0).fill(fill)
        .role("status").label(words.as_str())
        .children(mark)
        .child(label(&words, 11.5, 600.0, ink))
}

/// The microphone (`home.tsx` renderMic): what the mic does now, the mic mode, the voice
/// enhancement, and which AirPod's mic Windows hears. A pair whose mic only works through
/// Hands-Free gets no modes or enhancement: wair-pods processes only the mic it carries.
pub fn mic(d: &Pair, live: &Live, mic: &MicView, p: &Pal) -> Option<El> {
    let status = if d.mic_processed() { mic.status } else { MicStatus::Unsupported };
    let name = if d.name.is_empty() { "AirPods" } else { d.name.as_str() };
    // A problem with a known cause names its fault code, as the toast does.
    let desc = match (status, mic.fault) {
        (MicStatus::Problem, Some(code)) => tf("toast.micFailed", &[("code", code)]),
        _ => tf(&format!("mic.desc.{}", status_key(status)), &[("name", name), ("label", if d.stereo_mic { "A2DP" } else { "HD" })]),
    };
    let mut rows = vec![row().key("mic-desc").w_full().px(16.0).py(12.0)
        .child(text(desc).font(TextStyle::new(13.0, 450.0)).color(ui::ink().alpha(0.62)).wrap().grow(1.0).min_w(0.0))];
    if status != MicStatus::Unsupported {
        let modes = enabled_modes(mic);
        if modes.len() >= 2 {
            let current = mic.config.effective_mode(d.mic_mode);
            let names: Vec<String> = modes.iter().map(|&m| t(crate::hotkeys::mic_key(m))).collect();
            let at = modes.iter().position(|&m| m == current);
            let loading = mic.loading.mode.is_some();
            rows.push(col().key("mic-mode-row").w_full().px(16.0).py(12.0).gap(10.0)
                .child(row().w_full().gap(12.0).center_y()
                    .child(texts(&t("mic.mode"), None))
                    .children(loading.then(|| ui::spinner(ui::ink().alpha(0.5)))))
                .child(segmented("mic-mode", &names, at, pick_mic_mode)));
        }
        let enhancement = enhancement_name(mic.config.enhancement.as_deref());
        // The note belongs to the processing above it: one cell, no hairline.
        rows.push(col().key("enhancement-cell").w_full()
            .child(nav_row("to-enhancement", &t("mic.enhancement"), Some(&enhancement), Page::Enhancement))
            .child(note_row("mic-note", &t("mic.note"), false)));
    }
    if live.caps.has(Capabilities::MIC_SIDE) {
        const SIDES: [MicSide; 3] = [MicSide::Automatic, MicSide::Left, MicSide::Right];
        let at = live.mic_side.and_then(|m| SIDES.iter().position(|&s| s == m));
        rows.push(choice_row("mic-side", &t("mic.side"), &t("mic.sideDesc"), &names(&["mic.automatic", "mic.left", "mic.right"]), at, |s, i| {
            let side = SIDES[i];
            edit(s, |l| l.mic_side = Some(side));
            write("mic side", move |session| session.set_mic_side(side));
        }));
    }
    let head = row().w_full().px(16.0).gap(8.0).center_y()
        .child(label(&t("mic.title"), 13.0, 600.0, p.label2))
        .child(mic_chip(status, p));
    group_with("mic", Some(head), rows, p)
}

/// The modes the home page offers, in its order.
fn enabled_modes(mic: &MicView) -> Vec<MicMode> { MicMode::ALL.into_iter().filter(|m| mic.config.modes.contains(m)).collect() }

/// The `i`th offered mode, for the shown pair.
fn pick_mic_mode(s: &mut State, i: usize) {
    let Some(&mode) = enabled_modes(&s.snap.mic).get(i) else { return };
    let Some(address) = s.selected else { return };
    if let Some(pair) = s.snap.pairs.iter_mut().find(|p| p.address == address) {
        pair.mic_mode = mode;
    }
    command(move |c| c.set_mic_mode(address, mode));
}

fn enhancement_name(id: Option<&str>) -> String { id.map_or_else(|| t("mic.off"), |id| t(&format!("mic.enh.{id}"))) }

#[derive(Clone, Copy)]
enum Feature {
    Ear,
    Conversation,
    OneBud,
    PersonalizedVolume,
    AllowOff,
}

impl Feature {
    fn get(self, l: &Live) -> Option<bool> {
        match self {
            Feature::Ear => l.ear_detection,
            Feature::Conversation => l.conversation_awareness,
            Feature::OneBud => l.one_bud_anc,
            Feature::PersonalizedVolume => l.personalized_volume,
            Feature::AllowOff => l.allow_off,
        }
    }

    fn value(self, l: &mut Live) -> &mut Option<bool> {
        match self {
            Feature::Ear => &mut l.ear_detection,
            Feature::Conversation => &mut l.conversation_awareness,
            Feature::OneBud => &mut l.one_bud_anc,
            Feature::PersonalizedVolume => &mut l.personalized_volume,
            Feature::AllowOff => &mut l.allow_off,
        }
    }

    fn write(self, s: &Session, on: bool) -> bool {
        match self {
            Feature::Ear => s.set_ear_detection(on),
            Feature::Conversation => s.set_conversation_awareness(on),
            Feature::OneBud => s.set_one_bud_anc(on),
            Feature::PersonalizedVolume => s.set_personalized_volume(on),
            Feature::AllowOff => s.set_allow_off(on).unwrap_or(false),
        }
    }
}

/// (feature, capability, title, description, description for AirPods Max)
const FEATURES: [(Feature, u32, &str, &str, Option<&str>); 5] = [
    (Feature::Ear, Capabilities::EAR_DETECTION, "features.ear", "features.earDesc", Some("features.earDescMax")),
    (Feature::Conversation, Capabilities::CONVERSATION_AWARENESS, "features.conversation", "features.conversationDesc", None),
    (Feature::OneBud, Capabilities::ONE_BUD_ANC, "features.oneBud", "features.oneBudDesc", None),
    (Feature::PersonalizedVolume, Capabilities::PERSONALIZED_VOLUME, "features.personalizedVolume", "features.personalizedVolumeDesc", None),
    (Feature::AllowOff, Capabilities::ALLOW_OFF, "features.allowOff", "features.allowOffDesc", Some("features.allowOffDescMax")),
];

fn feature_row(live: &Live, f: Feature, cap: u32, title: &str, desc: &str) -> Option<El> {
    if !live.caps.has(cap) {
        return None;
    }
    let on = f.get(live)?;
    let title = t(title);
    Some(switch_row(&format!("feature-{title}"), &title, Some(&t(desc)), on, move |s| {
        edit(s, |l| *f.value(l) = Some(!on));
        write("feature", move |session| f.write(session, !on));
    }))
}

/// The feature switches; `max` picks the AirPods Max wording.
pub fn features(live: &Live, max: bool, p: &Pal) -> Option<El> {
    let mut rows: Vec<El> = FEATURES.iter()
        .filter_map(|&(f, cap, title, desc, desc_max)| feature_row(live, f, cap, title, if max { desc_max.unwrap_or(desc) } else { desc }))
        .collect();
    rows.extend(heart_rate_rows(live));
    group("features", Some("features.title"), rows, p)
}

/// Heart rate (AirPods Pro 3): the switch, then the reading (or the wait for one) and the note.
fn heart_rate_rows(live: &Live) -> Vec<El> {
    if !live.caps.has(Capabilities::HEART_RATE) {
        return Vec::new();
    }
    let on = live.heart_rate_on;
    let mut rows = vec![switch_row("feature-heart-rate", &t("features.heartRate"), Some(&t("features.heartRateDesc")), on, move |s| {
        edit(s, |l| {
            l.heart_rate_on = !on;
            l.heart_rate = None;
        });
        write("heart rate", move |session| session.set_heart_rate(!on).unwrap_or(false));
    })];
    if on {
        let reading = match live.heart_rate {
            Some(bpm) => row().gap(6.0).items_end()
                .role("text").label(tf("hr.a11y", &[("bpm", &bpm.to_string())]))
                .child(label(&bpm.to_string(), 28.0, 650.0, ui::ink()))
                .child(label(&t("hr.unit"), 13.0, 600.0, ui::ink().alpha(0.6)).pb(5.0)),
            None => label(&t("hr.waiting"), 14.0, 500.0, ui::ink().alpha(0.6)),
        };
        let heart = icon(&ui::HEART, 18.0).color(Color::srgb_u8(0xFF, 0x37, 0x5F));
        rows.push(col().key("heart-rate-reading").w_full().px(16.0).pt(2.0).pb(12.0).gap(8.0)
            .child(row().gap(10.0).center_y().child(heart).child(reading))
            .child(label(&t("hr.note"), 12.0, 500.0, ui::ink().alpha(0.5)).wrap()));
    }
    rows
}

/// Links to the pages below home; Controls and Hearing need the pair attached.
/// `limited`: limited mode, whose Windows settings have no Hands-Free or mic modes.
pub fn more(live: Option<&Live>, limited: bool, p: &Pal) -> Option<El> {
    let mut rows = Vec::new();
    if let Some(live) = live {
        let controls = [Capabilities::LISTENING_MODE, Capabilities::PRESS_SPEED, Capabilities::HOLD_DURATION, Capabilities::TONE_VOLUME]
            .iter()
            .any(|&c| live.caps.has(c));
        if controls {
            rows.push(nav_row("more-controls", &t("controls.title"), Some(&t("home.controlsDesc")), Page::Controls));
        }
        if live.caps.has(Capabilities::HEARING_AID) || live.caps.has(Capabilities::MEDIA_ASSIST) {
            rows.push(nav_row("more-hearing", &t("hearing.title"), Some(&t(hearing_summary(live))), Page::Hearing));
        }
    }
    let desc = t(if limited { "home.windowsDescLimited" } else { "home.windowsDesc" });
    rows.push(nav_row("more-windows", &t("windows.title"), Some(&desc), Page::Windows));
    group("more", Some("home.more"), rows, p)
}

/// The Hearing Assistance row's line under its title.
fn hearing_summary(l: &Live) -> &'static str {
    let assist = l.media_assist_calls == Some(true) || l.media_assist_media == Some(true);
    match (l.hearing_aid_enrolled, l.hearing_aid_enabled, assist) {
        (Some(false), ..) => "hearing.setup",
        (None, ..) => "hearing.desc",
        (_, true, true) => "hearing.bothOn",
        (_, true, false) => "hearing.aidOn",
        (_, false, true) => "hearing.assistOn",
        (_, false, false) => "hearing.off",
    }
}

// ---- hearing ----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Hearing {
    Aid,
    Media,
    Calls,
}

impl Hearing {
    fn write(self, s: &Session, on: bool) -> bool {
        match self {
            Hearing::Aid => s.set_hearing_aid(on),
            Hearing::Media => s.set_media_assist_media(on),
            Hearing::Calls => s.set_media_assist_calls(on),
        }
        .unwrap_or(false)
    }

    fn set(self, l: &mut Live, on: bool) {
        match self {
            Hearing::Aid => l.hearing_aid_enabled = on,
            Hearing::Media => l.media_assist_media = Some(on),
            Hearing::Calls => l.media_assist_calls = Some(on),
        }
    }
}

/// Hearing Aid and Media Assist. They need hearing set up on an iPhone or iPad: until the AirPods
/// say it is, the switches are off and can't change, and the note says why.
pub fn hearing(live: &Live, p: &Pal) -> Vec<El> {
    let set_up = live.hearing_aid_enrolled != Some(false);
    let enrolled = live.hearing_aid_enrolled == Some(true);
    let row = |h: Hearing, title: &str, desc: Option<&str>, value: Option<bool>, usable: bool| {
        let on = set_up && value == Some(true);
        let title = t(title);
        let desc = desc.map(t);
        let key = format!("hearing-{title}");
        if usable {
            switch_row(&key, &title, desc.as_deref(), on, move |s| {
                edit(s, |l| h.set(l, !on));
                write("hearing", move |session| h.write(session, !on));
            })
        } else {
            switch_disabled(&key, &title, desc.as_deref(), on)
        }
    };
    let mut out = Vec::new();
    if live.caps.has(Capabilities::HEARING_AID) {
        let value = live.hearing_aid_enrolled.map(|_| live.hearing_aid_enabled);
        out.extend(group("hearing-aid", Some("features.hearingAid"), vec![row(Hearing::Aid, "features.hearingAid", None, value, enrolled)], p));
    }
    if live.caps.has(Capabilities::MEDIA_ASSIST) {
        let rows = vec![
            row(Hearing::Media, "hearing.music", None, live.media_assist_media, enrolled && live.media_assist_media.is_some()),
            row(Hearing::Calls, "hearing.calls", Some("hearing.callsDesc"), live.media_assist_calls, enrolled && live.media_assist_calls.is_some()),
        ];
        out.extend(group("media-assist", Some("hearing.mediaAssist"), rows, p));
    }
    let note = t(if set_up { "features.hearingAidDesc" } else { "hearing.setup" });
    out.push(text(note).key("hearing-note").font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.55)).wrap().px(6.0));
    out
}

// ---- controls ---------------------------------------------------------------------------------

/// The stem's press speed and hold duration, the modes press-and-hold cycles through,
/// conversation awareness with how low it takes media (a host setting of `pair`), and the tone
/// volume.
pub fn controls(live: &Live, pair: Option<&Pair>, p: &Pal) -> Vec<El> {
    let mut press = Vec::new();
    if live.caps.has(Capabilities::PRESS_SPEED) {
        press.push(choice_row(
            "press-speed",
            &t("controls.pressSpeed"),
            &t("controls.pressSpeedDesc"),
            &names(&["controls.default", "controls.slower", "controls.slowest"]),
            live.press_speed.map(usize::from),
            |s, i| {
                let v = i as u8;
                edit(s, |l| l.press_speed = Some(v));
                write("press speed", move |session| session.set_press_speed(v).unwrap_or(false));
            },
        ));
    }
    if live.caps.has(Capabilities::HOLD_DURATION) {
        press.push(choice_row(
            "hold-duration",
            &t("controls.holdDuration"),
            &t("controls.holdDurationDesc"),
            &names(&["controls.default", "controls.shorter", "controls.shortest"]),
            live.hold_duration.map(usize::from),
            |s, i| {
                let v = i as u8;
                edit(s, |l| l.hold_duration = Some(v));
                write("hold duration", move |session| session.set_hold_duration(v).unwrap_or(false));
            },
        ));
    }

    let mut conversation: Vec<El> = feature_row(live, Feature::Conversation, Capabilities::CONVERSATION_AWARENESS, "features.conversation", "features.conversationDesc")
        .into_iter()
        .collect();
    // Set while the feature is off too, as in the TS page.
    if let (true, Some(d)) = (live.caps.has(Capabilities::CONVERSATION_AWARENESS), pair) {
        conversation.push(duck_row(d.address, d.duck_percent));
    }

    let mut sounds = Vec::new();
    if let (true, Some(volume)) = (live.caps.has(Capabilities::TONE_VOLUME), live.tone_volume) {
        sounds.push(tone_row(volume));
    }

    [
        group("press", Some("controls.pressTitle"), press, p),
        stem(live, p),
        group("conversation", None, conversation, p),
        group("sounds", Some("controls.soundsTitle"), sounds, p),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The modes press-and-hold cycles through; Off only while Allow Off isn't known to be off.
fn stem(live: &Live, p: &Pal) -> Option<El> {
    let modes = live.stem_modes?;
    if !live.caps.has(Capabilities::LISTENING_MODE) {
        return None;
    }
    let rows = [
        (StemModes::OFF, "nc.off", live.allow_off != Some(false)),
        (StemModes::TRANSPARENCY, "nc.transparency", true),
        (StemModes::ADAPTIVE, "nc.adaptive", live.caps.has(Capabilities::ADAPTIVE)),
        (StemModes::NOISE_CANCELLATION, "nc.noiseCancellation", true),
    ]
    .into_iter()
    .filter(|&(_, _, shown)| shown)
    .map(|(bit, key, _)| {
        let on = modes & bit != 0;
        let name = t(key);
        row().key(format!("stem-{bit}")).w_full().h(48.0).px(16.0).gap(12.0).center_y()
            .role("checkbox").label(name.as_str()).checked(on)
            .on_press(move |s: &mut State| pick_stem(s, bit))
            .child(label(&name, 14.0, 560.0, ui::ink().alpha(0.88)))
            .child(el().grow(1.0))
            .child(check(on))
    })
    .collect();
    group("stem", Some("stem.title"), rows, p)
}

/// A checkbox's round mark at a row's end: filled with a check when on.
fn check(on: bool) -> El {
    el().size(22.0, 22.0).center().radius(11.0).fill(if on { blue() } else { ui::ink().alpha(0.08) }).motion(motion::SNAPPY)
        .children(on.then(|| icon(&ui::CHECK, 14.0).color(Color::WHITE)))
}

/// A slider being dragged: the snapshots that arrive meanwhile keep its value, since it is
/// stored only when let go.
#[derive(Clone, Debug, PartialEq)]
pub enum Slide {
    /// A pair's "Lower media to".
    Duck(u64, i32),
    /// A mixer endpoint's volume.
    Mixer(String, i32),
    /// The heart-rate overlay's size.
    HeartScale(i32),
}

impl Slide {
    pub fn patch(&self, snap: &mut crate::backend::Snapshot) {
        match self {
            Slide::Duck(address, v) => {
                if let Some(d) = snap.pairs.iter_mut().find(|d| d.address == *address) {
                    d.duck_percent = *v;
                }
            }
            Slide::Mixer(id, v) => {
                if let Some(d) = snap.mixer.devices.iter_mut().find(|d| d.id == *id) {
                    d.volume = *v;
                }
            }
            Slide::HeartScale(v) => snap.prefs.heart_overlay.scale = *v,
        }
    }
}

/// Conversation awareness' "Lower media to", 10 to 90 % of the volume before; stored when let go.
fn duck_row(address: u64, percent: i32) -> El {
    let range = Range { min: MIN_DUCK_PERCENT, max: MAX_DUCK_PERCENT, step: DUCK_STEP };
    let title = t("features.duck");
    col().key("duck-row").w_full().px(16.0).py(12.0).gap(10.0)
        .child(texts(&title, Some(&t("features.duckDesc"))))
        .child(row().w_full().gap(12.0).center_y()
            .child(slider("duck", &title, percent, range, move |s, v, done| {
                let slide = Slide::Duck(address, v);
                slide.patch(&mut s.snap);
                s.slide = (!done).then_some(slide);
                if done {
                    command(move |c| c.set_duck_percent(address, v));
                }
            }))
            .child(slider_value(percent)))
}

/// Turns a mode in the press-and-hold cycle on or off; one that would leave fewer than
/// [`STEM_MIN`] is ignored.
fn pick_stem(s: &mut State, bit: u8) {
    let Some(modes) = s.snap.live.as_ref().and_then(|l| l.stem_modes) else { return };
    let modes = modes & 0x0F;
    let on = modes & bit == 0;
    if !on && modes.count_ones() <= STEM_MIN {
        return;
    }
    let next = if on { modes | bit } else { modes & !bit };
    edit(s, |l| l.stem_modes = Some(next));
    write("stem modes", move |session| session.set_stem_modes(StemModes(next)).unwrap_or(false));
}

/// The tone volume, in steps of 5 between 15 and 100.
fn tone_row(volume: u8) -> El {
    let step = |key: &str, glyph: &'static rune::Icon, a11y: String, delta: i16| {
        row().key(key.to_string()).size(32.0, 32.0).center().radius(16.0).fill(ui::ink().alpha(0.07)).hover_brightness(1.04)
            .role("button").label(a11y)
            .on_press(move |s: &mut State| tone(s, delta))
            .child(icon(glyph, 16.0).color(ui::ink().alpha(0.75)))
    };
    let share = f32::from(volume - TONE_MIN.min(volume)) / f32::from(TONE_MAX - TONE_MIN);
    let pct = volume.to_string();
    let words = tf("battery.pct", &[("pct", &pct)]);
    col().key("tone-row").w_full().px(16.0).py(12.0).gap(10.0)
        .child(texts(&t("controls.tone"), Some(&t("controls.toneDesc"))))
        .child(row().w_full().gap(12.0).center_y()
            .child(step("tone-down", &ui::MINUS, format!("{} −", t("controls.tone")), -i16::from(TONE_STEP)))
            .child(el().key("tone-track").grow(1.0).h(6.0).radius(3.0).fill(ui::ink().alpha(0.1))
                .role("meter").label(words.as_str())
                .child(el().h(6.0).w_frac(share).radius(3.0).fill(blue()).motion(motion::SNAPPY)))
            .child(step("tone-up", &ui::PLUS, format!("{} +", t("controls.tone")), i16::from(TONE_STEP)))
            .child(label(&words, 13.0, 600.0, ui::ink().alpha(0.7)).w(44.0).align(Align::End)))
}

fn tone(s: &mut State, delta: i16) {
    let Some(volume) = s.snap.live.as_ref().and_then(|l| l.tone_volume) else { return };
    let next = (i16::from(volume) + delta).clamp(i16::from(TONE_MIN), i16::from(TONE_MAX)) as u8;
    if next == volume {
        return;
    }
    edit(s, |l| l.tone_volume = Some(next));
    write("tone volume", move |session| session.set_tone_volume(next).unwrap_or(false));
}

// ---- Windows settings -------------------------------------------------------------------------

/// The pair's settings (Hands-Free, low audio and mic latency, HD voice) and the app's own: mic
/// modes, the mixer, start with Windows, the case card, language. The hotkeys page comes later.
pub fn windows(pair: Option<&Pair>, prefs: &Prefs, service: &ServiceView, p: &Pal) -> Vec<El> {
    let mut out = Vec::new();
    // Limited mode: no mic through wair-pods and no Hands-Free switching (both need AAP).
    let limited = service.adapter_unsupported();
    if let Some(d) = pair.filter(|_| limited) {
        out.extend(group("pair-settings", None, vec![low_latency_row(d)], p).map(|g| {
            col().key("pair-group").w_full().gap(8.0).child(label(&d.name, 13.0, 600.0, ui::ink().alpha(0.6)).px(6.0)).child(g)
        }));
    } else if let Some(d) = pair {
        let address = d.address;
        let off = d.hands_free_off;
        let desc = t(if d.stereo_mic { "windows.handsFreeDesc" } else { "windows.handsFreeNoStereoMic" });
        let (title, hd_voice) = (t("windows.handsFree"), d.hd_voice_on());
        // HD voice keeps Windows' Hands-Free off.
        let row = if hd_voice {
            switch_disabled("hands-free", &title, Some(&desc), true)
        } else {
            switch_row("hands-free", &title, Some(&desc), off, move |s| {
                if let Some(pair) = s.snap.pairs.iter_mut().find(|p| p.address == address) {
                    pair.hands_free_off = !off;
                }
                command(move |c| c.set_hands_free_off(address, !off));
            })
        };
        let mut rows = vec![row, low_latency_row(d)];
        // Only for a pair whose mic comes through wair-pods.
        if d.mic_processed() {
            rows.push(low_latency_mic_row(d));
        }
        if d.hd_voice_offered() {
            rows.push(host_switch(d, "hd-voice", "windows.hdVoice", "windows.hdVoiceDesc", d.hd_voice, |p, on| p.hd_voice = on, |c, a, on| {
                c.set_hd_voice(a, on);
            }));
        }
        out.extend(group("pair-settings", None, rows, p).map(|g| {
            col().key("pair-group").w_full().gap(8.0).child(label(&d.name, 13.0, 600.0, ui::ink().alpha(0.6)).px(6.0)).child(g)
        }));
    }

    let startup = prefs.startup;
    let case_popup = prefs.case_popup;
    let connect_on_open = prefs.connect_on_open;
    let language = i18n::languages()
        .into_iter()
        .find(|l| l.code == prefs.language)
        .map_or_else(|| t("lang.sameAsWindows"), |l| l.name);
    let mut rows = vec![
        nav_row("to-mic-modes", &t("mic.modes"), Some(&t("mic.modesDesc")), Page::MicModes),
        nav_row("to-mixer", &t("mixer.title"), Some(&t("mixer.desc")), Page::Mixer),
        nav_row("to-hotkeys", &t("hotkeys.title"), Some(&t(if limited { "hotkeys.descLimited" } else { "hotkeys.desc" })), Page::Hotkeys),
        switch_row("startup", &t("windows.startup"), Some(&t("windows.startupDesc")), startup, move |s| {
            s.snap.prefs.startup = !startup;
            command(move |c| c.set_startup(!startup));
            crate::refresh_tray();
        }),
        switch_row("case-popup", &t("windows.casePopup"), Some(&t("windows.casePopupDesc")), case_popup, move |s| {
            s.snap.prefs.case_popup = !case_popup;
            command(move |c| c.set_case_popup(!case_popup));
        }),
        switch_row("connect-on-open", &t("windows.connectOnOpen"), Some(&t("windows.connectOnOpenDesc")), connect_on_open, move |s| {
            s.snap.prefs.connect_on_open = !connect_on_open;
            command(move |c| c.set_connect_on_open(!connect_on_open));
        }),
        choice_row("theme", &t("windows.theme"), &t("windows.themeDesc"), &names(&["windows.themeLight", "windows.themeDark", "windows.themeAuto"]),
            THEMES.iter().position(|&th| th == prefs.theme).or(Some(2)), pick_theme),
        nav_row("to-language", &t("lang.title"), Some(&language), Page::Language),
    ];
    if limited {
        rows.remove(0);
    }
    out.extend(group("app-settings", Some("app.name"), rows, p));
    if !limited && pair.is_some_and(|d| d.model.capabilities.has(Capabilities::HEART_RATE)) {
        out.extend(group("heart-overlay", Some("overlay.group"), heart_overlay_rows(&prefs.heart_overlay), p));
    }
    out.extend(service::update_group(service, p));
    out
}

/// Low audio latency: the keep-alive holds Windows' sound stream to the pair open. Changes only
/// while the pair is connected here; the battery note shows while it is on.
fn low_latency_row(d: &Pair) -> El {
    let address = d.address;
    let on = d.low_latency;
    let (title, desc) = (t("windows.latency"), t("windows.latencyDesc"));
    let switch = if d.conn == Conn::Connected {
        switch_row("low-latency", &title, Some(&desc), on, move |s| {
            if let Some(pair) = s.snap.pairs.iter_mut().find(|p| p.address == address) {
                pair.low_latency = !on;
            }
            command(move |c| c.set_low_latency(address, !on));
        })
    } else {
        switch_disabled("low-latency", &title, Some(&desc), on)
    };
    col().key("low-latency-cell").w_full()
        .child(switch)
        .children(on.then(|| note_row("low-latency-note", &t("windows.latencyNote"), true)))
}

/// A switch of the pair's host settings: changes only while the pair is connected here.
fn host_switch(
    d: &Pair,
    key: &str,
    title: &str,
    desc: &str,
    on: bool,
    show: fn(&mut Pair, bool),
    apply: fn(&std::sync::Arc<crate::backend::Core>, u64, bool),
) -> El {
    let address = d.address;
    let (title, desc) = (t(title), t(desc));
    if d.conn != Conn::Connected {
        return switch_disabled(key, &title, Some(&desc), on);
    }
    switch_row(key, &title, Some(&desc), on, move |s| {
        if let Some(pair) = s.snap.pairs.iter_mut().find(|p| p.address == address) {
            show(pair, !on);
        }
        command(move |c| apply(c, address, !on));
    })
}

/// Low mic latency: the mic streams all the time; the battery note shows while it is on (mono
/// sound too with HD voice).
fn low_latency_mic_row(d: &Pair) -> El {
    let on = d.low_latency_mic;
    let switch = host_switch(d, "low-latency-mic", "windows.latencyMic", "windows.latencyMicDesc", on, |p, on| p.low_latency_mic = on, |c, a, on| {
        c.set_low_latency_mic(a, on);
    });
    let note = if d.hd_voice_on() { "windows.latencyMicHdNote" } else { "windows.latencyMicNote" };
    col().key("low-latency-mic-cell").w_full()
        .child(switch)
        .children(on.then(|| note_row("low-latency-mic-note", &t(note), true)))
}

// ---- mic modes ------------------------------------------------------------------------------

/// From this many MMAC/s the hint says GMAC/s.
const GMAC: u32 = 1000;

/// A number with at most one decimal, in the interface language's decimal mark.
fn decimal(v: f32) -> String {
    let s = format!("{:.1}", (v * 10.0).round() / 10.0);
    let s = s.strip_suffix(".0").unwrap_or(&s).to_string();
    if i18n::decimal_comma() { s.replace('.', ",") } else { s }
}

/// A model's compute and delay ("mic.usage", or "mic.usageThreads" past one thread).
fn usage(o: &MicOption) -> String {
    let compute = match o.mmacs {
        0 => t("mic.computeDsp"),
        m if m >= GMAC => format!("{} GMAC/s", decimal(m as f32 / GMAC as f32)),
        m => format!("{} MMAC/s", decimal(m as f32)),
    };
    let delay = decimal(o.latency_ms);
    if o.threads > 1 {
        tf("mic.usageThreads", &[("threads", &o.threads.to_string()), ("compute", &compute), ("delay", &delay)])
    } else {
        tf("mic.usage", &[("compute", &compute), ("delay", &delay)])
    }
}

/// Four bars, as many filled as the model is heavy.
fn weight_meter(weight: &str) -> El {
    let filled = match weight {
        catalog::MEDIUM => 2,
        catalog::HEAVY => 3,
        catalog::VERY_HEAVY => 4,
        _ => 1,
    };
    row().gap(2.0).role("img").label(t(&format!("mic.weight.{weight}")))
        .children((0..4).map(|i| el().size(4.0, 10.0).radius(1.0).fill(ui::ink().alpha(if i < filled { 0.56 } else { 0.12 }))))
}

/// An option of a radio list: its check mark when picked, a spinner while it loads.
fn option_row(key: &str, title: &str, desc: Option<El>, on: bool, loading: bool, press: impl Fn(&mut State) + 'static) -> El {
    let mut texts = col().grow(1.0).min_w(0.0).gap(3.0)
        .child(text(title).font(TextStyle::new(15.0, 500.0)).color(ui::ink().alpha(0.92)).wrap());
    if let Some(desc) = desc {
        texts = texts.child(desc);
    }
    let end = if loading {
        Some(ui::spinner(ui::ink().alpha(0.5)))
    } else {
        on.then(|| icon(&ui::CHECK, 18.0).color(blue()))
    };
    row().key(key.to_string()).w_full().min_h(48.0).px(16.0).py(9.0).gap(12.0).center_y()
        .hover_fill(ui::ink().alpha(0.04)).role("radio").label(title).checked(on)
        .on_press(press)
        .child(texts)
        .children(end)
}

fn desc_text(words: &str) -> El { text(words).font(TextStyle::new(13.0, 450.0)).color(ui::ink().alpha(0.56)).wrap() }

/// The Mic modes page (`pages/micModes.tsx`): which modes the home page offers (at least one),
/// then each mode's models with their weight, compute and delay. The model loading for the
/// attached pair's mode shows a spinner.
pub fn mic_modes(mic: &MicView, pair: Option<&Pair>, p: &Pal) -> Vec<El> {
    let mut out = vec![text(t("mic.note")).key("mic-modes-note").font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.6)).wrap().px(6.0)];
    let enabled = &mic.config.modes;
    let modes = MicMode::ALL.into_iter().map(|mode| {
        let on = enabled.contains(&mode);
        let title = t(crate::hotkeys::mic_key(mode));
        row().key(format!("mic-mode-on-{}", mode.key())).w_full().min_h(48.0).px(16.0).py(10.0).gap(12.0).center_y()
            .role("checkbox").label(title.as_str()).checked(on)
            .on_press(move |s: &mut State| {
                let modes = &mut s.snap.mic.config.modes;
                if on && modes.len() <= 1 {
                    return;
                }
                if on { modes.remove(&mode) } else { modes.insert(mode) };
                let next = modes.clone();
                command(move |c| c.set_mic_modes(next));
            })
            .child(texts(&title, None))
            .child(check(on))
    }).collect();
    out.extend(group("mic-modes-on", Some("mic.modesGroup"), modes, p).map(|g| g.child(foot("mic-modes-foot", &t("mic.modesGroupDesc"), p))));
    // The attached pair's effective mode is the one that loads.
    let running = pair.filter(|d| d.conn == Conn::Connected).map(|d| mic.config.effective_mode(d.mic_mode));
    for mode in MicMode::ALL {
        let picked = mic.config.models.get(&mode).map_or(catalog::default_model(mode), String::as_str);
        let rows = catalog::models(mode).iter().map(|o| {
            let id = o.id;
            let (title, desc) = if id == "raw" {
                (t("mic.raw"), desc_text(&t("mic.rawDesc")))
            } else {
                (o.name.to_string(), row().gap(8.0).center_y().child(weight_meter(o.weight)).child(desc_text(&usage(o)).grow(1.0).min_w(0.0)))
            };
            let loading = running == Some(mode) && mic.loading.mode.as_deref() == Some(id);
            option_row(&format!("mic-model-{}-{id}", mode.key()), &title, Some(desc), picked == id, loading, move |s: &mut State| {
                s.snap.mic.config.models.insert(mode, id.to_string());
                command(move |c| c.set_mic_model(mode, id));
            })
        }).collect();
        out.extend(group(&format!("mic-models-{}", mode.key()), Some(crate::hotkeys::mic_key(mode)), rows, p));
    }
    out
}

/// The Voice enhancement page (`pages/enhancement.tsx`): Off or one of the enhancements, for every
/// pair; the one loading shows a spinner.
pub fn enhancement(mic: &MicView, p: &Pal) -> Vec<El> {
    let current = mic.config.enhancement.as_deref();
    let loading = mic.loading.enhancement.as_deref();
    let off = option_row("enhancement-off", &t("mic.off"), None, current.is_none(), loading == Some(""), |s: &mut State| {
        s.snap.mic.config.enhancement = None;
        command(|c| c.set_enhancement(None));
    });
    let rows = std::iter::once(off).chain(catalog::ENHANCEMENTS.iter().map(|o| {
        let id = o.id;
        option_row(&format!("enhancement-{id}"), &enhancement_name(Some(id)), None, current == Some(id), loading == Some(id), move |s: &mut State| {
            s.snap.mic.config.enhancement = Some(id.to_string());
            command(move |c| c.set_enhancement(Some(id)));
        })
    })).collect();
    group("enhancements", None, rows, p).into_iter().collect()
}

// ---- mixer ------------------------------------------------------------------------------------

/// Shown whatever the filters: ticked or active. Else disabled endpoints follow "Show disabled
/// devices", unplugged ones "Show disconnected devices".
fn mixer_shown(m: &MixerView, d: &MixerItem) -> bool {
    if d.on || d.state == MixerState::Active {
        return true;
    }
    if d.state == MixerState::Disabled { !m.hide_disabled } else { !m.hide_disconnected }
}

/// One endpoint: its tick, and its volume while ticked.
fn mixer_row(d: &MixerItem) -> El {
    let active = d.state == MixerState::Active;
    let on = d.on;
    let id = d.id.clone();
    let desc = (!active).then(|| t(if d.state == MixerState::Disabled { "mixer.disabled" } else { "mixer.notConnected" }));
    let mut texts = col().grow(1.0).min_w(0.0).gap(2.0)
        .child(text(d.name.as_str()).font(TextStyle::new(15.0, 500.0)).color(ui::ink().alpha(if active { 0.92 } else { 0.5 })).wrap());
    if let Some(desc) = desc {
        texts = texts.child(text(desc).font(TextStyle::new(13.0, 450.0)).color(ui::ink().alpha(0.45)).wrap());
    }
    let pick_id = id.clone();
    let pick = row().key(format!("mixer-pick-{id}")).w_full().min_h(48.0).px(16.0).py(10.0).gap(12.0).center_y()
        .role("checkbox").label(d.name.as_str()).checked(on)
        .on_press(move |s: &mut State| {
            if let Some(d) = s.snap.mixer.devices.iter_mut().find(|d| d.id == pick_id) {
                d.on = !on;
            }
            let id = pick_id.clone();
            command(move |c| c.set_mixer_picked(&id, !on));
        })
        .child(texts)
        .child(check(on));
    let mut cell = col().key(format!("mixer-{id}")).w_full().child(pick);
    if on {
        let a11y = tf("mixer.volume", &[("name", &d.name)]);
        let range = Range { min: 0, max: 100, step: 1 };
        cell = cell.child(row().key(format!("mixer-volume-{id}")).w_full().px(16.0).pb(10.0).gap(12.0).center_y()
            .child(slider(&format!("mixer-slider-{id}"), &a11y, d.volume, range, move |s, v, done| {
                let slide = Slide::Mixer(id.clone(), v);
                slide.patch(&mut s.snap);
                s.slide = (!done).then_some(slide);
                let id = id.clone();
                command(move |c| c.set_mixer_volume(&id, v, done));
            }))
            .child(slider_value(d.volume)));
    }
    cell
}

/// The Mixer page (`pages/mixer.tsx`): what it does, its on/off, the filters, then the input and
/// output endpoints. While it is off the picks stay editable but look inactive.
pub fn mixer(m: &MixerView, p: &Pal) -> Vec<El> {
    let mut out = vec![text(t("mixer.note")).key("mixer-note").font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.6)).wrap().px(6.0)];
    if !m.available {
        out.push(surface(row().key("mixer-unavailable").w_full().padding(16.0).gap(10.0), 12.0, p)
            .child(icon(&ui::WARN16, 16.0).color(ui::amber()))
            .child(text(t("mixer.unavailable")).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.75)).wrap().grow(1.0).min_w(0.0)));
    }
    let enabled = m.enabled;
    out.extend(group("mixer-on", None, vec![switch_row("mixer-enabled", &t("mixer.enabled"), Some(&t("mixer.enabledDesc")), enabled, move |s| {
        s.snap.mixer.enabled = !enabled;
        command(move |c| c.set_mixer_enabled(!enabled));
    })], p));
    let (disconnected, disabled) = (!m.hide_disconnected, !m.hide_disabled);
    out.extend(group("mixer-filters", None, vec![
        switch_row("mixer-show-disconnected", &t("mixer.showDisconnected"), None, disconnected, move |s| {
            s.snap.mixer.hide_disconnected = disconnected;
            command(move |c| c.set_mixer_filter(false, !disconnected));
        }),
        switch_row("mixer-show-disabled", &t("mixer.showDisabled"), None, disabled, move |s| {
            s.snap.mixer.hide_disabled = disabled;
            command(move |c| c.set_mixer_filter(true, !disabled));
        }),
    ], p));
    let list = |input: bool| -> Vec<El> { m.devices.iter().filter(|d| d.input == input && mixer_shown(m, d)).map(mixer_row).collect() };
    let (inputs, outputs) = (list(true), list(false));
    if inputs.is_empty() && outputs.is_empty() {
        out.push(surface(col().key("mixer-empty").w_full().padding(20.0).items_center(), 12.0, p)
            .child(text(t("mixer.empty")).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.6)).wrap().align(Align::Center)));
        return out;
    }
    let dim = |g: El| if enabled { g } else { g.opacity(0.5) };
    out.extend(group("mixer-inputs", Some("mixer.inputs"), inputs, p).map(dim));
    out.extend(group("mixer-outputs", Some("mixer.outputs"), outputs, p).map(dim));
    out
}

/// The heart-rate overlay: on or off, then its look, size and place.
fn heart_overlay_rows(h: &HeartOverlay) -> Vec<El> {
    let on = h.enabled;
    let mut rows = vec![switch_row("heart-overlay-on", &t("overlay.title"), Some(&t("overlay.desc")), on, move |s| {
        set_heart(s, move |h| h.enabled = !on);
    })];
    if on {
        rows.push(choice_row("overlay-style", &t("overlay.style"), &t("overlay.styleDesc"), &names(&["overlay.styleHeart", "overlay.styleBpm"]),
            Some(usize::from(h.style == "bpm")), pick_overlay_style));
        rows.push(choice_row("overlay-color", &t("overlay.color"), &t("overlay.colorDesc"), &names(&["overlay.colorFixed", "overlay.colorZones"]),
            Some(usize::from(h.color_mode == "zones")), pick_overlay_color));
        rows.push(overlay_size_row(h.scale));
        rows.push(overlay_place_row(h));
        let moving = !h.locked;
        rows.push(switch_row("overlay-move", &t("overlay.move"), Some(&t("overlay.moveDesc")), moving, move |s| {
            set_heart(s, move |h| h.locked = moving);
        }));
    }
    rows
}

/// Changes the overlay's settings, and shows the change at once.
fn set_heart(s: &mut State, f: impl Fn(&mut HeartOverlay)) {
    f(&mut s.snap.prefs.heart_overlay);
    crate::heart_overlay::follow(&s.snap);
    command(move |c| c.set_heart_overlay(f));
}

/// The overlay's size; it follows the slider and is stored when let go.
fn overlay_size_row(scale: i32) -> El {
    let range = Range { min: HeartOverlay::MIN_SCALE, max: HeartOverlay::MAX_SCALE, step: 5 };
    let title = t("overlay.size");
    col().key("overlay-size-row").w_full().px(16.0).py(12.0).gap(10.0)
        .child(texts(&title, None))
        .child(row().w_full().gap(12.0).center_y()
            .child(slider("overlay-size", &title, scale, range, move |s, v, done| {
                let slide = Slide::HeartScale(v);
                slide.patch(&mut s.snap);
                s.slide = (!done).then_some(slide);
                crate::heart_overlay::sizing((!done).then_some(v));
                if done {
                    set_heart(s, move |h| h.scale = v);
                }
            }))
            .child(slider_value(scale)))
}

/// The overlay's corner, two over two as on the screen; none is picked once it was dragged.
fn overlay_place_row(h: &HeartOverlay) -> El {
    let at = HeartOverlay::CORNERS.iter().position(|c| *c == h.corner).filter(|_| h.x.is_none() || h.y.is_none());
    let top = names(&["overlay.topLeft", "overlay.topRight"]);
    let bottom = names(&["overlay.bottomLeft", "overlay.bottomRight"]);
    col().key("overlay-place-row").w_full().px(16.0).py(12.0).gap(10.0)
        .child(texts(&t("overlay.position"), Some(&t("overlay.positionDesc"))))
        .child(col().w_full().gap(6.0)
            .child(segmented("overlay-top", &top, at.filter(|i| *i < 2), pick_overlay_corner))
            .child(segmented("overlay-bottom", &bottom, at.and_then(|i| i.checked_sub(2)), |s, i| pick_overlay_corner(s, i + 2))))
}

fn pick_overlay_corner(s: &mut State, i: usize) {
    set_heart(s, move |h| {
        h.corner = HeartOverlay::CORNERS[i].into();
        (h.x, h.y) = (None, None);
    });
}

fn pick_overlay_style(s: &mut State, i: usize) {
    let style = if i == 1 { "bpm" } else { "heartBpm" };
    set_heart(s, move |h| h.style = style.into());
}

fn pick_overlay_color(s: &mut State, i: usize) {
    let mode = if i == 1 { "zones" } else { "fixed" };
    set_heart(s, move |h| h.color_mode = mode.into());
}

const THEMES: [&str; 3] = ["light", "dark", "auto"];

fn pick_theme(s: &mut State, i: usize) {
    let theme = THEMES[i];
    s.snap.prefs.theme = theme.to_string();
    ui::set_theme(theme);
    command(move |c| c.set_theme(theme));
}

// ---- language ---------------------------------------------------------------------------------

/// A row with a check mark on the picked one.
fn pick_row(key: &str, title: &str, desc: Option<&str>, on: bool, press: impl Fn(&mut State) + 'static) -> El {
    row().key(key.to_string()).w_full().min_h(48.0).px(16.0).py(8.0).gap(12.0).center_y()
        .hover_fill(ui::ink().alpha(0.04)).role("radio").label(title).checked(on)
        .on_press(press)
        .child(texts(title, desc))
        .children(on.then(|| icon(&ui::CHECK, 18.0).color(blue())))
}

fn pick_language(s: &mut State, code: &str) {
    s.snap.prefs.language = code.to_string();
    i18n::set(code);
    let code = code.to_string();
    command(move |c| c.set_language(&code));
    crate::refresh_tray();
}

/// "Same as Windows", then every language by its own name.
pub fn language(prefs: &Prefs, p: &Pal) -> Vec<El> {
    let system = prefs.language == "system" || prefs.language.is_empty();
    let same = pick_row("lang-system", &t("lang.sameAsWindows"), None, system, |s| pick_language(s, "system"));
    let all = i18n::languages()
        .into_iter()
        .map(|l| {
            let on = !system && l.code.eq_ignore_ascii_case(&prefs.language);
            let code = l.code.clone();
            let desc = (l.english != l.name).then_some(l.english.as_str());
            pick_row(&format!("lang-{}", l.code), &l.name, desc, on, move |s| pick_language(s, &code))
        })
        .collect();
    [
        group("lang-same", None, vec![same], p),
        group("lang-all", Some("lang.all"), all, p),
        Some(text(t("lang.foot")).key("lang-foot").font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(0.55)).wrap().px(6.0)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// ---- legal ------------------------------------------------------------------------------------

/// Home's last line: not affiliated with Apple, and a link to the legal page.
pub fn legal_foot() -> El {
    col().key("legal-foot").w_full().gap(4.0).px(6.0).pb(8.0).items_center()
        .child(text(t("legal.footer")).font(TextStyle::new(11.5, 500.0)).color(ui::ink().alpha(0.5)).wrap().align(Align::Center))
        .child(row().key("legal-link").px(8.0).py(4.0).radius(8.0).hover_fill(ui::ink().alpha(0.05))
            .role("link").label(t("legal.link"))
            .on_press(|s: &mut State| s.page = Page::Legal)
            .child(label(&t("legal.link"), 12.0, 600.0, blue())))
}

/// `file` next to the executable (installed), else the repository's `fallback` (development),
/// opened in the default viewer.
fn open_legal(file: &'static str, fallback: &'static str) {
    let installed = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(file)));
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(fallback);
    let Some(path) = installed.filter(|p| p.is_file()).or_else(|| repo.is_file().then_some(repo)) else {
        log::warn!("legal: {file} missing");
        return;
    };
    if let Err(e) = std::process::Command::new("explorer.exe").arg(&path).spawn() {
        log::warn!("legal: {} not opened: {e}", path.display());
    }
}

/// A row that opens a file: its label and what pressing it does.
type OpenRow<'a> = (&'a str, fn(&mut State));

fn legal_section(key: &str, title: &str, body: &str, open: Option<OpenRow>, p: &Pal) -> Option<El> {
    // A column, so the body wraps at the card's width.
    let mut rows = vec![col().key(format!("{key}-body")).w_full().px(16.0).py(12.0)
        .child(text(t(body)).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.75)).wrap())];
    if let Some((name, press)) = open {
        let name = t(name);
        rows.push(row().key(format!("{key}-open")).w_full().h(46.0).px(16.0).gap(12.0).center_y()
            .hover_fill(ui::ink().alpha(0.04)).role("link").label(name.as_str())
            .on_press(press)
            .child(label(&name, 14.0, 560.0, ui::ink().alpha(0.88)))
            .child(el().grow(1.0))
            .child(icon(&ui::EXTERNAL, 16.0).color(ui::ink().alpha(0.4))));
    }
    group(key, Some(title), rows, p)
}

/// The adapter note, then who owns what, the licence, the warranty and where to ask.
pub fn legal(p: &Pal) -> Vec<El> {
    let adapter = surface(col().key("legal-adapter").w_full().padding(18.0).gap(6.0), 12.0, p)
        .child(label(&t("legal.adapterTitle"), 15.0, 650.0, ui::ink().alpha(0.9)))
        .child(text(t("legal.adapterBody")).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.7)).wrap());
    let sections = [
        legal_section("legal-apple", "legal.notAppleTitle", "legal.notAppleBody", None, p),
        legal_section("legal-marks", "legal.trademarksTitle", "legal.trademarksBody", None, p),
        legal_section("legal-own", "legal.ownFeaturesTitle", "legal.ownFeaturesBody", None, p),
        legal_section("legal-third", "legal.thirdPartyTitle", "legal.thirdPartyBody",
            Some(("legal.openNotices", |_| open_legal("THIRD-PARTY-NOTICES.txt", "THIRD-PARTY-NOTICES.txt"))), p),
        legal_section("legal-license", "legal.licenseTitle", "legal.licenseBody",
            Some(("legal.openLicense", |_| open_legal("LICENSE.txt", "LICENSE"))), p),
        legal_section("legal-warranty", "legal.warrantyTitle", "legal.warrantyBody", None, p),
        legal_section("legal-contact", "legal.contactTitle", "legal.contactBody", None, p),
    ];
    std::iter::once(adapter).chain(sections.into_iter().flatten()).collect()
}

// ---- first run, pairing, the pair picker ------------------------------------------------------

/// Opens a Windows settings page (`ms-settings:` and the like) the way the shell does.
pub fn launch(uri: &str) {
    if let Err(e) = std::process::Command::new("explorer.exe").arg(uri).spawn() {
        log::warn!("{uri} not opened: {e}");
    }
}

/// An icon in a soft tile, a title and a line under it.
fn fact(key: &str, glyph: &'static rune::Icon, title: &str, desc: &str, end: Option<El>) -> El {
    row().key(key.to_string()).w_full().gap(14.0).center_y()
        .child(row().size(40.0, 40.0).center().radius(12.0).continuous_corners().fill(blue().alpha(0.12))
            .child(icon(glyph, 20.0).color(blue())))
        .child(texts(title, Some(desc)))
        .children(end)
}

/// The welcome page: what the app does, Start with Windows, and the terms to accept. The
/// microphone line comes with the virtual mic in phase 4.
pub fn first_run(prefs: &Prefs, p: &Pal) -> Vec<El> {
    let startup = prefs.startup;
    let welcome = col().key("welcome").w_full().gap(10.0).px(6.0).pt(12.0)
        .child(text(t("firstRun.title")).font(TextStyle::new(26.0, 700.0)).color(ui::ink().alpha(0.92)).wrap())
        .child(text(t("firstRun.body")).font(TextStyle::new(14.0, 500.0)).color(ui::ink().alpha(0.65)).wrap());
    let facts = surface(col().key("facts").w_full().padding(18.0).gap(18.0), 12.0, p)
        .child(fact("fact-tray", &ui::TRAY, &t("firstRun.trayTitle"), &t("firstRun.trayDesc"), None))
        .child(fact("fact-startup", &ui::POWER, &t("windows.startup"), &t("firstRun.startupDesc"),
            Some(row().key("startup-switch").role("switch").label(t("windows.startup")).checked(startup)
                .on_press(move |s: &mut State| {
                    s.snap.prefs.startup = !startup;
                    command(move |c| c.set_startup(!startup));
                    crate::refresh_tray();
                })
                .child(switch(startup)))));
    let terms = surface(col().key("terms").w_full().padding(18.0).gap(8.0), 12.0, p)
        .child(label(&t("legal.firstRunTitle"), 15.0, 650.0, ui::ink().alpha(0.9)))
        .child(text(t("legal.firstRunBody")).font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.7)).wrap())
        .child(row().key("read-terms").pt(4.0)
            .child(ui::subtle("read-terms-button", &t("legal.readTerms"), p).w(220.0)
                .on_press(|s: &mut State| s.page = Page::Legal)));
    let agree = ui::primary("agree", &t("firstRun.agree"), false)
        .on_press(|s: &mut State| {
            s.snap.prefs.first_run = false;
            s.page = Page::Home;
            crate::turn_home();
            command(|c| c.finish_first_run());
        });
    vec![welcome, facts, terms, agree]
}

/// How to pair new AirPods, and Windows' "Add a device".
pub fn pair_guide(p: &Pal) -> Vec<El> {
    let step = |n: u8, title: &str, desc: &str| {
        row().key(format!("pair-step-{n}")).w_full().gap(14.0).center_y()
            .child(row().size(32.0, 32.0).center().radius(16.0).fill(blue().alpha(0.12))
                .child(label(&n.to_string(), 14.0, 700.0, blue())))
            .child(texts(&t(title), Some(&t(desc))))
    };
    let steps = surface(col().key("pair-steps").w_full().padding(18.0).gap(18.0), 12.0, p)
        .child(step(1, "pair.step1Title", "pair.step1Desc"))
        .child(step(2, "pair.step2Title", "pair.step2Desc"))
        .child(step(3, "pair.step3Title", "pair.step3Desc"));
    let add = ui::primary("add-device", &t("pair.addDevice"), false)
        .on_press(|_: &mut State| launch("ms-settings-connectabledevices:devicediscovery"));
    vec![steps, add]
}

/// With several pairs, one chip each to pick which the window shows, and pairing a new one.
pub fn pair_picker(pairs: &[Pair], shown: u64, p: &Pal) -> Option<El> {
    if pairs.len() < 2 {
        return None;
    }
    let chips = pairs.iter().map(|d| {
        let on = d.address == shown;
        let address = d.address;
        let mut c = row().key(format!("pick-{address:x}")).h(32.0).px(14.0).center().radius(16.0).continuous_corners()
            .role("radio").label(d.name.as_str()).checked(on)
            .on_press(move |s: &mut State| s.selected = Some(address))
            .child(label(&d.name, 12.5, if on { 640.0 } else { 540.0 }, ui::ink().alpha(if on { 0.9 } else { 0.65 })));
        c = if on { c.fill(ui::knob().alpha(0.95)).box_shadow(Shadow::core_animation(0.0, 1.0, 4.0, ui::shade(0.12))) } else { c.hover_fill(ui::ink().alpha(0.05)) };
        c
    });
    let add = row().key("pick-new").h(32.0).px(12.0).center().radius(16.0).hover_fill(ui::ink().alpha(0.05))
        .role("link").label(t("menu.pairNew"))
        .on_press(|s: &mut State| s.page = Page::Pair)
        .child(icon(&ui::PLUS, 14.0).color(blue()));
    Some(surface(row().key("pair-picker").w_full().padding(4.0).gap(4.0).center_y().wrap(), 12.0, p).children(chips).child(add))
}
