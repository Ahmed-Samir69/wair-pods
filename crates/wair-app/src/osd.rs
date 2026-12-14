//! The hotkey notification (`osd.tsx`): a card at the bottom centre of the screen with one line
//! per setting a hotkey changed. It never takes focus or clicks. It stays while a line is pending
//! (its spinner shows only if that takes a moment), then fades out.

use std::f32::consts::PI;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{Color, Cx, El, Icon, LoopSpec, OverlayHandle, Shadow, Shape, Transition, Tx, col, el, icon, row};

use crate::ui::{self, Pal, label};

/// The overlay window; the card sits at its bottom centre.
pub const WINDOW: (f32, f32) = (420.0, 260.0);
const HOLD: Duration = Duration::from_millis(1800);
const HOLD_FAIL: Duration = Duration::from_millis(3200);
/// A pending line that never resolves still lets the card go.
const PENDING_MAX: Duration = Duration::from_secs(15);
const LEAVE: Duration = Duration::from_millis(160);
/// The spinner waits this long, so a quick result never flashes it.
const SPIN_AFTER: Duration = Duration::from_millis(250);

pub static HANDLE: OnceLock<OverlayHandle<OsdState>> = OnceLock::new();

/// How a line's badge looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// A mode was picked.
    Mode,
    On,
    Off,
    Pending,
    Fail,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub icon: &'static Icon,
    pub title: String,
    pub detail: String,
    pub tone: Tone,
}

impl Item {
    pub fn new(icon: &'static Icon, title: impl Into<String>, detail: impl Into<String>, tone: Tone) -> Self {
        Self { icon, title: title.into(), detail: detail.into(), tone }
    }

    pub fn pending(mut self) -> Self {
        self.tone = Tone::Pending;
        self
    }
}

#[derive(Default)]
pub struct OsdState {
    items: Vec<Item>,
    /// A new number each time the card enters, so it plays its entry again.
    epoch: u64,
    shown: bool,
    since: Option<Instant>,
    leave_at: Option<Instant>,
}

/// Shows these lines, replacing the card's; a hidden card enters.
pub fn show(items: Vec<Item>) {
    let Some(h) = HANDLE.get() else { return };
    h.update(move |s, tx| {
        let now = Instant::now();
        let hold = if items.iter().any(|i| i.tone == Tone::Pending) {
            PENDING_MAX
        } else if items.iter().any(|i| i.tone == Tone::Fail) {
            HOLD_FAIL
        } else {
            HOLD
        };
        // The spinner's delay counts from when a line first went pending.
        if !s.items.iter().any(|i| i.tone == Tone::Pending) {
            s.since = Some(now);
        }
        s.items = items;
        s.leave_at = Some(now + hold);
        if !s.shown {
            s.shown = true;
            s.epoch += 1;
            if let Some(h) = HANDLE.get() {
                h.fade_in(Duration::from_millis(120));
            }
        }
        tx.animated();
        tx.wake_after(SPIN_AFTER.min(hold));
    });
}

pub fn poll(s: &mut OsdState, _: f64, tx: &mut Tx) -> bool {
    let now = Instant::now();
    if let Some(at) = s.leave_at {
        if now >= at {
            s.leave_at = None;
            s.shown = false;
            if let Some(h) = HANDLE.get() {
                h.fade_out(LEAVE);
            }
        } else {
            tx.wake_after(at - now);
        }
    }
    // Redraws once the spinner's delay is over.
    true
}

fn badge(item: &Item, spin: bool, p: &Pal) -> El {
    let blue = ui::blue();
    let (fill, ink) = match item.tone {
        Tone::On => (blue, Color::WHITE),
        Tone::Mode | Tone::Pending => (blue.alpha(0.16), blue),
        Tone::Fail => (ui::amber().alpha(0.2), ui::amber()),
        Tone::Off => (p.subtle, p.ink.alpha(0.6)),
    };
    let mut b = el().size(36.0, 36.0).radius(18.0).center().fill(fill).child(icon(item.icon, 18.0).color(ink));
    if item.tone == Tone::Pending && spin {
        b = b.child(el().absolute(-4.0, -4.0).size(44.0, 44.0)
            .shape(Shape::new().stroke(ui::arc(22.0, 21.0, 0.0, PI * 1.4), 1.6, blue))
            .looping(LoopSpec::rotation(0.9)));
    }
    b
}

pub fn view(s: &OsdState, cx: &mut Cx<OsdState>) -> El {
    let p = ui::pal(ui::dark(cx.system_dark()));
    let spin = s.since.is_some_and(|t| t.elapsed() >= SPIN_AFTER);
    let lines = s.items.iter().enumerate().map(|(i, item)| {
        row().key(format!("line-{i}")).gap(12.0).center_y()
            .child(badge(item, spin, &p))
            .child(col().gap(0.0)
                .child(label(&item.title, 14.0, 600.0, p.ink.alpha(0.92)))
                .child(label(&item.detail, 12.0, 500.0, p.ink.alpha(0.6)).wrap().max_w(290.0)))
    });
    let card = col().key(format!("osd-{}", s.epoch)).min_w(220.0).max_w(360.0).padding(12.0).pr(20.0).gap(12.0)
        .radius(18.0).continuous_corners()
        .fill(p.card_solid)
        .border(1.0, p.rim)
        .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, ui::INK.alpha(0.12)))
        .box_shadow(Shadow::core_animation(0.0, 4.0, 10.0, p.shadow))
        .transition(Transition::offset(0.0, 6.0))
        .role("status")
        .children(lines);
    col().key("osd-root").w_full().h_full().justify_end().items_center().pb(24.0).child(card)
}

// ---- headless scenes ----------------------------------------------------------------------------

type Scene = (&'static str, fn(&mut OsdState));

fn scene(s: &mut OsdState, items: Vec<Item>) {
    s.items = items;
    s.shown = true;
    s.since = Some(Instant::now() - SPIN_AFTER);
}

/// `--window "wair-pods osd" --scene <name>`.
pub const SCENES: &[Scene] = &[
    ("mode", |s| scene(s, vec![Item::new(&ui::NC_ADAPTIVE, "Adaptive", "Noise control", Tone::Mode)])),
    ("pending", |s| scene(s, vec![Item::new(&ui::NC_ANC, "Noise Cancellation", "Noise control", Tone::Pending)])),
    ("two", |s| scene(s, vec![
        Item::new(&ui::NC_TRANSPARENCY, "Transparency", "Noise control", Tone::Mode),
        Item::new(&ui::CONVERSATION, "Conversation awareness", "On", Tone::On),
    ])),
    ("off", |s| scene(s, vec![Item::new(&ui::HANDS_FREE, "Hands-Free mode", "Off", Tone::Off)])),
    ("fail", |s| scene(s, vec![Item::new(&ui::WARN16, "Noise Cancellation", "Noise Cancellation needs both AirPods in, or turn on \"Noise cancellation with one AirPod\".", Tone::Fail)])),
];
