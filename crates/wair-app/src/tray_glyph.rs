//! The tray icon with the battery (after `TrayIconRenderer.cs`): a track ring, the battery arc
//! from 12 o'clock clockwise with round caps (green while charging), and wair-pods' mark inside,
//! so the icon reads as this app among the others. Each rendition (16, 20, 24, 32 px) has its own
//! ring; the largest that fits the size is used, scaled so the ring's outer edge touches the
//! icon's edges (Windows adds the tray padding). While the mic is live an orange dot sits at the
//! top right, cut out of everything with a gap.
//!
//! Opt-in (issue #15): the percentage instead of the mark, from 20 px up (16 px is too small for
//! two digits), in the colour of the arc. 100 keeps the mark: a full ring says it.

use std::f32::consts::PI;
use std::sync::OnceLock;

use rune::TrayIcon;
use tiny_skia::{BlendMode, Color, FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use crate::backend::{Conn, Snapshot};
use crate::i18n::{t, tf};
use crate::popup;
use wair_core::device::{Battery, BatteryStatus};

/// Everything the icon depends on; it is drawn again only when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyph {
    /// For a light taskbar.
    pub light: bool,
    pub connected: bool,
    /// 0 to 100; `None` draws the track only.
    pub level: Option<u8>,
    pub charging: bool,
    /// The percentage inside the ring, where it fits.
    pub percent: bool,
    /// The mic is live: the orange dot.
    pub mic: bool,
}

/// A rendition's ring: centre, radius and stroke width in its own pixels; the mic dot's centre,
/// radius and the gap cut around it (`TrayIconRenderer.cs`).
struct Ring {
    c: f32,
    r: f32,
    w: f32,
    dot: (f32, f32, f32),
    gap: f32,
}

const RENDITIONS: [Ring; 4] = [
    Ring { c: 8.0, r: 6.75, w: 1.5, dot: (13.5, 2.5, 2.0), gap: 1.0 },
    Ring { c: 10.0, r: 8.5, w: 1.75, dot: (16.75, 3.25, 2.5), gap: 1.0 },
    Ring { c: 12.0, r: 10.25, w: 2.0, dot: (20.0, 4.0, 3.0), gap: 1.25 },
    Ring { c: 16.0, r: 13.75, w: 2.5, dot: (26.75, 5.25, 4.0), gap: 1.5 },
];

/// The mark's longer side, as a share of the space inside the ring.
const MARK_FILL: f32 = 0.8;

struct Palette {
    ink: Color,
    track: Color,
    faint: Color,
    green: Color,
    red: Color,
    /// The mark: the app icon's blue.
    brand: Color,
    /// The mic dot.
    orange: Color,
}

fn palette(light: bool) -> Palette {
    let c = Color::from_rgba8;
    if light {
        Palette { ink: c(0x1B, 0x1B, 0x1B, 255), track: c(0, 0, 0, 41), faint: c(0, 0, 0, 107), green: c(0x24, 0x8A, 0x3D, 255), red: c(0xD7, 0x00, 0x15, 255), brand: c(0x00, 0x7A, 0xFF, 255), orange: c(0xC9, 0x34, 0x00, 255) }
    } else {
        Palette { ink: c(255, 255, 255, 255), track: c(255, 255, 255, 61), faint: c(255, 255, 255, 128), green: c(0x30, 0xD1, 0x58, 255), red: c(0xFF, 0x45, 0x3A, 255), brand: c(0x0A, 0x84, 0xFF, 255), orange: c(0xFF, 0x9F, 0x0A, 255) }
    }
}

/// The app's mark (`assets/mark.d`, the app icon's shape) in its 256-unit box. The file holds
/// absolute `M`, `C` and `Z` only.
fn mark() -> Option<&'static Path> {
    static MARK: OnceLock<Option<Path>> = OnceLock::new();
    MARK.get_or_init(|| {
        let d = include_str!("../assets/mark.d");
        let spaced: String = d.chars().flat_map(|c| if c.is_ascii_alphabetic() { vec![' ', c, ' '] } else { vec![c] }).collect();
        let mut pb = PathBuilder::new();
        let mut cmd = "";
        let mut n: Vec<f32> = Vec::new();
        for tok in spaced.split_whitespace() {
            match tok {
                "M" | "C" => {
                    cmd = tok;
                    n.clear();
                }
                "Z" => pb.close(),
                num => {
                    n.push(num.parse().ok()?);
                    match (cmd, n.as_slice()) {
                        ("M", &[x, y]) => {
                            pb.move_to(x, y);
                            cmd = "C";
                            n.clear();
                        }
                        ("C", &[a, b, c, e, x, y]) => {
                            pb.cubic_to(a, b, c, e, x, y);
                            n.clear();
                        }
                        _ => {}
                    }
                }
            }
        }
        pb.finish()
    }).as_ref()
}

/// The mark centred in the ring, filling `MARK_FILL` of the space inside it.
fn draw_mark(pixmap: &mut Pixmap, g: &Ring, color: Color, fit: Transform) {
    let Some(path) = mark() else { return };
    let b = path.bounds();
    let inner = 2.0 * (g.r - g.w / 2.0);
    // The W's top corners are round, so its longer side can come close to the ring.
    let k = inner * MARK_FILL / b.width().max(b.height());
    let (cx, cy) = (b.x() + b.width() / 2.0, b.y() + b.height() / 2.0);
    let t = fit.pre_translate(g.c, g.c).pre_scale(k, k).pre_translate(-cx, -cy);
    pixmap.fill_path(path, &paint(color), FillRule::Winding, t, None);
}

/// An arc of the circle at (`cx`, `cy`), from `start` turning `sweep` degrees clockwise (y down),
/// in cubic pieces of at most a quarter turn.
fn arc(pb: &mut PathBuilder, cx: f32, cy: f32, r: f32, start: f32, sweep: f32, join: bool) {
    let pieces = (sweep.abs() / 90.0).ceil().max(1.0);
    let step = sweep.to_radians() / pieces;
    let k = 4.0 / 3.0 * (step / 4.0).tan();
    let mut a = start.to_radians();
    let (x, y) = (cx + r * a.cos(), cy + r * a.sin());
    if join { pb.line_to(x, y) } else { pb.move_to(x, y) }
    for _ in 0..pieces as usize {
        let b = a + step;
        let (c0, s0, c1, s1) = (a.cos(), a.sin(), b.cos(), b.sin());
        pb.cubic_to(
            cx + r * (c0 - k * s0),
            cy + r * (s0 + k * c0),
            cx + r * (c1 + k * s1),
            cy + r * (s1 - k * c1),
            cx + r * c1,
            cy + r * s1,
        );
        a = b;
    }
}

fn paint(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn stroke(width: f32) -> Stroke { Stroke { width, line_cap: LineCap::Round, ..Stroke::default() } }

/// Each digit as strokes on a 2 x 4 grid (x right, y down), like a rounded LCD.
const DIGITS: [&[&[(f32, f32)]]; 10] = [
    &[&[(0.0, 0.0), (2.0, 0.0), (2.0, 4.0), (0.0, 4.0), (0.0, 0.0)]],
    &[&[(0.4, 0.8), (1.3, 0.0), (1.3, 4.0)]],
    &[&[(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0), (0.0, 4.0), (2.0, 4.0)]],
    &[&[(0.0, 0.0), (2.0, 0.0), (2.0, 4.0), (0.0, 4.0)], &[(0.4, 2.0), (2.0, 2.0)]],
    &[&[(0.0, 0.0), (0.0, 2.0), (2.0, 2.0)], &[(2.0, 0.0), (2.0, 4.0)]],
    &[&[(2.0, 0.0), (0.0, 0.0), (0.0, 2.0), (2.0, 2.0), (2.0, 4.0), (0.0, 4.0)]],
    &[&[(2.0, 0.0), (0.0, 0.0), (0.0, 4.0), (2.0, 4.0), (2.0, 2.0), (0.0, 2.0)]],
    &[&[(0.0, 0.0), (2.0, 0.0), (2.0, 4.0)]],
    &[&[(0.0, 0.0), (2.0, 0.0), (2.0, 4.0), (0.0, 4.0), (0.0, 0.0)], &[(0.0, 2.0), (2.0, 2.0)]],
    &[&[(2.0, 2.0), (0.0, 2.0), (0.0, 0.0), (2.0, 0.0), (2.0, 4.0), (0.0, 4.0)]],
];

/// The level (0 to 99) centred in the ring.
fn digits(pixmap: &mut Pixmap, g: &Ring, level: u8, color: Color, fit: Transform) {
    let inner = g.r - g.w / 2.0;
    let line = g.w * 0.72;
    // The text box: tall enough to read, narrow enough for two digits inside the ring.
    let h = inner * 0.92;
    let cell = h / 4.0;
    let gap = cell * 1.1;
    let text = if level < 10 { vec![level] } else { vec![level / 10, level % 10] };
    let width = text.len() as f32 * 2.0 * cell + (text.len() - 1) as f32 * gap;
    let (x0, y0) = (g.c - width / 2.0, g.c - h / 2.0);
    let mut pb = PathBuilder::new();
    for (i, d) in text.iter().enumerate() {
        let left = x0 + i as f32 * (2.0 * cell + gap);
        for stroke in DIGITS[usize::from(*d)] {
            for (j, (x, y)) in stroke.iter().enumerate() {
                let (x, y) = (left + x * cell, y0 + y * cell);
                if j == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
            }
        }
    }
    if let Some(path) = pb.finish() {
        let s = Stroke { width: line, line_cap: LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Stroke::default() };
        pixmap.stroke_path(&path, &paint(color), &s, fit, None);
    }
}

/// The icon at `size` px, as straight RGBA rows.
pub fn render(glyph: Glyph, size: u32) -> Vec<u8> {
    let g = &RENDITIONS[match size {
        32.. => 3,
        24.. => 2,
        20.. => 1,
        _ => 0,
    }];
    let Some(mut pixmap) = Pixmap::new(size, size) else { return Vec::new() };
    let half = size as f32 / 2.0;
    let scale = half / (g.r + g.w / 2.0);
    let fit = Transform::from_translate(half, half).pre_scale(scale, scale).pre_translate(-g.c, -g.c);
    let k = palette(glyph.light);

    if let Some(ring) = PathBuilder::from_circle(g.c, g.c, g.r) {
        pixmap.stroke_path(&ring, &paint(k.track), &stroke(g.w), fit, None);
    }
    let on = glyph.connected;
    if let Some(level) = glyph.level.filter(|&l| on && l > 0).map(|l| l.min(100)) {
        let color = if glyph.charging { k.green } else if level < 10 { k.red } else { k.ink };
        let circumference = 2.0 * PI * g.r;
        let length = (circumference * f32::from(level) / 100.0).max(g.w);
        let path = if length >= circumference {
            PathBuilder::from_circle(g.c, g.c, g.r)
        } else {
            let mut pb = PathBuilder::new();
            arc(&mut pb, g.c, g.c, g.r, -90.0, 360.0 * length / circumference, false);
            pb.finish()
        };
        if let Some(path) = path {
            pixmap.stroke_path(&path, &paint(color), &stroke(g.w), fit, None);
        }
    }
    let number = glyph.level.filter(|&l| glyph.percent && on && size >= 20 && l < 100);
    if let Some(level) = number {
        let color = if glyph.charging { k.green } else if level < 10 { k.red } else { k.ink };
        digits(&mut pixmap, g, level, color, fit);
    } else {
        draw_mark(&mut pixmap, g, if on { k.brand } else { k.faint }, fit);
    }
    if on && glyph.mic {
        let (x, y, r) = g.dot;
        if let Some(hole) = PathBuilder::from_circle(x, y, r + g.gap) {
            let mut clear = paint(Color::BLACK);
            clear.blend_mode = BlendMode::Clear;
            pixmap.fill_path(&hole, &clear, FillRule::Winding, fit, None);
        }
        if let Some(dot) = PathBuilder::from_circle(x, y, r) {
            pixmap.fill_path(&dot, &paint(k.orange), FillRule::Winding, fit, None);
        }
    }
    pixmap.take_demultiplied()
}

/// Every size Windows may pick for the tray at 100 to 300 % scaling.
const SIZES: [u32; 6] = [16, 20, 24, 32, 40, 48];

pub fn icon(glyph: Glyph) -> TrayIcon {
    let mut sizes = SIZES.iter();
    let first = *sizes.next().unwrap_or(&16);
    sizes.fold(TrayIcon::rgba(first, first, render(glyph, first)), |icon, &s| icon.with_rgba(s, s, render(glyph, s)))
}

/// The glyph and the tooltip for a snapshot, as the C# `UpdateTray` and `Tooltip`.
pub fn for_snapshot(snap: &Snapshot, light: bool) -> (Glyph, String) {
    let is_max = |address: u64| snap.pair(address).is_some_and(|p| popup::art_of(p.model.art) == "max");
    let attached = snap.attached.filter(|&a| snap.pair(a).is_some_and(|p| p.conn == Conn::Connected));
    let (Some(address), Some(live)) = (attached, snap.live.as_ref()) else {
        return (Glyph { light, connected: false, level: None, charging: false, percent: false, mic: false }, t("status.notConnected"));
    };
    let shown = if live.headphone.percent.is_some() || is_max(address) {
        live.headphone
    } else {
        let (left, right) = (live.left, live.right);
        let reported = left.percent.is_some() || right.percent.is_some();
        if (live.buds_in_case || !reported) && live.case.percent.is_some() {
            live.case
        } else {
            // The lower bud.
            match (left.percent, right.percent) {
                (_, None) => left,
                (Some(l), Some(r)) if l <= r => left,
                _ => right,
            }
        }
    };
    let charging = shown.status == BatteryStatus::Charging;
    let mic = snap.mic.status == wair_audio::pipeline::MicStatus::Live;
    let glyph = Glyph { light, connected: true, level: shown.percent, charging, percent: snap.prefs.tray_percent, mic };

    let parts: Vec<String> = [("battery.left", live.left), ("battery.right", live.right), ("battery.case", live.case), ("battery.max", live.headphone)]
        .into_iter()
        .filter_map(|(label, b): (&str, Battery)| {
            let pct = b.percent?;
            let mut part = format!("{} {}", t(label), tf("battery.pct", &[("pct", &pct.to_string())]));
            if b.status == BatteryStatus::Charging {
                part = format!("{part} {}", t("battery.charging").to_lowercase());
            }
            Some(part)
        })
        .collect();
    let name = snap.pair(address).map_or_else(String::new, |p| p.name.clone());
    let tip = if parts.is_empty() { name } else { format!("{name}\n{}", parts.join(" \u{b7} ")) };
    (glyph, tip.chars().take(127).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_parses() {
        let b = mark().expect("mark.d parses").bounds();
        assert!(b.width() > 100.0 && b.height() > 100.0 && b.right() <= 256.0 && b.bottom() <= 256.0, "{b:?}");
    }

    #[test]
    fn every_size_renders_a_full_bitmap() {
        for percent in [false, true] {
            let glyph = Glyph { light: false, connected: true, level: Some(64), charging: false, percent, mic: percent };
            for size in SIZES {
                let px = render(glyph, size);
                assert_eq!(px.len(), (size * size * 4) as usize);
                assert!(px.chunks(4).any(|p| p[3] == 255), "{size} px has an opaque pixel");
            }
        }
    }

    /// `WAIR_GLYPH_DUMP=<dir> cargo test -p wair-app dump_glyphs -- --ignored` writes every
    /// glyph as raw RGBA (`<name>-<size>.rgba`) to look at.
    #[test]
    #[ignore]
    fn dump_glyphs() {
        let dir = std::path::PathBuf::from(std::env::var("WAIR_GLYPH_DUMP").expect("WAIR_GLYPH_DUMP"));
        let cases = [
            ("idle", false, None, false),
            ("level64", true, Some(64), false),
            ("level7", true, Some(7), false),
            ("full100", true, Some(100), false),
            ("charging40", true, Some(40), true),
            ("level30", true, Some(30), false),
        ];
        let numbers = [("pct64", Some(64), false), ("pct7", Some(7), false), ("pct85c", Some(85), true), ("pct10", Some(10), false), ("pct23", Some(23), false), ("pct59", Some(59), false)];
        for light in [false, true] {
            let all = cases.iter().map(|&(n, c, l, ch)| (n, c, l, ch, false))
                .chain(numbers.iter().map(|&(n, l, ch)| (n, true, l, ch, true)));
            for (name, connected, level, charging, percent) in all {
                for size in SIZES {
                    let glyph = Glyph { light, connected, level, charging, percent, mic: name == "level64" };
                    let theme = if light { "light" } else { "dark" };
                    std::fs::write(dir.join(format!("{theme}-{name}-{size}.rgba")), render(glyph, size)).unwrap();
                }
            }
        }
    }
}
