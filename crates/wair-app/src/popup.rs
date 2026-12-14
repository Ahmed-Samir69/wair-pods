//! The nearby popup: a card at the bottom-right corner that never takes focus.
//!
//! Views, as in the current app: the case-open battery card, the offer to connect a nearby pair,
//! connecting, connected, failed, and a list when several pairs are nearby. The data here is
//! simulated; the tray's demo items start each flow.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{
    Align, Cx, El, Image, ImageCache, ImageLimits, OverlayHandle, Shadow, SurfaceFit, SystemMaterial,
    Transition, Tx, Waker, col, el, icon, row, text, TextStyle,
};

use crate::ui::{self, Pal, label};

pub const WINDOW: (f32, f32) = (384.0, 620.0);
const CARD_W: f32 = 352.0;
/// A finished connection or an open case stays on screen this long, as in the current app.
const SHOWN_FOR: Duration = Duration::from_secs(12);
const CONNECT_TAKES: Duration = Duration::from_millis(2200);
const BATTERY_TICK: Duration = Duration::from_millis(2500);

/// The overlay's handle, so the popup can hide itself and the tray can drive it.
pub static HANDLE: OnceLock<OverlayHandle<PopupState>> = OnceLock::new();
/// Opens the main window (set by `main`).
pub static OPEN_MAIN: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

const ANIMATIONS: [(Model, &[u8]); 3] = [
    (Model::Pro3, include_bytes!("../assets/airpods-pro-3.webp")),
    (Model::Four, include_bytes!("../assets/airpods-4-anc.webp")),
    (Model::Max, include_bytes!("../assets/airpods-max.webp")),
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Model {
    Pro3,
    Four,
    Max,
}

#[derive(Clone, Copy)]
pub struct Bat {
    pub pct: u8,
    pub charging: bool,
}

const fn bat(pct: u8, charging: bool) -> Option<Bat> { Some(Bat { pct, charging }) }

#[derive(Clone)]
pub struct Device {
    pub name: &'static str,
    pub model: Model,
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
    fail_next: bool,
    /// Bumped on every new presentation, so the card plays its entrance again.
    epoch: u32,
    connect_at: Option<Instant>,
    close_at: Option<Instant>,
    tick_at: Option<Instant>,
    _cache: Option<ImageCache>,
    animations: Vec<(Model, Image)>,
}

impl Default for PopupState {
    fn default() -> Self {
        let mut s = PopupState {
            view: View::CaseOpen,
            devices: Vec::new(),
            active: 0,
            preview: true,
            fail_next: false,
            epoch: 0,
            connect_at: None,
            close_at: None,
            tick_at: None,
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
    s.animations = ANIMATIONS.iter().map(|(m, bytes)| (*m, cache.load(*bytes))).collect();
    s._cache = Some(cache);
}

// ---- mock devices -----------------------------------------------------------------------------

fn pro3_in_case() -> Device {
    Device { name: "AirPods Pro 3", model: Model::Pro3, left: bat(85, true), right: bat(90, true), case: bat(65, false), headphone: None }
}
fn pro3() -> Device {
    Device { name: "AirPods Pro 3", model: Model::Pro3, left: bat(85, false), right: bat(90, false), case: bat(65, false), headphone: None }
}
fn four() -> Device {
    Device { name: "AirPods 4", model: Model::Four, left: bat(42, false), right: bat(38, false), case: bat(8, false), headphone: None }
}
fn max() -> Device {
    Device { name: "AirPods Max", model: Model::Max, left: None, right: None, case: None, headphone: bat(58, false) }
}

/// Puts the popup in a demo's first state, without timers (also used by the headless scenes).
fn apply(s: &mut PopupState, demo: Demo) {
    s.epoch += 1;
    s.active = 0;
    s.preview = true;
    s.fail_next = false;
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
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
    if let Some(next) = [s.connect_at, s.close_at, s.tick_at].into_iter().flatten().min() {
        tx.wake_after(next.saturating_duration_since(Instant::now()));
    }
}

fn connect(s: &mut PopupState, index: usize, tx: &mut Tx) {
    s.active = index;
    s.view = View::Connecting;
    s.connect_at = Some(Instant::now() + CONNECT_TAKES);
    schedule(s, tx);
}

fn cancel(s: &mut PopupState) {
    s.connect_at = None;
    s.view = View::Offer;
}

fn dismiss(s: &mut PopupState) {
    s.connect_at = None;
    s.close_at = None;
    s.tick_at = None;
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
    if s.close_at.is_some_and(|t| now >= t) {
        dismiss(s);
    }
    schedule(s, tx);
    changed
}

// ---- view -------------------------------------------------------------------------------------

pub fn view(s: &PopupState, cx: &mut Cx<PopupState>) -> El {
    let p = ui::pal(cx.system_dark());
    let body = match s.view {
        View::Several => several(s, &p),
        View::Failed => failed(&p),
        _ => device(s, &p),
    };
    let card = col().key(format!("card-{}", s.epoch)).w(CARD_W).padding(20.0).pt(18.0).gap(14.0).items_center()
        .radius(30.0).continuous_corners()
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
            View::Several => "Connect AirPods?".to_string(),
            _ => s.devices.get(s.active).map_or(String::new(), |d| d.name.to_string()),
        })
        .child(body)
        .child(ui::icon_button("close", &ui::CLOSE, "Close", &p)
            .absolute(CARD_W - 16.0 - 28.0, 14.0)
            .on_press(|s: &mut PopupState| {
                if s.view == View::Connecting {
                    cancel(s);
                }
                dismiss(s);
            }));
    col().key("popup-root").w_full().h_full().justify_end().items_center().pb(16.0).child(card)
}

fn animation(s: &PopupState, model: Model) -> El {
    let e = el().key(format!("animation-{model:?}")).size(300.0, 150.0);
    match s.animations.iter().find(|(m, _)| *m == model) {
        Some((_, img)) => e.pixels_fit(img.pixels(), SurfaceFit::Fit),
        None => e,
    }
}

fn status(view: View, p: &Pal) -> El {
    let (dot, words) = match view {
        View::CaseOpen => (Some(ui::green()), "Case open"),
        View::Connected => (Some(ui::green()), "Connected"),
        _ => (None, "Connected to another device"),
    };
    let mut line = row().key("status").gap(6.0).center_y();
    if let Some(c) = dot {
        line = line.child(el().size(7.0, 7.0).radius(3.5).fill(c));
    }
    line.child(label(words, 13.0, 520.0, p.ink.alpha(0.6)))
}

fn batteries(d: &Device, p: &Pal) -> El {
    let mut r = row().key("batteries").gap(22.0).py(2.0);
    if let Some(b) = d.headphone {
        return r.child(ui::battery("Battery", b.pct, b.charging, &ui::HEADPHONES, p));
    }
    for (name, b, glyph) in [("Left", d.left, &ui::BUD_LEFT), ("Right", d.right, &ui::BUD_RIGHT), ("Case", d.case, &ui::CASE)] {
        if let Some(b) = b {
            r = r.child(ui::battery(name, b.pct, b.charging, glyph, p));
        }
    }
    r
}

fn preview_note(p: &Pal) -> El {
    row().key("preview").h(24.0).px(10.0).radius(12.0).center().fill(ui::amber().alpha(0.16))
        .child(label("Preview · simulated batteries", 11.5, 600.0, p.ink.alpha(0.7)))
}

fn open_main_link(p: &Pal) -> El {
    row().key("open-main").h(28.0).px(10.0).radius(14.0).center().hover(p.ink.alpha(0.05))
        .role("button").label("Open wair-pods").shortcut_hint("Ctrl+O")
        .on_press(open_main)
        .child(label("Open wair-pods", 13.0, 600.0, ui::blue()))
}

/// The single-device views: case open, offer, connecting, connected.
fn device(s: &PopupState, p: &Pal) -> El {
    let Some(d) = s.devices.get(s.active) else { return el() };
    let mut c = col().key("device").w_full().gap(12.0).items_center()
        .child(animation(s, d.model))
        .child(col().gap(4.0).items_center()
            .child(label(d.name, 19.0, 680.0, p.ink.alpha(0.94)))
            .child(status(s.view, p)));
    if s.preview {
        c = c.child(preview_note(p));
    }
    c = c.child(batteries(d, p));
    match s.view {
        View::Offer => {
            let index = s.active;
            c = c.child(col().key("actions").w_full().gap(8.0).pt(4.0)
                .child(ui::primary("connect", "Connect", false)
                    .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, index, tx)))
                .child(ui::subtle("not-now", "Not now", p).on_press(dismiss)))
                .child(open_main_link(p));
        }
        View::Connecting => {
            c = c.child(col().key("actions").w_full().gap(8.0).pt(4.0)
                .child(ui::primary("connect", "Connecting…", true))
                .child(ui::subtle("cancel", "Cancel", p).on_press(cancel)));
        }
        _ => {}
    }
    c
}

fn battery_meta(d: &Device) -> String {
    if let Some(b) = d.headphone {
        return format!("{}%", b.pct);
    }
    [("L", d.left), ("R", d.right), ("Case", d.case)].iter()
        .filter_map(|(k, b)| b.map(|b| format!("{k} {}%", b.pct)))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn several(s: &PopupState, p: &Pal) -> El {
    let count = match s.devices.len() {
        2 => "Two of your AirPods are nearby.".to_string(),
        3 => "Three of your AirPods are nearby.".to_string(),
        n => format!("{n} of your AirPods are nearby."),
    };
    let picks = s.devices.iter().enumerate().map(|(i, d)| {
        let glyph = if d.model == Model::Max { &ui::HEADPHONES } else { &ui::PAIR };
        row().key(format!("pick-{i}")).w_full().h(62.0).px(12.0).gap(12.0).center_y()
            .radius(18.0).continuous_corners().fill(p.subtle).hover(p.ink.alpha(0.05))
            .role("button").label(format!("{}, {}", d.name, battery_meta(d)))
            .on_press(move |s: &mut PopupState, tx: &mut Tx| connect(s, i, tx))
            .child(el().size(40.0, 40.0).radius(12.0).continuous_corners().center().fill(ui::blue().alpha(0.13))
                .child(icon(glyph, 22.0).color(ui::blue())))
            .child(col().grow(1.0).gap(2.0)
                .child(label(d.name, 15.0, 620.0, p.ink.alpha(0.92)))
                .child(label(&battery_meta(d), 12.0, 500.0, p.ink.alpha(0.55))))
            .child(icon(&ui::CHEVRON, 16.0).color(p.ink.alpha(0.35)))
    });
    col().key("several").w_full().gap(12.0)
        .child(col().gap(4.0).px(4.0).pr(36.0)
            .child(label("Connect AirPods?", 19.0, 680.0, p.ink.alpha(0.94)))
            .child(label(&count, 13.0, 520.0, p.ink.alpha(0.6))))
        .child(col().key("picks").w_full().gap(6.0).children(picks))
        .child(ui::subtle("not-now", "Not now", p).on_press(dismiss))
        .child(row().w_full().center().child(open_main_link(p)))
}

fn failed(p: &Pal) -> El {
    col().key("failed").w_full().gap(12.0).items_center().pt(18.0)
        .child(el().size(60.0, 60.0).radius(30.0).center().fill(ui::amber().alpha(0.18))
            .child(icon(&ui::WARNING, 30.0).color(ui::amber())))
        .child(label("Couldn't connect", 19.0, 680.0, p.ink.alpha(0.94)))
        .child(text("Make sure your AirPods are close to your PC and try again.")
            .font(TextStyle::new(13.0, 500.0)).color(p.ink.alpha(0.6)).wrap().align(Align::Center).w(250.0))
        .child(col().key("actions").w_full().gap(8.0).pt(6.0)
            .child(ui::primary("retry", "Try again", false)
                .on_press(|s: &mut PopupState, tx: &mut Tx| connect(s, s.active, tx)))
            .child(ui::subtle("not-now", "Not now", p).on_press(dismiss)))
}

// ---- headless scenes (`--window "wair-pods popup" --scene NAME`) -------------------------------

pub const SCENES: &[(&str, fn(&mut PopupState))] = &[
    ("case-open", |s| apply(s, Demo::CaseOpen)),
    ("nearby", |s| apply(s, Demo::Nearby)),
    ("connecting", |s| { apply(s, Demo::Nearby); s.view = View::Connecting; }),
    ("connected", |s| { apply(s, Demo::Nearby); s.view = View::Connected; }),
    ("failed", |s| { apply(s, Demo::Fails); s.view = View::Failed; }),
    ("several", |s| apply(s, Demo::Several)),
    ("max", |s| apply(s, Demo::NearbyMax)),
];
