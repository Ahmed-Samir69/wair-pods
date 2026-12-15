//! The shared look, after Apple's Human Interface Guidelines: system colours, grouped surfaces
//! for content, Liquid Glass only for the floating bar, icons, battery rings and buttons.

use std::f32::consts::{PI, TAU};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use rune::{BackdropBlur, Color, El, Icon, LineCap, LoopSpec, Shape, TextStyle, col, el, icon, oklch, row, text};

pub const INK: Color = Color { r: 0.07, g: 0.08, b: 0.1, a: 1.0 };

/// "auto" (0), "light" (1) or "dark" (2), from the settings; the main window's dark flag.
static THEME: AtomicU8 = AtomicU8::new(0);
static DARK: AtomicBool = AtomicBool::new(false);

/// Follows the Theme setting ("auto", "light" or "dark").
pub fn set_theme(pref: &str) {
    THEME.store(match pref { "light" => 1, "dark" => 2, _ => 0 }, Ordering::Relaxed);
}

/// Dark for this frame: the setting, or Windows' app mode with "auto".
pub fn dark(system: bool) -> bool {
    match THEME.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => system,
    }
}

/// Sets the main window's theme for the frame it is drawing.
pub fn begin_frame(system: bool) -> bool {
    let d = dark(system);
    DARK.store(d, Ordering::Relaxed);
    d
}

/// Text and line colour of the main window's theme.
pub fn ink() -> Color { if DARK.load(Ordering::Relaxed) { Color::WHITE } else { INK } }

/// Shadows: near-black on light, deeper on dark.
pub fn shade(a: f32) -> Color { if DARK.load(Ordering::Relaxed) { Color::BLACK.alpha((a * 2.2).min(1.0)) } else { INK.alpha(a) } }

/// The raised knob of a segmented control or a chosen chip.
pub fn knob() -> Color { if DARK.load(Ordering::Relaxed) { oklch(0.44, 0.012, 260.0) } else { Color::WHITE } }

/// The toast's dark pill, which stays dark on both themes.
pub fn toast_fill() -> Color { if DARK.load(Ordering::Relaxed) { oklch(0.36, 0.012, 260.0).alpha(0.95) } else { INK.alpha(0.82) } }

/// A system colour: its light value, or its dark one on the dark theme.
fn system(light: u32, dark: u32) -> Color {
    let c = if DARK.load(Ordering::Relaxed) { dark } else { light };
    Color::srgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

pub fn blue() -> Color { system(0x007AFF, 0x0A84FF) }
pub fn green() -> Color { system(0x34C759, 0x30D158) }
pub fn amber() -> Color { system(0xFF9500, 0xFF9F0A) }
pub fn red() -> Color { system(0xFF3B30, 0xFF453A) }

/// Tertiary fill: segmented tracks, quiet buttons.
pub fn fill() -> Color {
    Color::srgb_u8(118, 118, 128).alpha(if DARK.load(Ordering::Relaxed) { 0.24 } else { 0.12 })
}

/// Colours that change between the light and dark theme.
#[derive(Clone, Copy)]
pub struct Pal {
    pub dark: bool,
    pub ink: Color,
    /// The card colour without transparency, for rims around badges.
    pub card_solid: Color,
    pub rim: Color,
    /// Quiet fill for secondary buttons and list rows.
    pub subtle: Color,
    pub track: Color,
    pub shadow: Color,
    /// Grouped background behind everything (`systemGroupedBackground`).
    pub bg: Color,
    /// A group's surface (`secondarySystemGroupedBackground`).
    pub cell: Color,
    /// Secondary text: descriptions, section headers.
    pub label2: Color,
    /// Hairlines between rows.
    pub sep: Color,
}

pub fn pal(dark: bool) -> Pal {
    if dark {
        let card = oklch(0.25, 0.012, 260.0);
        Pal {
            dark: true,
            ink: Color::WHITE,
            card_solid: card,
            rim: Color::WHITE.alpha(0.14),
            subtle: Color::WHITE.alpha(0.09),
            track: Color::WHITE.alpha(0.14),
            shadow: Color::BLACK.alpha(0.45),
            bg: Color::BLACK,
            cell: Color::srgb_u8(0x1C, 0x1C, 0x1E),
            label2: Color::srgb_u8(235, 235, 245).alpha(0.6),
            sep: Color::srgb_u8(84, 84, 88).alpha(0.6),
        }
    } else {
        Pal {
            dark: false,
            ink: INK,
            card_solid: Color::WHITE,
            rim: Color::WHITE.alpha(0.9),
            subtle: INK.alpha(0.06),
            track: INK.alpha(0.09),
            shadow: oklch(0.35, 0.1, 255.0).alpha(0.2),
            bg: Color::srgb_u8(0xF2, 0xF2, 0xF7),
            cell: Color::WHITE,
            label2: Color::srgb_u8(60, 60, 67).alpha(0.73),
            sep: Color::srgb_u8(60, 60, 67).alpha(0.29),
        }
    }
}

pub fn label(s: &str, size: f32, weight: f32, c: Color) -> El {
    text(s).font(TextStyle::new(size, weight)).color(c)
}

// ---- icons (24-unit SVG bodies, drawn in the element's colour) ---------------------------------

macro_rules! icon_svg {
    ($name:ident, $body:expr) => {
        pub static $name: Icon = Icon { name: stringify!($name), view: 24.0, body: $body };
    };
}

/// The 16-unit line icons of the C# app's `icons.tsx` (1.5 stroke), for the OSD and the hotkeys.
macro_rules! icon16 {
    ($name:ident, $body:expr) => {
        pub static $name: Icon = Icon { name: stringify!($name), view: 16.0, body: $body };
    };
}

icon16!(NC_OFF, r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M4 12L12 4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(NC_ANC, r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><circle cx="8" cy="8" r="2.75" fill="currentColor"/>"#);
icon16!(NC_TRANSPARENCY, r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" stroke-dasharray="1.6 2"/><circle cx="8" cy="8" r="1.5" fill="currentColor"/>"#);
icon16!(NC_ADAPTIVE, r#"<circle cx="8" cy="8" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M8 2.25a5.75 5.75 0 0 1 0 11.5z" fill="currentColor"/>"#);
icon16!(HANDS_FREE, r#"<path d="M5.6 2.25H3.9a1.6 1.6 0 0 0-1.6 1.75c.45 5.1 4.6 9.25 9.7 9.7a1.6 1.6 0 0 0 1.75-1.6v-1.7l-2.8-1.15-1.5 1.5a8.1 8.1 0 0 1-3.6-3.6l1.5-1.5z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(CONVERSATION, r#"<path d="M2.25 4.25a1.5 1.5 0 0 1 1.5-1.5h8.5a1.5 1.5 0 0 1 1.5 1.5v5a1.5 1.5 0 0 1-1.5 1.5H7.25L4.5 13v-2.25h-.75a1.5 1.5 0 0 1-1.5-1.5z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(HEART, r#"<path d="M8 13.5S2.25 10.1 2.25 6.1A3 3 0 0 1 8 4.6a3 3 0 0 1 5.75 1.5c0 4-5.75 7.4-5.75 7.4z" fill="currentColor"/>"#);
icon16!(EAR, r#"<path d="M4.25 6.25a3.75 3.75 0 1 1 7.5 0c0 2.25-2.25 3-2.25 5a2.25 2.25 0 0 1-4 1.4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M6.5 6.5a1.5 1.5 0 1 1 2.5 1.1" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(MEDIA_ASSIST, r#"<path d="M5.25 12V3.5l7-1.5V10.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><circle cx="3.75" cy="12" r="1.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><circle cx="10.75" cy="10.5" r="1.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(BLUETOOTH, r#"<path d="M4.5 5.25l7 5.5L8 13.75V2.25l3.5 3-7 5.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(MIXER, r#"<path d="M4 2.5v11M8 2.5v11M12 2.5v11" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><circle cx="4" cy="10" r="1.75" fill="currentColor"/><circle cx="8" cy="5.5" r="1.75" fill="currentColor"/><circle cx="12" cy="8.75" r="1.75" fill="currentColor"/>"#);
icon16!(LATENCY, r#"<circle cx="8" cy="9" r="5.25" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M8 9V6.25M6.5 1.75h3M12.1 4.6l1.15-1.15" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(MIC, r#"<rect x="5.75" y="1.75" width="4.5" height="8" rx="2.25" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M3.25 7.75a4.75 4.75 0 0 0 9.5 0M8 12.5v1.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(MIC_VOICE, r#"<path d="M8 3.5v9M5.5 5.75v4.5M10.5 5.75v4.5M3 7.5v1M13 7.5v1" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(MIC_WIDE, r#"<path d="M2.5 5v6M5.25 3.25v9.5M8 5v6M10.75 3.25v9.5M13.5 5v6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(WARN16, r#"<path d="M7.13 2.6a1 1 0 0 1 1.74 0l5.4 9.4a1 1 0 0 1-.87 1.5H2.6a1 1 0 0 1-.87-1.5z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M8 6.25v3M8 11.25v.1" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);

icon_svg!(CLOSE, r#"<path d="M7 7l10 10M17 7L7 17" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#);
icon_svg!(CHEVRON, r#"<path d="M9.5 6l6 6-6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon_svg!(BACK, r#"<path d="M14.5 6l-6 6 6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon_svg!(CHECK, r#"<path d="M5.5 12.5l4.2 4.2L18.5 8" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon_svg!(MINUS, r#"<path d="M6 12h12" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#);
icon_svg!(PLUS, r#"<path d="M6 12h12M12 6v12" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#);
icon_svg!(EXTERNAL, r#"<path d="M13.5 5.5H18.5V10.5M18.5 5.5L11 13M16.5 13.5v4a1.5 1.5 0 0 1-1.5 1.5H7a1.5 1.5 0 0 1-1.5-1.5V9.5A1.5 1.5 0 0 1 7 8h4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon_svg!(TRAY, r#"<rect x="3" y="4.5" width="18" height="12" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><path d="M8.5 20h7M12 16.5V20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>"#);
icon_svg!(POWER, r#"<path d="M12 3.5v8" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><path d="M7.2 6.6a7 7 0 1 0 9.6 0" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#);
icon_svg!(BOLT, r#"<path d="M13.5 2L5 13.5h6L10 22l9-12h-6z" fill="currentColor"/>"#);
icon_svg!(WARNING, r#"<path d="M12 3.8l9 15.7H3z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/><path d="M12 9.8v4.6" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><circle cx="12" cy="17.2" r="1.25" fill="currentColor"/>"#);
icon_svg!(BUD_LEFT, r#"<circle cx="9.5" cy="7.5" r="5" fill="currentColor"/><rect x="10.6" y="8.5" width="3.8" height="13" rx="1.9" fill="currentColor"/>"#);
icon_svg!(BUD_RIGHT, r#"<circle cx="14.5" cy="7.5" r="5" fill="currentColor"/><rect x="9.6" y="8.5" width="3.8" height="13" rx="1.9" fill="currentColor"/>"#);
icon_svg!(CASE, r#"<rect x="3" y="5" width="18" height="15" rx="5" fill="none" stroke="currentColor" stroke-width="2"/><path d="M3.6 10.5h16.8" stroke="currentColor" stroke-width="1.6"/><circle cx="12" cy="15" r="1.1" fill="currentColor"/>"#);
icon_svg!(HEADPHONES, r#"<path d="M4.5 15v-3a7.5 7.5 0 0 1 15 0v3" fill="none" stroke="currentColor" stroke-width="2"/><rect x="2.5" y="13" width="5.2" height="8" rx="2.2" fill="currentColor"/><rect x="16.3" y="13" width="5.2" height="8" rx="2.2" fill="currentColor"/>"#);
icon_svg!(GLOBE, r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="2"/><path d="M3.5 12h17M12 3.5c2.4 2.4 3.5 5.3 3.5 8.5s-1.1 6.1-3.5 8.5c-2.4-2.4-3.5-5.3-3.5-8.5s1.1-6.1 3.5-8.5z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/>"#);
icon_svg!(DOWNLOAD, r#"<path d="M12 4v11M7.5 10.5L12 15l4.5-4.5" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/><path d="M5 19.5h14" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#);
icon_svg!(TRASH, r#"<path d="M4.5 7h15M9.5 7V5a1.5 1.5 0 0 1 1.5-1.5h2A1.5 1.5 0 0 1 14.5 5v2M6.5 7l.8 11.6A2 2 0 0 0 9.3 20.5h5.4a2 2 0 0 0 2-1.9L17.5 7" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon_svg!(INFO, r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 11v5.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><circle cx="12" cy="7.8" r="1.25" fill="currentColor"/>"#);
icon16!(CYCLE, r#"<path d="M12.75 6.25A5 5 0 0 0 3.6 5.1M3.25 9.75a5 5 0 0 0 9.15 1.15" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M3.25 2.75v2.5h2.5M12.75 13.25v-2.5h-2.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#);
icon16!(WINDOW, r#"<rect x="2.25" y="3.25" width="11.5" height="9.5" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M2.25 6.25h11.5" fill="none" stroke="currentColor" stroke-width="1.5"/>"#);
icon16!(WIN_KEY, r#"<path d="M2.5 2.5h5v5h-5zM8.5 2.5h5v5h-5zM2.5 8.5h5v5h-5zM8.5 8.5h5v5h-5z" fill="currentColor"/>"#);
icon_svg!(PAIR, r#"<circle cx="7" cy="7" r="4" fill="currentColor"/><rect x="8" y="8" width="3" height="12" rx="1.5" fill="currentColor"/><circle cx="17" cy="7" r="4" fill="currentColor"/><rect x="13" y="8" width="3" height="12" rx="1.5" fill="currentColor"/>"#);

// ---- surfaces ---------------------------------------------------------------------------------

/// A content surface: solid, like a grouped list's cells. Apple keeps Liquid Glass off content.
pub fn surface(e: El, radius: f32, p: &Pal) -> El { e.radius(radius).continuous_corners().fill(p.cell).clip_rounded(radius) }

/// The floating bar's Liquid Glass, regular variant, at the HIG's cross-platform starting point:
/// what scrolls under it blurred (24 pt) and saturated (1.4x) under a 72 % veil of the background.
/// At rest it matches the background; with Windows' transparency effects off it is the veil alone.
pub fn bar_glass(e: El, p: &Pal) -> El { e.backdrop_blur(BackdropBlur::new(24.0).saturate(1.4)).fill(p.bg.alpha(0.72)) }

// ---- battery ring -----------------------------------------------------------------------------

pub(crate) fn arc(c: f32, r: f32, from: f32, to: f32) -> Vec<[f32; 2]> {
    let n = ((to - from).abs() / TAU * 96.0).ceil().max(2.0) as usize;
    (0..=n).map(|i| {
        let a = from + (to - from) * i as f32 / n as f32;
        [c + r * a.cos(), c + r * a.sin()]
    }).collect()
}

pub fn level_color(pct: u8, charging: bool) -> Color {
    if charging || pct >= 30 { green() } else if pct >= 10 { amber() } else { red() }
}

/// One battery: a ring filled to the level around the part's glyph, a bolt badge while charging,
/// the percentage and the part's name.
pub fn battery(name: &str, pct: u8, charging: bool, glyph: &'static Icon, p: &Pal) -> El {
    const S: f32 = 52.0;
    const W: f32 = 4.0;
    let (c, r) = (S / 2.0, (S - W) / 2.0);
    let mut ring = Shape::new().stroke_with(arc(c, r, 0.0, TAU), true, W, LineCap::Round, p.track);
    if pct > 0 {
        let end = -PI / 2.0 + TAU * f32::from(pct.min(100)) / 100.0;
        ring = ring.stroke(arc(c, r, -PI / 2.0, end), W, level_color(pct, charging));
    }
    let mut dial = el().size(S, S).shape(ring).center().child(icon(glyph, 22.0).color(p.ink.alpha(0.82)));
    if charging {
        dial = dial.child(el().absolute(S - 17.0, S - 17.0).size(19.0, 19.0).radius(9.5).center()
            .fill(green()).border(2.0, p.cell)
            .child(icon(&BOLT, 11.0).color(Color::WHITE)));
    }
    col().key(format!("battery-{name}")).gap(6.0).items_center()
        .role("img").label(format!("{name} {pct}%{}", if charging { ", charging" } else { "" }))
        .child(dial)
        .child(label(&format!("{pct}%"), 14.0, 640.0, p.ink.alpha(0.9)))
        .child(label(name, 11.5, 520.0, p.ink.alpha(0.55)))
}

/// The popup's battery ring: the level alone, a green bolt inside while charging. What it measures
/// goes under it (`popup::battery`).
pub fn battery_ring(pct: u8, charging: bool, p: &Pal) -> El {
    const S: f32 = 54.0;
    const W: f32 = 5.5;
    let (c, r) = (S / 2.0, (S - W) / 2.0);
    let mut ring = Shape::new().stroke_with(arc(c, r, 0.0, TAU), true, W, LineCap::Round, p.track);
    if pct > 0 {
        let end = -PI / 2.0 + TAU * f32::from(pct.min(100)) / 100.0;
        ring = ring.stroke(arc(c, r, -PI / 2.0, end), W, level_color(pct, charging));
    }
    let dial = el().size(S, S).shape(ring).center();
    if charging { dial.child(icon(&BOLT, 20.0).color(green())) } else { dial }
}

// ---- buttons ----------------------------------------------------------------------------------

/// A small spinning arc for busy buttons.
pub fn spinner(c: Color) -> El {
    el().size(16.0, 16.0)
        .shape(Shape::new().stroke(arc(8.0, 6.5, 0.0, PI * 1.45), 2.2, c))
        .looping(LoopSpec::rotation(0.9))
}

/// The spinner at chip size (12 points).
pub fn small_spinner(c: Color) -> El {
    el().size(12.0, 12.0)
        .shape(Shape::new().stroke(arc(6.0, 4.75, 0.0, PI * 1.45), 1.75, c))
        .looping(LoopSpec::rotation(0.9))
}

pub fn primary(key: &str, title: &str, busy: bool) -> El {
    let mut b = row().key(key).w_full().h(44.0).radius(22.0).continuous_corners().center().gap(8.0)
        .fill(blue()).role("button").label(title);
    if busy {
        b = b.fill(blue().alpha(0.75)).disabled(true).child(spinner(Color::WHITE));
    } else {
        b = b.hover_brightness(1.08);
    }
    b.child(label(title, 15.0, 640.0, Color::WHITE))
}

pub fn subtle(key: &str, title: &str, p: &Pal) -> El {
    row().key(key).w_full().h(40.0).radius(20.0).continuous_corners().center()
        .fill(p.subtle).hover(p.ink.alpha(0.05)).role("button").label(title)
        .child(label(title, 14.0, 600.0, p.ink.alpha(0.82)))
}

pub fn icon_button(key: &str, glyph: &'static Icon, a11y: &str, p: &Pal) -> El {
    el().key(key).size(28.0, 28.0).radius(14.0).center()
        .fill(p.subtle).hover(p.ink.alpha(0.06)).role("button").label(a11y)
        .child(icon(glyph, 14.0).color(p.ink.alpha(0.6)))
}
