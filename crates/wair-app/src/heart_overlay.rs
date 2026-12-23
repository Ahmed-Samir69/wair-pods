//! The heart-rate overlay (upstream PR #49, `HeartOverlay.cs`): the pulse of AirPods Pro 3 in a
//! corner of the screen or wherever it was dragged, above games and other apps. It never takes keys
//! or focus, and takes clicks only while it is being moved.
//!
//! Ported: on/off, heart and number or number only, fixed or zone colour, unit, the beating heart,
//! the backdrop, opacity, size, hiding without a reading, starting heart rate on attach, and the
//! unlocked mode (drag, a saved position). Not ported: the live graph (shown as heart and number),
//! and resizing with the wheel (the settings have a slider).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rune::{Align, Color, Cursor, Cx, Display, DisplayTarget, Drag, El, OverlayHandle, OverlayInput, OverlayPlacement, Phase, ScreenEdge, Tx, col, el, icon, row};
use wair_core::settings::{Capabilities, HeartOverlay};

use crate::backend::{self, Conn, Snapshot};
use crate::i18n::t;
use crate::ui::{self, label};

/// The overlay window at 100 %, with room for three digits and the longest unit.
pub const WINDOW: (f32, f32) = (230.0, 72.0);
/// From the corner's edges, in points.
pub const MARGIN: f32 = 16.0;
/// The beating heart's frame pace.
const FRAME: Duration = Duration::from_millis(33);
const FADE: Duration = Duration::from_millis(160);

pub static HANDLE: OnceLock<OverlayHandle<HeartState>> = OnceLock::new();

pub struct HeartState {
    cfg: HeartOverlay,
    bpm: Option<u8>,
    shown: bool,
    start: Instant,
    /// Where the readout sits in its window, 0 (left, top) to 1 (right, bottom): as the window sits
    /// on its screen, so the readout reaches every edge although the window is wider.
    lean: (f32, f32),
    /// The size slider's value while it is dragged.
    sizing: Option<i32>,
    /// Where the readout is being dragged; saved when let go.
    dragged: Option<(i32, i32)>,
    /// What the window was last asked for.
    placed: Option<Spot>,
    /// The screens weren't known yet: `poll` places it again.
    unplaced: bool,
}

/// Where the window goes: the screen, the place on it, the size in points, and the readout's lean.
#[derive(Clone, Debug, PartialEq)]
struct Spot {
    display: DisplayTarget,
    placement: OverlayPlacement,
    size: (f32, f32),
    lean: (f32, f32),
}

impl Default for HeartState {
    fn default() -> Self {
        Self {
            cfg: HeartOverlay::default(),
            bpm: None,
            shown: false,
            start: Instant::now(),
            lean: (1.0, 0.0),
            sizing: None,
            dragged: None,
            placed: None,
            unplaced: false,
        }
    }
}

/// The window's size in points at `scale` percent.
fn window_size(scale: i32) -> (f32, f32) {
    let k = scale as f32 / 100.0;
    (WINDOW.0 * k, WINDOW.1 * k)
}

/// A screen's origin and size, in physical pixels.
fn bounds(d: &Display) -> [f32; 4] { [d.position.0 as f32, d.position.1 as f32, d.size.0 as f32, d.size.1 as f32] }

/// The screen under `p`, else the nearest one (its own may be unplugged).
fn screen_at(displays: &[Display], p: (i32, i32)) -> Option<&Display> {
    let off = |v: i32, start: i32, len: u32| {
        let (v, start) = (i64::from(v), i64::from(start));
        (start - v).max(v - (start + i64::from(len) - 1)).max(0)
    };
    displays.iter().min_by_key(|d| off(p.0, d.position.0, d.size.0).pow(2) + off(p.1, d.position.1, d.size.1).pow(2))
}

/// The window of `size` points on `d`, leaning by `lean`, and its origin in physical pixels.
fn spot_on(d: &Display, lean: (f32, f32), size: (f32, f32)) -> (Spot, (i32, i32)) {
    let k = d.scale as f32;
    let [x, y, w, h] = bounds(d);
    let at = (lean.0 * (w / k - size.0).max(0.0), lean.1 * (h / k - size.1).max(0.0));
    let spot = Spot {
        display: d.id.clone().map_or(DisplayTarget::Primary, DisplayTarget::Id),
        placement: OverlayPlacement::Rect { x: at.0, y: at.1, width: size.0, height: size.1 },
        size,
        lean,
    };
    (spot, ((x + at.0 * k).round() as i32, (y + at.1 * k).round() as i32))
}

/// How far along its free room something `len` long sits at `at`, 0 to 1.
fn share(at: f32, room: f32, len: f32) -> f32 { if room > len { (at / (room - len)).clamp(0.0, 1.0) } else { 0.0 } }

/// Where the settings put the window. A saved place always ends up whole on a screen. `None` while
/// a saved place has no screens to go on yet.
fn spot(cfg: &HeartOverlay, displays: &[Display]) -> Option<Spot> {
    let size = window_size(cfg.scale);
    if let (Some(x), Some(y)) = (cfg.x, cfg.y) {
        let d = screen_at(displays, (x, y))?;
        let k = d.scale as f32;
        let [dx, dy, w, h] = bounds(d);
        let lean = (share(x as f32 - dx, w, size.0 * k), share(y as f32 - dy, h, size.1 * k));
        return Some(spot_on(d, lean, size).0);
    }
    let left = cfg.corner.ends_with("Left");
    let bottom = cfg.corner.starts_with("bottom");
    let placement = OverlayPlacement::Edge {
        edge: if bottom { ScreenEdge::Bottom } else { ScreenEdge::Top },
        margin: MARGIN,
        align: if left { Align::Start } else { Align::End },
        inset: MARGIN,
    };
    let lean = (if left { 0.0 } else { 1.0 }, if bottom { 1.0 } else { 0.0 });
    Some(Spot { display: DisplayTarget::Primary, placement, size, lean })
}

/// Where a drag puts the window: the readout (`pill` points big) keeps the point it was grabbed at
/// (`grab`, in its own points) under the pointer, on the pointer's screen. Its origin too, to save.
fn drag_spot(displays: &[Display], pointer: (i32, i32), grab: [f32; 2], pill: (f32, f32), size: (f32, f32)) -> Option<(Spot, (i32, i32))> {
    let d = screen_at(displays, pointer)?;
    let k = d.scale as f32;
    let [x, y, w, h] = bounds(d);
    let at = ((pointer.0 as f32 - x) / k - grab[0], (pointer.1 as f32 - y) / k - grab[1]);
    let lean = (share(at.0, w / k, pill.0), share(at.1, h / k, pill.1));
    Some(spot_on(d, lean, size))
}

/// Moves and sizes the window when that changed; whether the readout moved in it.
fn go(s: &mut HeartState, spot: Spot) -> bool {
    let moved = s.lean != spot.lean;
    s.lean = spot.lean;
    if let Some(h) = HANDLE.get().filter(|_| s.placed.as_ref() != Some(&spot)) {
        h.set_display(spot.display.clone());
        h.set_placement(Some(spot.placement));
        h.resize(spot.size);
        s.placed = Some(spot);
    }
    moved
}

/// Puts the window where the settings say, unless it is being dragged.
fn place(s: &mut HeartState) -> bool {
    if s.dragged.is_some() {
        return false;
    }
    let displays = if s.cfg.x.is_some() && s.cfg.y.is_some() { rune::displays() } else { Vec::new() };
    let found = spot(&s.cfg, &displays);
    s.unplaced = found.is_none();
    found.is_some_and(|spot| go(s, spot))
}

/// The size slider's value while it is dragged, `None` once let go.
pub fn sizing(scale: Option<i32>) {
    if let Some(h) = HANDLE.get() {
        h.update(move |s, _| {
            s.sizing = scale;
            if let Some(scale) = scale {
                s.cfg.scale = scale;
                place(s);
            }
        });
    }
}

/// Dragging the readout while it is unlocked.
fn drag(s: &mut HeartState, d: &mut Drag, _: &mut Tx) {
    match d.phase {
        Phase::Down => d.set_data_xy([d.x, d.y]),
        Phase::Move => {
            // Asked from Windows: the event's own point is relative to the window this moves.
            let Some(pointer) = wair_win::pointer::position() else { return };
            if let Some((spot, origin)) = drag_spot(&rune::displays(), pointer, d.data_xy(), (d.w, d.h), window_size(s.cfg.scale)) {
                go(s, spot);
                s.dragged = Some(origin);
            }
        }
        Phase::Up => {
            let Some((x, y)) = s.dragged.take() else { return };
            if d.cancelled() {
                place(s);
                return;
            }
            (s.cfg.x, s.cfg.y) = (Some(x), Some(y));
            if let Some(core) = backend::get() {
                core.set_heart_overlay(|h| (h.x, h.y) = (Some(x), Some(y)));
            }
        }
    }
}

/// Follows each snapshot (`Core::subscribe`): shows, updates or hides the readout.
pub fn follow(snap: &Snapshot) {
    let Some(h) = HANDLE.get() else { return };
    let mut cfg = snap.prefs.heart_overlay.clone();
    let attached = snap.attached.filter(|&a| snap.pair(a).is_some_and(|p| p.conn == Conn::Connected));
    let live = snap.live.as_ref().filter(|l| attached.is_some() && l.caps.has(Capabilities::HEART_RATE));
    let bpm = live.and_then(|l| l.heart_rate);
    // While it is being moved it shows without a reading too, so there is something to drag.
    let want = cfg.enabled && (!cfg.locked || live.is_some() && (bpm.is_some() || !cfg.hide_when_no_reading));
    h.update_if(move |s, tx| {
        if let Some(scale) = s.sizing {
            cfg.scale = scale;
        }
        let mut changed = s.cfg != cfg || s.bpm != bpm || s.shown != want;
        if s.cfg.locked != cfg.locked
            && let Some(h) = HANDLE.get()
        {
            // Unlocked, only the readout takes clicks; locked, nothing does.
            h.set_input(if cfg.locked { OverlayInput::None } else { OverlayInput::Regions });
        }
        if want && !s.shown {
            h_fade(true);
        } else if !want && s.shown {
            h_fade(false);
        }
        s.cfg = cfg;
        s.bpm = bpm;
        s.shown = want;
        if want {
            changed |= place(s);
        }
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

/// Keeps the heart beating while shown, and places the window once the screens are known.
pub fn poll(s: &mut HeartState, _: f64, tx: &mut Tx) -> bool {
    let moved = s.shown && s.unplaced && place(s);
    let beating = s.shown && s.cfg.pulse && s.bpm.is_some() && s.cfg.style != "bpm";
    if beating || s.shown && s.unplaced {
        tx.wake_after(FRAME);
    }
    beating || moved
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
    let k = cfg.scale as f32 / 100.0;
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
    if cfg.background || !cfg.locked {
        pill = pill.fill(Color::BLACK.alpha(0.55));
    }
    if !cfg.locked {
        pill = pill.border(2.0, ui::blue()).cursor(Cursor::Move).hit().on_drag(drag);
    }
    let a11y = s.bpm.map_or_else(|| t("hr.waiting"), |b| crate::i18n::tf("hr.a11y", &[("bpm", &b.to_string())]));
    // Free room on each side of the readout, by its lean.
    let room = |share: f32| el().flex_basis(0.0).grow(share);
    let (x, y) = s.lean;
    let line = row().w_full().child(room(x)).child(pill).child(room(1.0 - x));
    col().key("heart-root").w_full().h_full().opacity(cfg.opacity as f32 / 100.0)
        .role("status").label(a11y)
        .child(room(y)).child(line).child(room(1.0 - y))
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
    ("large", |s| scene(s, Some(96), |c| c.background = false)),
    ("moving", |s| scene(s, Some(72), |c| c.locked = false)),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u64, position: (i32, i32), size: (u32, u32), scale: f64) -> Display {
        Display { id: Some(rune::DisplayId::from_raw(id)), name: None, position, size, scale, primary: id == 1 }
    }

    /// The primary at 150 %, and one at 100 % to its left.
    fn screens() -> Vec<Display> { vec![screen(1, (0, 0), (2560, 1600), 1.5), screen(2, (-1920, 0), (1920, 1080), 1.0)] }

    fn at(x: i32, y: i32, scale: i32) -> HeartOverlay { HeartOverlay { x: Some(x), y: Some(y), scale, ..HeartOverlay::default() } }

    fn rect(s: &Spot) -> [f32; 4] {
        match s.placement {
            OverlayPlacement::Rect { x, y, width, height } => [x, y, width, height],
            other => panic!("{other:?}"),
        }
    }

    fn on(id: u64) -> DisplayTarget { DisplayTarget::Id(rune::DisplayId::from_raw(id)) }

    #[test]
    fn corners_sit_on_the_primary_screen() {
        let of = |corner: &str| spot(&HeartOverlay { corner: corner.into(), ..HeartOverlay::default() }, &[]).unwrap();
        let s = of("topRight");
        assert_eq!((s.display, s.size, s.lean), (DisplayTarget::Primary, WINDOW, (1.0, 0.0)));
        assert_eq!(s.placement, OverlayPlacement::Edge { edge: ScreenEdge::Top, margin: MARGIN, align: Align::End, inset: MARGIN });
        let s = of("bottomLeft");
        assert_eq!(s.lean, (0.0, 1.0));
        assert_eq!(s.placement, OverlayPlacement::Edge { edge: ScreenEdge::Bottom, margin: MARGIN, align: Align::Start, inset: MARGIN });
    }

    #[test]
    fn a_saved_place_is_in_its_screens_points() {
        let s = spot(&at(300, 150, 100), &screens()).unwrap();
        assert_eq!(s.display, on(1));
        let [x, y, w, h] = rect(&s);
        assert!((x - 200.0).abs() < 0.01 && (y - 100.0).abs() < 0.01, "{x} {y}");
        assert_eq!((w, h), WINDOW);
        let s = spot(&at(-1820, 50, 100), &screens()).unwrap();
        assert_eq!(s.display, on(2));
        assert!((rect(&s)[0] - 100.0).abs() < 0.01);
    }

    #[test]
    fn it_stays_whole_on_a_screen() {
        // Grown at the right edge, and saved on a screen that is gone.
        let s = spot(&at(2500, 1590, 300), &screens()).unwrap();
        let [x, y, w, h] = rect(&s);
        assert!((x + w - 2560.0 / 1.5).abs() < 0.01 && (y + h - 1600.0 / 1.5).abs() < 0.01);
        assert_eq!(s.lean, (1.0, 1.0));
        let s = spot(&at(-1820, 50, 100), &screens()[..1]).unwrap();
        assert_eq!((s.display.clone(), rect(&s)[0], s.lean.0), (on(1), 0.0, 0.0));
        assert!(spot(&at(10, 10, 100), &[]).is_none(), "waits for the screens");
    }

    #[test]
    fn a_drag_keeps_the_grabbed_point_under_the_pointer() {
        let (grab, pill, size) = ([20.0, 10.0], (150.0, 60.0), window_size(100));
        for pointer in [(400, 300), (1280, 800), (2300, 1400), (-1000, 500)] {
            let (s, origin) = drag_spot(&screens(), pointer, grab, pill, size).unwrap();
            let d = screens().into_iter().find(|d| on(d.id.as_ref().unwrap().raw().unwrap()) == s.display).unwrap();
            let (k, r) = (d.scale as f32, rect(&s));
            let pill_x = d.position.0 as f32 + (r[0] + s.lean.0 * (size.0 - pill.0) + grab[0]) * k;
            let pill_y = d.position.1 as f32 + (r[1] + s.lean.1 * (size.1 - pill.1) + grab[1]) * k;
            assert!((pill_x - pointer.0 as f32).abs() < 0.1 && (pill_y - pointer.1 as f32).abs() < 0.1, "{pointer:?}: {pill_x} {pill_y}");
            // What is saved comes back to the same place.
            let again = spot(&at(origin.0, origin.1, 100), &screens()).unwrap();
            assert_eq!(again.display, s.display);
            assert!((rect(&again)[0] - r[0]).abs() < 1.0 && (rect(&again)[1] - r[1]).abs() < 1.0);
        }
    }

    #[test]
    fn a_drag_past_the_edge_stops_at_it() {
        let (s, origin) = drag_spot(&screens()[1..], (-5000, -40), [5.0, 5.0], (150.0, 60.0), WINDOW).unwrap();
        assert_eq!((s.lean, origin), ((0.0, 0.0), (-1920, 0)));
        // Grabbed near its left end, the readout would hang over the right edge.
        let (s, _) = drag_spot(&screens(), (2400, 800), [20.0, 10.0], (150.0, 60.0), WINDOW).unwrap();
        assert_eq!(s.lean.0, 1.0);
    }
}
