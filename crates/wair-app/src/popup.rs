//! The nearby popup: a card at the bottom-right corner that never takes focus.
//!
//! Views, as in the current app: the case-open battery card, the offer to connect a nearby pair,
//! connecting, connected, failed, and a list when several pairs are nearby. It shows the core's
//! offers and case card ([`live`]); the tray's demo items start each flow with simulated data.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{
    Align, Cx, El, Image, ImageCache, ImageLimits, OverlayHandle, Shadow, SurfaceFit, SystemMaterial,
    Transition, Tx, Waker, col, el, icon, row, text, TextStyle,
};

use crate::backend::{self, Snapshot};
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, label};
use wair_core::device::{Battery, BatteryStatus};
use wair_core::nearby::OfferState;

pub const WINDOW: (f32, f32) = (384.0, 620.0);
const CARD_W: f32 = 352.0;
/// The art's width; the batteries' halves line up with it.
const ART_W: f32 = 300.0;
/// A finished connection or an open case stays on screen this long, as in the current app.
const SHOWN_FOR: Duration = Duration::from_secs(12);
const CONNECT_TAKES: Duration = Duration::from_millis(2200);
const BATTERY_TICK: Duration = Duration::from_millis(2500);
/// How long a live offer shows as the case card first: Windows took 1.2 to 2.2 s to reconnect the
/// pair it last had in the live tests.
const REVEAL_AFTER: Duration = Duration::from_secs(3);

/// The overlay's handle, so the popup can hide itself and the tray can drive it.
pub static HANDLE: OnceLock<OverlayHandle<PopupState>> = OnceLock::new();
/// Opens the main window (set by `main`).
pub static OPEN_MAIN: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// The animations, by the model table's art name.
pub const ARTS: [(&str, &[u8]); 3] = [
    ("pro", include_bytes!("../assets/airpods-pro-3.webp")),
    ("airpods4", include_bytes!("../assets/airpods-4-anc.webp")),
    ("max", include_bytes!("../assets/airpods-max.webp")),
];

/// The animation for a model's art name ("airpods" has none of its own yet).
pub fn art_of(art: &str) -> &'static str {
    match art {
        "max" => "max",
        "airpods4" | "airpods" => "airpods4",
        _ => "pro",
    }
}

#[derive(Clone, Copy)]
pub struct Bat {
    pub pct: u8,
    pub charging: bool,
}

const fn bat(pct: u8, charging: bool) -> Option<Bat> { Some(Bat { pct, charging }) }

#[derive(Clone)]
pub struct Device {
    /// 0 for the demos' simulated pairs.
    pub address: u64,
    pub name: String,
    pub art: &'static str,
    pub left: Option<Bat>,
    pub right: Option<Bat>,
    pub case: Option<Bat>,
    /// Over-ear headphones report one battery.
    pub headphone: Option<Bat>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    /// The case of an already-connected pair was opened: batteries only.
    CaseOpen,
    /// A pair connected to another device is nearby: offer to connect it here.
    Offer,
    Connecting,
    Connected,
    Failed,
    /// Several pairs are nearby: pick one.
    Several,
}

/// What the tray's demo items start.
#[derive(Clone, Copy)]
pub enum Demo {
    CaseOpen,
    Nearby,
    NearbyMax,
    Several,
    Fails,
}

pub struct PopupState {
    pub view: View,
    pub devices: Vec<Device>,
    pub active: usize,
    /// Shows the "simulated batteries" note.
    pub preview: bool,
    /// Shows the core's offers and case card, not a demo.
    pub live: bool,
    /// What the live content was made from, to tell a new presentation from an update.
    shown: Vec<u64>,
    case_presentation: u64,
    fail_next: bool,
    /// Bumped on every new presentation, so the card plays its entrance again.
    epoch: u32,
    connect_at: Option<Instant>,
    close_at: Option<Instant>,
    tick_at: Option<Instant>,
    /// The pairs on offer and when they first were: Windows reconnects the pair it last had on its
    /// own a second or two after the lid opens, so the Connect buttons wait [`REVEAL_AFTER`].
    offer_since: Option<(Vec<u64>, Instant)>,
    /// The offer view shown once `reveal_at` comes, the case card until then.
    held: Option<View>,
    reveal_at: Option<Instant>,
    _cache: Option<ImageCache>,
    animations: Vec<(&'static str, Image)>,
}

impl Default for PopupState {
    fn default() -> Self {
        let mut s = PopupState {
            view: View::CaseOpen,
            devices: Vec::new(),
            active: 0,
            preview: true,
            live: false,
            shown: Vec::new(),
            case_presentation: 0,
            fail_next: false,
            epoch: 0,
            connect_at: None,
            close_at: None,
            tick_at: None,
            offer_since: None,
            held: None,
            reveal_at: None,
            _cache: None,
            animations: Vec::new(),
        };
        apply(&mut s, Demo::CaseOpen);
        s
    }
}

pub fn setup(s: &mut PopupState, waker: Waker) {
    // Stream the animations instead of keeping every decoded frame (90 MB each eager, under 2 MB streamed).
    let cache = ImageCache::new(waker)
        .with_default_limits(ImageLimits::new().with_stream_animations_over(4 << 20).with_mips(false));
    s.animations = ARTS.iter().map(|(art, bytes)| (*art, cache.load(*bytes))).collect();
    s._cache = Some(cache);
}

// ---- mock devices -----------------------------------------------------------------------------

fn demo(name: &str, art: &'static str, [left, right, case, headphone]: [Option<Bat>; 4]) -> Device {
    Device { address: 0, name: name.into(), art, left, right, case, headphone }
}
fn pro3_in_case() -> Device { demo("AirPods Pro 3", "pro", [bat(85, true), bat(90, true), bat(65, false), None]) }
fn pro3() -> Device { demo("AirPods Pro 3", "pro", [bat(85, false), bat(90, false), bat(65, false), None]) }
fn four() -> Device { demo("AirPods 4", "airpods4", [bat(42, false), bat(38, false), bat(8, false), None]) }
fn max() -> Device { demo("AirPods Max", "max", [None, None, None, bat(58, false)]) }

/// Puts the popup in a demo's first state, without timers (also used by the headless scenes).
fn apply(s: &mut PopupState, demo: Demo) {
    s.epoch += 1;
    s.active = 0;
    s.preview = true;
    s.live = false;
    s.shown.clear();
    s.fail_next = false;
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
    unhold(s);
    (s.devices, s.view) = match demo {
        Demo::CaseOpen => (vec![pro3_in_case()], View::CaseOpen),
        Demo::Nearby => (vec![pro3()], View::Offer),
        Demo::NearbyMax => (vec![max()], View::Offer),
        Demo::Several => (vec![pro3(), four(), max()], View::Several),
        Demo::Fails => (vec![four()], View::Offer),
    };
    s.fail_next = matches!(demo, Demo::Fails);
}

/// Starts a demo: resets the state, then shows the popup.
pub fn start(s: &mut PopupState, demo: Demo, tx: &mut Tx) {
    apply(s, demo);
    let now = Instant::now();
    if s.view == View::CaseOpen {
        s.close_at = Some(now + SHOWN_FOR);
        s.tick_at = Some(now + BATTERY_TICK);
    }
    tx.animated();
    schedule(s, tx);
}

// ---- actions ----------------------------------------------------------------------------------

fn schedule(s: &PopupState, tx: &mut Tx) {
    if let Some(next) = [s.connect_at, s.close_at, s.tick_at, s.reveal_at].into_iter().flatten().min() {
        tx.wake_after(next.saturating_duration_since(Instant::now()));
    }
}

fn connect(s: &mut PopupState, index: usize, tx: &mut Tx) {
    s.active = index;
    s.view = View::Connecting;
    if s.live {
        // The core's offer moves to Connecting, then to its result, through the next snapshots.
        if let (Some(core), Some(d)) = (backend::get(), s.devices.get(index)) {
            core.connect_offer(d.address);
        }
        return;
    }
    s.connect_at = Some(Instant::now() + CONNECT_TAKES);
    schedule(s, tx);
}

fn cancel(s: &mut PopupState) {
    s.connect_at = None;
    s.view = View::Offer;
    if let (true, Some(core)) = (s.live, backend::get()) {
        core.cancel_offer();
    }
}

fn dismiss(s: &mut PopupState) {
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
    s.held = None;
    s.reveal_at = None;
    if s.live {
        // Hidden until the next lid opening; an empty snapshot follows.
        let shown: Vec<u64> = s.devices.iter().map(|d| d.address).collect();
        if let Some(core) = backend::get() {
            core.dismiss(&shown);
        }
        s.shown.clear();
    }
    if let Some(h) = HANDLE.get() {
        h.fade_out(Duration::from_millis(220));
    }
}

pub(crate) fn bat_of(b: Battery) -> Option<Bat> { b.percent.map(|pct| Bat { pct, charging: b.status == BatteryStatus::Charging }) }

/// Shows the core's content, as `PopupContent.Select` picks it: the nearby offers first, else the
/// case card of a connected pair. Runs on the core's snapshot thread.
pub fn live(snap: &Snapshot) {
    let Some(h) = HANDLE.get() else { return };
    let offers = snap.offers.clone();
    let case = snap.case.clone();
    h.update(move |s, tx| {
        // A demo on screen keeps it until it closes.
        if !s.live && s.close_at.or(s.connect_at).is_some() {
            return;
        }
        let (devices, mut view, presentation): (Vec<Device>, View, u64) = if !offers.is_empty() {
            let devices = offers
                .iter()
                .map(|o| Device {
                    address: o.address,
                    name: o.name.clone(),
                    art: art_of(o.model.art),
                    left: bat_of(o.batteries.left),
                    right: bat_of(o.batteries.right),
                    case: bat_of(o.batteries.case),
                    headphone: bat_of(o.batteries.headphone),
                })
                .collect();
            let view = match offers.as_slice() {
                [one] => match one.state {
                    OfferState::Offer => View::Offer,
                    OfferState::Connecting => View::Connecting,
                    OfferState::Connected => View::Connected,
                    OfferState::Failed => View::Failed,
                },
                _ if offers.iter().any(|o| o.state != OfferState::Offer) => {
                    // One of several is connecting or done: show that one.
                    let i = offers.iter().position(|o| o.state != OfferState::Offer).unwrap_or(0);
                    s.active = i;
                    match offers[i].state {
                        OfferState::Connecting => View::Connecting,
                        OfferState::Connected => View::Connected,
                        _ => View::Failed,
                    }
                }
                _ => View::Several,
            };
            (devices, view, 0)
        } else if let Some((adv, presentation)) = &case {
            let b = &adv.batteries;
            let d = Device {
                address: adv.address,
                name: adv.name.clone(),
                art: art_of(adv.model.art),
                left: bat_of(b.left),
                right: bat_of(b.right),
                case: bat_of(b.case),
                headphone: bat_of(b.headphone),
            };
            (vec![d], View::CaseOpen, *presentation)
        } else {
            unhold(s);
            if s.live && !s.shown.is_empty() {
                s.shown.clear();
                s.close_at = None;
                h_fade_out();
            }
            return;
        };
        let addresses: Vec<u64> = devices.iter().map(|d| d.address).collect();
        let now = Instant::now();
        if matches!(view, View::Offer | View::Several) {
            // The case card until the buttons are due; a link that comes up first turns the offer
            // Connected, and the buttons never show.
            let since = match &s.offer_since {
                Some((a, at)) if *a == addresses => *at,
                _ => {
                    s.offer_since = Some((addresses.clone(), now));
                    now
                }
            };
            if now < since + REVEAL_AFTER {
                s.held = Some(view);
                s.reveal_at = Some(since + REVEAL_AFTER);
                view = View::CaseOpen;
            } else {
                s.held = None;
                s.reveal_at = None;
            }
        } else {
            s.held = None;
            s.reveal_at = None;
            if offers.is_empty() {
                s.offer_since = None;
            }
        }
        let fresh = !s.live || s.shown.is_empty() || addresses != s.shown || presentation != s.case_presentation;
        if !matches!(view, View::Connecting | View::Connected | View::Failed) && offers.len() < 2 {
            s.active = 0;
        }
        s.live = true;
        s.preview = false;
        s.devices = devices;
        let was = s.view;
        s.view = view;
        s.shown = addresses;
        s.case_presentation = presentation;
        s.connect_at = None;
        s.tick_at = None;
        // A finished connection and a case card close on their own; a Connected offer is then dismissed.
        if s.held.is_some() {
            s.close_at = None;
        } else if (view == View::Connected && was != View::Connected) || (view == View::CaseOpen && fresh) {
            s.close_at = Some(now + SHOWN_FOR);
        } else if !matches!(view, View::Connected | View::CaseOpen) {
            s.close_at = None;
        }
        if fresh {
            s.epoch += 1;
            if let Some(h) = HANDLE.get() {
                h.fade_in(Duration::from_millis(180));
            }
        }
        tx.animated();
        schedule(s, tx);
    });
}

/// Forgets an offer waiting for its buttons.
fn unhold(s: &mut PopupState) {
    s.offer_since = None;
    s.held = None;
    s.reveal_at = None;
}

fn h_fade_out() {
    if let Some(h) = HANDLE.get() {
        h.fade_out(Duration::from_millis(220));
    }
}

fn open_main(s: &mut PopupState) {
    if let Some(open) = OPEN_MAIN.get() {
        open();
    }
    dismiss(s);
}

/// Runs the timers: connection result, live battery changes, and closing.
pub fn poll(s: &mut PopupState, _: f64, tx: &mut Tx) -> bool {
    let now = Instant::now();
    let mut changed = false;
    if s.connect_at.is_some_and(|t| now >= t) {
        s.connect_at = None;
        if s.fail_next {
            s.fail_next = false;
            s.view = View::Failed;
        } else {
            s.view = View::Connected;
            s.close_at = Some(now + SHOWN_FOR);
        }
        tx.animated();
        changed = true;
    }
    if s.tick_at.is_some_and(|t| now >= t) {
        // While the case is open, the buds in it charge a little.
        if let Some(d) = s.devices.get_mut(s.active) {
            for b in [&mut d.left, &mut d.right, &mut d.case].into_iter().flatten() {
                if b.charging && b.pct < 100 {
                    b.pct += 1;
                }
            }
        }
        s.tick_at = Some(now + BATTERY_TICK);
        changed = true;
    }
    if s.reveal_at.is_some_and(|t| now >= t) {
        // Nothing connected the pair in time: the offer's buttons show.
        s.reveal_at = None;
        if let Some(view) = s.held.take() {
            s.view = view;
            s.close_at = None;
            tx.animated();
            changed = true;
        }
    }
    if s.close_at.is_some_and(|t| now >= t) {
        dismiss(s);
    }
    schedule(s, tx);
    changed
}

// ---- view -------------------------------------------------------------------------------------

pub fn view(s: &PopupState, cx: &mut Cx<PopupState>) -> El {
    let p = ui::pal(ui::dark(cx.system_dark()));
    let body = match s.view {
        View::Several => several(s, &p),
        View::Failed => failed(&p),
        _ => device(s, &p),
    };
    let card = col().key(format!("card-{}", s.epoch)).w(CARD_W).padding(22.0).pt(20.0).gap(14.0).items_center()
        .radius(36.0).continuous_corners()
        // Opaque for now: over the desktop there is nothing of ours to blur, and Windows' Acrylic
        // (`system_material`) needs the `rune/windows-system-material` feature, which does not
        // build at the pinned rev. A translucent fill without it shows the desktop unblurred.
        .fill(p.card_solid)
        .system_material(SystemMaterial::Popover)
        .border(1.0, p.rim)
        // Small enough to fade out inside the window's 16 px margin instead of being cut off.
        .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, ui::INK.alpha(0.12)))
        .box_shadow(Shadow::core_animation(0.0, 4.0, 10.0, p.shadow))
        .hit()
        .transition(Transition::offset(0.0, 28.0))
        .role("dialog").label(match s.view {
            View::Several => t("popup.multiTitle"),
            _ => s.devices.get(s.active).map_or(String::new(), |d| d.name.clone()),
        })
        .child(body)
        .child(ui::icon_button("close", &ui::CLOSE, &t("popup.close"), &p)
            .absolute(CARD_W - 18.0 - 28.0, 18.0)
            .on_press(|s: &mut PopupState| {
                if s.view == View::Connecting {
                    cancel(s);
                }
                dismiss(s);
            }));
    col().key("popup-root").w_full().h_full().justify_end().items_center().pb(16.0).child(card)
}

fn animation(s: &PopupState, art: &str) -> El {
    let e = el().key(format!("animation-{art}")).size(ART_W, 150.0);
    match s.animations.iter().find(|(a, _)| *a == art) {
        Some((_, img)) => e.pixels_fit(img.pixels(), SurfaceFit::Fit),
        None => e,
    }
}

fn status(view: View, p: &Pal) -> El {
    let (dot, words) = match view {
        View::CaseOpen => (Some(ui::green()), t("popup.caseOpen")),
        View::Connected => (Some(ui::green()), t("popup.connected")),
        _ => (None, t("status.elsewhere")),
    };
    let mut line = row().key("status").gap(6.0).center_y();
    if let Some(c) = dot {
        line = line.child(el().size(7.0, 7.0).radius(3.5).fill(c));
    }
    line.child(label(&words, 13.0, 520.0, p.ink.alpha(0.6)))
}

/// The batteries as iOS lays them out: each ring under what it measures (the buds under the buds,
/// on the art's left half, the case under the case), its level under it. Marks only where the
/// rings could be mixed up: the buds apart, each with its letter, and the case with its glyph.
fn batteries(d: &Device, p: &Pal) -> El { battery_row(d, ART_W, p) }

/// `batteries` under art `width` wide: the home card lays its levels out the same way.
pub(crate) fn battery_row(d: &Device, width: f32, p: &Pal) -> El {
    if let Some(b) = d.headphone {
        return row().key("batteries").child(battery(&t("battery.max"), Mark::None, "popup.metaCase", b, p));
    }
    let together = matches!((d.left, d.right), (Some(l), Some(r)) if l.charging && r.charging);
    let buds: Vec<El> = match (d.left, d.right) {
        // Both buds charging in the case: one ring for the pair, at the lower level, as iOS has it.
        (Some(l), Some(r)) if together => {
            let pair = Bat { pct: l.pct.min(r.pct), charging: true };
            vec![battery(&d.name, Mark::None, "popup.metaCase", pair, p)]
        }
        _ => [("battery.left", "popup.metaLeft", d.left), ("battery.right", "popup.metaRight", d.right)]
            .into_iter()
            .filter_map(|(name, meta, b)| b.map(|b| battery(&t(name), Mark::Letter, meta, b, p)))
            .collect(),
    };
    let case_mark = if together { Mark::None } else { Mark::Glyph(&ui::CASE) };
    let case = d.case.map(|b| battery(&t("battery.case"), case_mark, "popup.metaCase", b, p));
    let half = |key: &str| row().key(key.to_string()).w(width / 2.0).gap(16.0).center();
    match case {
        Some(case) => row().key("batteries").w(width)
            .child(half("buds").children(buds))
            .child(half("case").child(case)),
        None => row().key("batteries").gap(16.0).children(buds),
    }
}

/// What marks a level: a short letter in a disc (from the language's "L 85%"), a glyph, or nothing.
enum Mark {
    None,
    Letter,
    Glyph(&'static rune::Icon),
}

/// A level template ("L {pct}%", "Sol %{pct}", "Custodia {pct}%") split into its mark and the rest.
fn split_meta(key: &str) -> (String, String) {
    let template = t(key);
    match template.split_once(' ') {
        Some((mark, rest)) if !mark.contains("{pct}") && rest.contains("{pct}") => (mark.to_string(), rest.to_string()),
        _ => (String::new(), template),
    }
}

fn battery(name: &str, mark: Mark, meta: &'static str, b: Bat, p: &Pal) -> El {
    let (word, rest) = split_meta(meta);
    let level = wair_core::locale::fill(&rest, &[("pct", &b.pct.to_string())]);
    let ink = p.ink.alpha(0.9);
    let mark = match mark {
        Mark::None => None,
        Mark::Glyph(glyph) => Some(icon(glyph, 17.0).color(ink)),
        // One letter sits in a disc; a longer word (some languages have no short one) stays text.
        Mark::Letter if word.chars().count() == 1 => Some(el().size(17.0, 17.0).radius(8.5).center().fill(ink)
            .child(label(&word, 10.5, 760.0, p.card_solid))),
        Mark::Letter => Some(label(&word, 13.0, 640.0, p.ink.alpha(0.6))),
    };
    col().key(format!("battery-{name}")).gap(8.0).items_center()
        .role("img").label(format!("{name} {}%{}", b.pct, if b.charging { ", charging" } else { "" }))
        .child(ui::battery_ring(b.pct, b.charging, p))
        .child(row().gap(5.0).center_y().children(mark).child(label(&level, 17.0, 480.0, ink)))
}

fn preview_note(p: &Pal) -> El {
    row().key("preview").h(24.0).px(10.0).radius(12.0).center().fill(ui::amber().alpha(0.16))
        .child(label(&t("popup.preview"), 11.5, 600.0, p.ink.alpha(0.7)))
}

fn open_main_link(p: &Pal) -> El {
    row().key("open-main").h(28.0).px(10.0).radius(14.0).center().hover(p.ink.alpha(0.05))
        .role("button").label(t("popup.openMain")).shortcut_hint("Ctrl+O")
        .on_press(open_main)
        .child(label(&t("popup.openMain"), 13.0, 600.0, ui::blue()))
}

/// The single-device views: case open, offer, connecting, connected.
fn device(s: &PopupState, p: &Pal) -> El {
    let Some(d) = s.devices.get(s.active) else { return el() };
    // The name on top in the close button's row, as iOS has it; a status line only where it tells
    // something (not "Case open" on a card the opening of the case brought up).
    let mut head = col().key("head").w_full().gap(3.0).px(30.0).items_center()
        .child(text(d.name.clone()).font(TextStyle::new(24.0, 760.0)).color(p.ink.alpha(0.96)).align(Align::Center).wrap());
    if s.view != View::CaseOpen {
        head = head.child(status(s.view, p));
    }
    let mut c = col().key("device").w_full().gap(12.0).items_center()
        .child(head)
        .child(animation(s, d.art));
    if s.preview {
        c = c.child(preview_note(p));
    }
    c = c.child(batteries(d, p));
    match s.view {
        View::Offer => {
            let index = s.active;
            c = c.child(col().key("actions").w_full().gap(8.0).pt(4.0)
                .child(ui::primary("connect", &t("popup.connect"), false)
                    .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, index, tx)))
                .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss)))
                .child(open_main_link(p));
        }
        View::Connecting => {
            c = c.child(col().key("actions").w_full().gap(8.0).pt(4.0)
                .child(ui::primary("connect", &t("popup.connecting"), true))
                .child(ui::subtle("cancel", &t("popup.cancel"), p).on_press(cancel)));
        }
        _ => {}
    }
    c
}

fn battery_meta(d: &Device) -> String {
    if let Some(b) = d.headphone {
        return format!("{}%", b.pct);
    }
    [("popup.metaLeft", d.left), ("popup.metaRight", d.right), ("popup.metaCase", d.case)].iter()
        .filter_map(|(k, b)| b.map(|b| tf(k, &[("pct", &b.pct.to_string())])))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn several(s: &PopupState, p: &Pal) -> El {
    let count = match s.devices.len() {
        2 => t("popup.multiSubTwo"),
        3 => t("popup.multiSubThree"),
        n => tf("popup.multiSubOther", &[("count", &n.to_string())]),
    };
    let picks = s.devices.iter().enumerate().map(|(i, d)| {
        let glyph = if d.art == "max" { &ui::HEADPHONES } else { &ui::PAIR };
        row().key(format!("pick-{i}")).w_full().h(62.0).px(12.0).gap(12.0).center_y()
            .radius(18.0).continuous_corners().fill(p.subtle).hover(p.ink.alpha(0.05))
            .role("button").label(format!("{}, {}", d.name, battery_meta(d)))
            .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, i, tx))
            .child(el().size(40.0, 40.0).radius(12.0).continuous_corners().center().fill(ui::blue().alpha(0.13))
                .child(icon(glyph, 22.0).color(ui::blue())))
            .child(col().grow(1.0).gap(2.0)
                .child(label(&d.name, 15.0, 620.0, p.ink.alpha(0.92)))
                .child(label(&battery_meta(d), 12.0, 500.0, p.ink.alpha(0.55))))
            .child(icon(&ui::CHEVRON, 16.0).color(p.ink.alpha(0.35)))
    });
    col().key("several").w_full().gap(12.0)
        .child(col().gap(4.0).px(4.0).pr(36.0)
            .child(label(&t("popup.multiTitle"), 19.0, 680.0, p.ink.alpha(0.94)))
            .child(label(&count, 13.0, 520.0, p.ink.alpha(0.6))))
        .child(col().key("picks").w_full().gap(6.0).children(picks))
        .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss))
        .child(row().w_full().center().child(open_main_link(p)))
}

fn failed(p: &Pal) -> El {
    col().key("failed").w_full().gap(12.0).items_center().pt(18.0)
        .child(el().size(60.0, 60.0).radius(30.0).center().fill(ui::amber().alpha(0.18))
            .child(icon(&ui::WARNING, 30.0).color(ui::amber())))
        .child(label(&t("popup.failedTitle"), 19.0, 680.0, p.ink.alpha(0.94)))
        .child(text(t("popup.failedBody"))
            .font(TextStyle::new(13.0, 500.0)).color(p.ink.alpha(0.6)).wrap().align(Align::Center).w(250.0))
        .child(col().key("actions").w_full().gap(8.0).pt(6.0)
            .child(ui::primary("retry", &t("popup.tryAgain"), false)
                .on_press(|s: &mut PopupState, tx: &mut Tx| connect(s, s.active, tx)))
            .child(ui::subtle("not-now", &t("popup.notNow"), p).on_press(dismiss)))
}

// ---- headless scenes (`--window "wair-pods popup" --scene NAME`) -------------------------------

pub type Scene = (&'static str, fn(&mut PopupState));

/// A demo's first state for a still picture (the README's): without the "simulated batteries" note.
fn still(s: &mut PopupState, demo: Demo) {
    apply(s, demo);
    s.preview = false;
}

pub const SCENES: &[Scene] = &[
    ("case-open", |s| still(s, Demo::CaseOpen)),
    ("nearby", |s| still(s, Demo::Nearby)),
    ("connecting", |s| { still(s, Demo::Nearby); s.view = View::Connecting; }),
    ("connected", |s| { still(s, Demo::Nearby); s.view = View::Connected; }),
    ("failed", |s| { still(s, Demo::Fails); s.view = View::Failed; }),
    ("several", |s| still(s, Demo::Several)),
    ("max", |s| still(s, Demo::NearbyMax)),
];
