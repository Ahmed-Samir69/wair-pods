//! The tray icon with the battery (`TrayIconRenderer.cs`): a track ring, the battery arc from 12
//! o'clock clockwise with round caps, and the device (or a bolt while charging) inside. Each
//! rendition (16, 20, 24, 32 px) has its own geometry; the largest that fits the size is used,
//! scaled so the ring's outer edge touches the icon's edges (Windows adds the tray padding).
//! The microphone dot waits for the virtual mic (phase 4).
//!
//! Opt-in (issue #15): the percentage instead of the device, from 20 px up (16 px is too small
//! for two digits), in the colour of the arc. 100 keeps the device: a full ring says it.

use std::f32::consts::PI;

use rune::TrayIcon;
use tiny_skia::{Color, FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use crate::backend::{Conn, Snapshot};
use crate::i18n::{t, tf};
use crate::popup;
use wair_core::device::{Battery, BatteryStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Buds,
    Case,
    Max,
}

/// Everything the icon depends on; it is drawn again only when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyph {
    /// For a light taskbar.
    pub light: bool,
    pub connected: bool,
    pub device: Device,
    /// 0 to 100; `None` draws the track only.
    pub level: Option<u8>,
    pub charging: bool,
    /// The percentage inside the ring, where it fits.
    pub percent: bool,
}

struct Geometry {
    c: f32,
    r: f32,
    w: f32,
    head_y: f32,
    head_r: f32,
    head_left_x: f32,
    head_right_x: f32,
    stem_w: f32,
    stem_left_x: f32,
    stem_right_x: f32,
    stem_bottom: f32,
    case_x: f32,
    case_y: f32,
    case_w: f32,
    case_h: f32,
    case_radius: f32,
    seam_y: f32,
    seam_h: f32,
    band_y: f32,
    band_r: f32,
    band_w: f32,
    cup_left_x: f32,
    cup_right_x: f32,
    cup_y: f32,
    cup_h: f32,
    cup_w: f32,
    bolt_x: f32,
    bolt_y: f32,
    bolt_w: f32,
    bolt_h: f32,
}

#[rustfmt::skip]
const RENDITIONS: [Geometry; 4] = [
    Geometry { c: 8.0, r: 6.75, w: 1.5,
        head_y: 5.5, head_r: 1.6, head_left_x: 5.5, head_right_x: 10.5, stem_w: 1.2, stem_left_x: 5.9, stem_right_x: 8.9, stem_bottom: 11.6,
        case_x: 4.0, case_y: 4.5, case_w: 8.0, case_h: 7.0, case_radius: 2.25, seam_y: 6.5, seam_h: 1.0,
        band_y: 8.5, band_r: 3.5, band_w: 1.0, cup_left_x: 3.75, cup_right_x: 9.75, cup_y: 7.75, cup_h: 4.5, cup_w: 2.5,
        bolt_x: 5.5, bolt_y: 3.75, bolt_w: 5.0, bolt_h: 8.5 },
    Geometry { c: 10.0, r: 8.5, w: 1.75,
        head_y: 7.0, head_r: 2.0, head_left_x: 7.0, head_right_x: 13.0, stem_w: 1.5, stem_left_x: 7.5, stem_right_x: 11.0, stem_bottom: 14.5,
        case_x: 5.0, case_y: 5.5, case_w: 10.0, case_h: 9.0, case_radius: 2.75, seam_y: 8.0, seam_h: 1.0,
        band_y: 10.5, band_r: 4.4, band_w: 1.25, cup_left_x: 4.75, cup_right_x: 12.25, cup_y: 9.5, cup_h: 5.75, cup_w: 3.0,
        bolt_x: 7.0, bolt_y: 4.75, bolt_w: 6.0, bolt_h: 10.5 },
    Geometry { c: 12.0, r: 10.25, w: 2.0,
        head_y: 8.5, head_r: 2.5, head_left_x: 8.5, head_right_x: 15.5, stem_w: 1.75, stem_left_x: 9.25, stem_right_x: 13.0, stem_bottom: 17.5,
        case_x: 6.0, case_y: 6.5, case_w: 12.0, case_h: 11.0, case_radius: 3.25, seam_y: 9.5, seam_h: 1.25,
        band_y: 12.5, band_r: 5.3, band_w: 1.5, cup_left_x: 5.75, cup_right_x: 14.5, cup_y: 11.5, cup_h: 7.0, cup_w: 3.75,
        bolt_x: 8.5, bolt_y: 5.75, bolt_w: 7.0, bolt_h: 12.5 },
    Geometry { c: 16.0, r: 13.75, w: 2.5,
        head_y: 11.5, head_r: 3.5, head_left_x: 11.5, head_right_x: 20.5, stem_w: 2.25, stem_left_x: 12.5, stem_right_x: 17.25, stem_bottom: 23.5,
        case_x: 8.0, case_y: 9.0, case_w: 16.0, case_h: 14.0, case_radius: 4.25, seam_y: 12.5, seam_h: 1.5,
        band_y: 16.5, band_r: 7.25, band_w: 1.75, cup_left_x: 7.5, cup_right_x: 19.5, cup_y: 15.25, cup_h: 9.5, cup_w: 5.0,
        bolt_x: 11.5, bolt_y: 7.75, bolt_w: 9.0, bolt_h: 16.5 },
];

struct Palette {
    ink: Color,
    track: Color,
    faint: Color,
    green: Color,
    red: Color,
}

fn palette(light: bool) -> Palette {
    let c = Color::from_rgba8;
    if light {
        Palette { ink: c(0x1B, 0x1B, 0x1B, 255), track: c(0, 0, 0, 41), faint: c(0, 0, 0, 107), green: c(0x24, 0x8A, 0x3D, 255), red: c(0xD7, 0x00, 0x15, 255) }
    } else {
        Palette { ink: c(255, 255, 255, 255), track: c(255, 255, 255, 61), faint: c(255, 255, 255, 128), green: c(0x30, 0xD1, 0x58, 255), red: c(0xFF, 0x45, 0x3A, 255) }
    }
}

/// The bolt in its box, as fractions of its width and height.
const BOLT: [(f32, f32); 7] = [(0.62, 0.0), (0.04, 0.56), (0.46, 0.56), (0.36, 1.0), (0.96, 0.42), (0.54, 0.42), (0.72, 0.0)];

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

/// A clockwise rounded rectangle, like the C# `AddRoundedRect`.
fn rounded(pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, r: f32) {
    let r = r.min(w / 2.0).min(h / 2.0);
    arc(pb, x + r, y + r, r, 180.0, 90.0, false);
    arc(pb, x + w - r, y + r, r, 270.0, 90.0, true);
    arc(pb, x + w - r, y + h - r, r, 0.0, 90.0, true);
    arc(pb, x + r, y + h - r, r, 90.0, 90.0, true);
    pb.close();
}

/// A clockwise circle.
fn circle(pb: &mut PathBuilder, cx: f32, cy: f32, r: f32) {
    arc(pb, cx, cy, r, 0.0, 360.0, false);
    pb.close();
}

fn paint(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn stroke(width: f32) -> Stroke { Stroke { width, line_cap: LineCap::Round, ..Stroke::default() } }

fn fill(pixmap: &mut Pixmap, path: Option<Path>, color: Color, rule: FillRule, fit: Transform) {
    if let Some(path) = path {
        pixmap.fill_path(&path, &paint(color), rule, fit, None);
    }
}

fn device(pixmap: &mut Pixmap, g: &Geometry, device: Device, ink: Color, fit: Transform) {
    let mut pb = PathBuilder::new();
    match device {
        Device::Case => {
            // One rounded body with the lid seam cut out.
            rounded(&mut pb, g.case_x, g.case_y, g.case_w, g.case_h, g.case_radius);
            pb.move_to(g.case_x, g.seam_y);
            pb.line_to(g.case_x + g.case_w, g.seam_y);
            pb.line_to(g.case_x + g.case_w, g.seam_y + g.seam_h);
            pb.line_to(g.case_x, g.seam_y + g.seam_h);
            pb.close();
            fill(pixmap, pb.finish(), ink, FillRule::EvenOdd, fit);
        }
        Device::Max => {
            let mut band = PathBuilder::new();
            arc(&mut band, g.c, g.band_y, g.band_r, 180.0, 180.0, false);
            if let Some(band) = band.finish() {
                pixmap.stroke_path(&band, &paint(ink), &stroke(g.band_w), fit, None);
            }
            rounded(&mut pb, g.cup_left_x, g.cup_y, g.cup_w, g.cup_h, g.cup_w * 0.42);
            rounded(&mut pb, g.cup_right_x, g.cup_y, g.cup_w, g.cup_h, g.cup_w * 0.42);
            fill(pixmap, pb.finish(), ink, FillRule::Winding, fit);
        }
        Device::Buds => {
            // Heads and stems all clockwise, so the overlaps unite.
            let stem_h = g.stem_bottom - g.head_y;
            circle(&mut pb, g.head_left_x, g.head_y, g.head_r);
            rounded(&mut pb, g.stem_left_x, g.head_y, g.stem_w, stem_h, g.stem_w / 2.0);
            circle(&mut pb, g.head_right_x, g.head_y, g.head_r);
            rounded(&mut pb, g.stem_right_x, g.head_y, g.stem_w, stem_h, g.stem_w / 2.0);
            fill(pixmap, pb.finish(), ink, FillRule::Winding, fit);
        }
    }
}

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
fn digits(pixmap: &mut Pixmap, g: &Geometry, level: u8, color: Color, fit: Transform) {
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
    } else if on && glyph.charging {
        let mut pb = PathBuilder::new();
        for (i, (x, y)) in BOLT.iter().enumerate() {
            let (x, y) = (g.bolt_x + x * g.bolt_w, g.bolt_y + y * g.bolt_h);
            if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
        }
        pb.close();
        fill(&mut pixmap, pb.finish(), k.green, FillRule::Winding, fit);
    } else {
        device(&mut pixmap, g, glyph.device, if on { k.ink } else { k.faint }, fit);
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
        let device = if snap.prefs.last_used.is_some_and(is_max) { Device::Max } else { Device::Buds };
        return (Glyph { light, connected: false, device, level: None, charging: false, percent: false }, t("status.notConnected"));
    };
    let (shown, device) = if live.headphone.percent.is_some() || is_max(address) {
        (live.headphone, Device::Max)
    } else {
        let (left, right) = (live.left, live.right);
        let reported = left.percent.is_some() || right.percent.is_some();
        if (live.buds_in_case || !reported) && live.case.percent.is_some() {
            (live.case, Device::Case)
        } else {
            let lower = match (left.percent, right.percent) {
                (_, None) => left,
                (Some(l), Some(r)) if l <= r => left,
                _ => right,
            };
            (lower, Device::Buds)
        }
    };
    let charging = shown.status == BatteryStatus::Charging;
    let glyph = Glyph { light, connected: true, device, level: shown.percent, charging, percent: snap.prefs.tray_percent };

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
    fn every_size_renders_a_full_bitmap() {
        for percent in [false, true] {
            let glyph = Glyph { light: false, connected: true, device: Device::Buds, level: Some(64), charging: false, percent };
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
            ("idle", false, Device::Buds, None, false),
            ("buds64", true, Device::Buds, Some(64), false),
            ("buds7", true, Device::Buds, Some(7), false),
            ("case100", true, Device::Case, Some(100), false),
            ("charging40", true, Device::Buds, Some(40), true),
            ("max30", true, Device::Max, Some(30), false),
        ];
        let numbers = [("pct64", Some(64), false), ("pct7", Some(7), false), ("pct85c", Some(85), true), ("pct10", Some(10), false), ("pct23", Some(23), false), ("pct59", Some(59), false)];
        for light in [false, true] {
            let all = cases.iter().map(|&(n, c, d, l, ch)| (n, c, d, l, ch, false))
                .chain(numbers.iter().map(|&(n, l, ch)| (n, true, Device::Buds, l, ch, true)));
            for (name, connected, device, level, charging, percent) in all {
                for size in SIZES {
                    let glyph = Glyph { light, connected, device, level, charging, percent };
                    let theme = if light { "light" } else { "dark" };
                    std::fs::write(dir.join(format!("{theme}-{name}-{size}.rgba")), render(glyph, size)).unwrap();
                }
            }
        }
    }
}
