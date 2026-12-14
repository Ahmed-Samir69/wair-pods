//! The heart-rate overlay (upstream PR #49, `HeartOverlay.cs`): the pulse of AirPods Pro 3 in the
//! top right corner, above games and other apps. It never takes clicks, keys or focus.
//!
//! Ported: on/off, heart and number or number only, fixed or zone colour, unit, the beating heart,
//! the backdrop, opacity, size (up to 200 %, the window's room), hiding without a reading, and
//! starting heart rate on attach. Not ported: the live graph (shown as heart and number), and the
//! unlocked mode (drag, wheel-resize, a saved position).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{Color, Cx, El, OverlayHandle, Tx, col, icon, row};
use wair_core::settings::{Capabilities, HeartOverlay};

use crate::backend::{self, Conn, Snapshot};
use crate::i18n::t;
use crate::ui::{self, label};

/// The overlay window; the readout sits in its top right corner.
pub const WINDOW: (f32, f32) = (380.0, 160.0);
/// The most the window has room for.
const MAX_SCALE: f32 = 2.0;
/// The beating heart's frame pace.
const FRAME: Duration = Duration::from_millis(33);
const FADE: Duration = Duration::from_millis(160);

pub static HANDLE: OnceLock<OverlayHandle<HeartState>> = OnceLock::new();

pub struct HeartState {
    cfg: HeartOverlay,
    bpm: Option<u8>,
    shown: bool,
    start: Instant,
}

impl Default for HeartState {
    fn default() -> Self { Self { cfg: HeartOverlay::default(), bpm: None, shown: false, start: Instant::now() } }
}

fn config() -> Option<HeartOverlay> { backend::get().and_then(|c| c.profile().lock().settings.heart_overlay.clone()) }

/// Follows each snapshot (`Core::subscribe`): shows, updates or hides the readout.
pub fn follow(snap: &Snapshot) {
    let Some(h) = HANDLE.get() else { return };
    let cfg = config().unwrap_or_default();
    let attached = snap.attached.filter(|&a| snap.pair(a).is_some_and(|p| p.conn == Conn::Connected));
    let live = snap.live.as_ref().filter(|l| attached.is_some() && l.caps.has(Capabilities::HEART_RATE));
    let bpm = live.and_then(|l| l.heart_rate);
    let want = cfg.enabled && live.is_some() && (bpm.is_some() || !cfg.hide_when_no_reading);
    h.update_if(move |s, tx| {
        let changed = s.cfg != cfg || s.bpm != bpm || s.shown != want;
        if want && !s.shown {
            h_fade(true);
        } else if !want && s.shown {
            h_fade(false);
        }
        s.cfg = cfg;
        s.bpm = bpm;
        s.shown = want;
        if want {
            tx.wake_after(FRAME);
        }
        changed
    });
}

fn h_fade(show: bool) {
    if let Some(h) = HANDLE.get() {
        if show { h.fade_in(FADE) } else { h.fade_out(FADE) }
    }
}

/// Keeps the heart beating while shown.
pub fn poll(s: &mut HeartState, _: f64, tx: &mut Tx) -> bool {
    let beating = s.shown && s.cfg.pulse && s.bpm.is_some() && s.cfg.style != "bpm";
    if beating {
        tx.wake_after(FRAME);
    }
    beating
}

/// The colour of a reading: fixed, or by zone (rest, moderate, vigorous, peak).
fn color_of(cfg: &HeartOverlay, bpm: Option<u8>) -> Color {
    let rgb = if cfg.color_mode == "zones" {
        match bpm {
            Some(0..=59) => 0x64D2FF,
            Some(60..=99) => 0x30D158,
            Some(100..=139) => 0xFF9F0A,
            Some(_) => 0xFF453A,
            None => 0x8E8E93,
        }
    } else {
        cfg.rgb().unwrap_or(0xFF3B5C)
    };
    Color::srgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// 0 to 1: a quick swell at each beat, then rest.
fn beat(s: &HeartState) -> f32 {
    let Some(bpm) = s.bpm.filter(|_| s.cfg.pulse) else { return 0.0 };
    let phase = (s.start.elapsed().as_secs_f32() * f32::from(bpm) / 60.0).fract();
    (-phase * 7.0).exp()
}

pub fn view(s: &HeartState, _: &mut Cx<HeartState>) -> El {
    let cfg = &s.cfg;
    let k = (cfg.scale as f32 / 100.0).min(MAX_SCALE);
    let tint = color_of(cfg, s.bpm);
    let number = s.bpm.map_or_else(|| "--".to_string(), |b| b.to_string());
    let with_heart = cfg.style != "bpm";
    let mut readout = row().gap(8.0 * k).items_end();
    if with_heart {
        let size = 26.0 * k * (1.0 + 0.14 * beat(s));
        readout = readout.child(col().size(30.0 * k, 34.0 * k).center().child(icon(&ui::HEART, size).color(tint)));
    }
    let ink = if with_heart { Color::WHITE } else { tint };
    readout = readout.child(label(&number, 32.0 * k, 700.0, ink));
    if cfg.show_unit {
        readout = readout.child(label(&t("hr.unit"), 13.0 * k, 600.0, Color::WHITE.alpha(0.7)).pb(5.0 * k));
    }
    let mut pill = row().key("heart-pill").padding(10.0 * k).px(14.0 * k).radius(16.0 * k).continuous_corners().child(readout);
    if cfg.background {
        pill = pill.fill(Color::BLACK.alpha(0.55));
    }
    let a11y = s.bpm.map_or_else(|| t("hr.waiting"), |b| crate::i18n::tf("hr.a11y", &[("bpm", &b.to_string())]));
    col().key("heart-root").w_full().h_full().items_end().opacity(cfg.opacity as f32 / 100.0)
        .role("status").label(a11y)
        .child(pill)
}

// ---- headless scenes ----------------------------------------------------------------------------

type Scene = (&'static str, fn(&mut HeartState));

fn scene(s: &mut HeartState, bpm: Option<u8>, f: impl FnOnce(&mut HeartOverlay)) {
    s.bpm = bpm;
    s.shown = true;
    s.cfg = HeartOverlay { enabled: true, ..HeartOverlay::default() };
    f(&mut s.cfg);
}

/// `--window "wair-pods heart" --scene <name>`.
pub const SCENES: &[Scene] = &[
    ("heart", |s| scene(s, Some(72), |_| {})),
    ("bpm", |s| scene(s, Some(128), |c| {
        c.style = "bpm".into();
        c.color_mode = "zones".into();
    })),
    ("waiting", |s| scene(s, None, |_| {})),
    ("large", |s| scene(s, Some(96), |c| {
        c.scale = 200;
        c.background = false;
    })),
];
