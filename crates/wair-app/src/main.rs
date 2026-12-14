//! wair-pods, Rune spike (phase 0 of docs/rune-rewrite-plan.md), with simulated data.
//!
//! A liquid-glass main window over a soft colour field, the nearby popup as a non-activating
//! overlay with every view of the current app, and the tray icon. The tray's "Popup demo" items
//! start each popup flow.
//!
//! Headless checks (debug builds):
//!   wair-pods --snap main.png --at 1 --realtime
//!   wair-pods --window "wair-pods popup" --scene several --snap popup.png --at 1 --realtime

#![forbid(unsafe_code)]

mod popup;
mod ui;

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rune::tok::motion;
use rune::{
    App, AppSpec, Color, Cx, DisplayTarget, El, Icon, Image, ImageCache, ImageLimits, KeyPolicy, OverlayInput,
    OverlayOptions, OverlayPlacement, OverlaySpec, Shadow, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, Waker, col,
    el, icon, oklch, row,
};

use popup::Demo;
use ui::{INK, blue, glass, label, sky};

const APP_ID: &str = "org.wair-pods.app";
const ANIMATION: &[u8] = include_bytes!("../assets/airpods-pro-3.webp");
const TRAY_PNG: &[u8] = include_bytes!("../assets/tray-32.png");

static MARK: Icon = Icon {
    name: "wair-pods-mark",
    view: 256.0,
    body: concat!(r#"<path d=""#, include_str!("../assets/mark.d"), r#"" fill="currentColor"/>"#),
};

/// Kept alive for the whole run: dropping the tray removes the icon.
static TRAY: OnceLock<Mutex<Option<Tray>>> = OnceLock::new();

const MODES: [&str; 4] = ["Off", "Transparency", "Adaptive", "Noise Cancellation"];
/// What the segments show: the long name wraps onto two lines.
const MODE_LABELS: [&str; 4] = ["Off", "Transparency", "Adaptive", "Noise\nCancellation"];
const TOGGLES: [&str; 3] = ["Conversation Awareness", "Personalized Volume", "Low latency"];

struct State {
    mode: usize,
    toggles: [bool; 3],
    connected: bool,
    _cache: Option<ImageCache>,
    animation: Option<Image>,
}

fn state() -> State {
    State { mode: 2, toggles: [true, false, true], connected: true, _cache: None, animation: None }
}

fn setup(s: &mut State, waker: Waker) {
    // Stream the animation instead of keeping every decoded frame (90 MB eager, under 2 MB streamed).
    let cache = ImageCache::new(waker)
        .with_default_limits(ImageLimits::new().with_stream_animations_over(4 << 20).with_mips(false));
    s.animation = Some(cache.load(ANIMATION));
    s._cache = Some(cache);
}

// ---- main window ------------------------------------------------------------------------------

/// Soft colour blobs behind everything, so the glass has something to bend.
fn backdrop(w: f32, h: f32) -> El {
    let blob = |x: f32, y: f32, d: f32, c: Color| el().absolute(x, y).size(d, d).radius(d / 2.0).fill(c).blur(60.0);
    el().key("backdrop").absolute(0.0, 0.0).size(w, h).fill(oklch(0.97, 0.01, 240.0)).clip_rounded(0.0)
        .child(blob(-80.0, -60.0, 320.0, sky().alpha(0.9)))
        .child(blob(w - 220.0, 120.0, 300.0, blue().alpha(0.55)))
        .child(blob(-40.0, h - 300.0, 340.0, oklch(0.8, 0.13, 300.0).alpha(0.5)))
        .child(blob(w - 260.0, h - 200.0, 280.0, oklch(0.86, 0.12, 190.0).alpha(0.7)))
}

fn animation(s: &State, w: f32, h: f32) -> El {
    let e = el().key("animation").size(w, h);
    match &s.animation { Some(img) => e.pixels(img.pixels()), None => e }
}

fn battery(name: &str, pct: u32, charging: bool) -> El {
    let fill = if pct < 20 { ui::red() } else if charging { ui::green() } else { INK.alpha(0.75) };
    col().gap(6.0).items_center()
        .child(label(&format!("{pct}%"), 15.0, 620.0, INK.alpha(0.9)))
        .child(el().size(44.0, 6.0).radius(3.0).fill(INK.alpha(0.1))
            .child(el().size(44.0 * pct as f32 / 100.0, 6.0).radius(3.0).fill(fill)))
        .child(label(name, 12.0, 500.0, INK.alpha(0.55)))
}

fn header() -> El {
    row().key("header").w_full().h(48.0).px(18.0).gap(10.0).center_y()
        .child(icon(&MARK, 22.0).color(blue()))
        .child(label("wair-pods", 15.0, 620.0, INK.alpha(0.85)))
}

fn device_card(s: &State, p: &ui::Pal) -> El {
    glass(col().key("device").w_full().padding(18.0).gap(12.0).items_center(), 28.0, p)
        .child(animation(s, 336.0, 168.0))
        .child(label("AirPods Pro 3", 22.0, 680.0, INK.alpha(0.92)))
        .child(row().gap(6.0).center_y()
            .child(el().size(8.0, 8.0).radius(4.0).fill(if s.connected { ui::green() } else { INK.alpha(0.3) }))
            .child(label(if s.connected { "Connected" } else { "Not connected" }, 13.0, 500.0, INK.alpha(0.6))))
        .child(row().gap(28.0).py(6.0)
            .child(battery("Left", 86, false))
            .child(battery("Right", 84, false))
            .child(battery("Case", 62, true)))
        .child(row().key("connect").h(36.0).px(22.0).center().radius(18.0).continuous_corners()
            .fill(INK.alpha(0.07)).border(1.0, Color::WHITE.alpha(0.6))
            .on_press(|s: &mut State| s.connected = !s.connected)
            .child(label(if s.connected { "Disconnect" } else { "Connect" }, 14.0, 600.0, INK.alpha(0.85))))
}

fn noise_control(s: &State, p: &ui::Pal) -> El {
    const W: f32 = 364.0;
    let seg = (W - 8.0) / MODES.len() as f32;
    let knob = el().key("mode-knob").absolute(4.0 + seg * s.mode as f32, 4.0).size(seg, 52.0).radius(16.0).continuous_corners()
        .fill(Color::WHITE.alpha(0.92)).box_shadow(Shadow::core_animation(0.0, 2.0, 8.0, INK.alpha(0.14)))
        .motion(motion::SNAPPY);
    let options = MODES.iter().enumerate().map(|(i, m)| {
        col().key(format!("mode-{i}")).absolute(4.0 + seg * i as f32, 4.0).size(seg, 52.0).center()
            .role("radio").label(*m).checked(s.mode == i)
            .on_press(move |s: &mut State| s.mode = i)
            .child(label(MODE_LABELS[i], 11.5, if s.mode == i { 650.0 } else { 520.0 }, INK.alpha(if s.mode == i { 0.9 } else { 0.62 }))
                .wrap().align(rune::Align::Center).w(seg - 6.0))
    });
    col().w_full().gap(8.0)
        .child(label("Noise control", 13.0, 600.0, INK.alpha(0.6)).px(6.0))
        .child(glass(el().key("modes").size(W, 60.0), 20.0, p).child(knob).children(options))
}

fn switch(on: bool) -> El {
    el().size(40.0, 24.0).radius(12.0).fill(if on { blue() } else { INK.alpha(0.16) })
        .motion(motion::SNAPPY)
        .child(el().size(20.0, 20.0).radius(10.0).fill(Color::WHITE).absolute(if on { 18.0 } else { 2.0 }, 2.0)
            .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, INK.alpha(0.2))).motion(motion::SNAPPY))
}

fn toggles(s: &State, p: &ui::Pal) -> El {
    let rows = TOGGLES.iter().enumerate().map(|(i, t)| {
        row().key(format!("toggle-{i}")).w_full().h(48.0).px(16.0).center_y()
            .role("switch").label(*t).checked(s.toggles[i])
            .on_press(move |s: &mut State| s.toggles[i] = !s.toggles[i])
            .child(label(t, 14.0, 520.0, INK.alpha(0.85))).child(el().grow(1.0)).child(switch(s.toggles[i]))
    });
    glass(col().key("toggles").w_full().py(4.0), 20.0, p).children(rows)
}

/// Buttons that start each popup flow, the same as the tray's "Popup demo" items.
fn popup_previews(p: &ui::Pal) -> El {
    let chip = |(id, _, demo): &(&'static str, &'static str, Demo)| {
        let demo = *demo;
        let name = match demo {
            Demo::CaseOpen => "Case opened",
            Demo::Nearby => "Nearby",
            Demo::NearbyMax => "AirPods Max",
            Demo::Several => "Several nearby",
            Demo::Fails => "Connection fails",
        };
        row().key(*id).h(34.0).px(14.0).center().radius(17.0).continuous_corners()
            .fill(Color::WHITE.alpha(0.7)).border(1.0, Color::WHITE.alpha(0.9))
            .hover_brightness(1.04)
            .role("button").label(name)
            .on_press(move |_: &mut State| show_demo(demo))
            .child(label(name, 12.5, 560.0, INK.alpha(0.8)))
    };
    col().w_full().gap(8.0)
        .child(label("Popup preview", 13.0, 600.0, INK.alpha(0.6)).px(6.0))
        .child(glass(col().key("previews").w_full().padding(10.0).gap(8.0), 20.0, p)
            .child(row().gap(8.0).children(DEMOS[..3].iter().map(chip)))
            .child(row().gap(8.0).children(DEMOS[3..].iter().map(chip))))
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    // The main window stays light for now: its colour field is drawn for a light theme.
    let p = ui::pal(false);
    let (w, h) = cx.window_size();
    el().key("root").w_full().h_full()
        .child(backdrop(w, h))
        .child(col().key("content").w_full().h_full().gap(16.0).padding(18.0).pt(0.0)
            .child(header())
            .child(device_card(s, &p))
            .child(noise_control(s, &p))
            .child(toggles(s, &p))
            .child(popup_previews(&p)))
}

// ---- tray -------------------------------------------------------------------------------------

const DEMOS: [(&str, &str, Demo); 5] = [
    ("demo-case", "Popup demo: case opened", Demo::CaseOpen),
    ("demo-nearby", "Popup demo: AirPods nearby", Demo::Nearby),
    ("demo-max", "Popup demo: AirPods Max nearby", Demo::NearbyMax),
    ("demo-several", "Popup demo: several nearby", Demo::Several),
    ("demo-fail", "Popup demo: connection fails", Demo::Fails),
];

fn tray_menu() -> Vec<TrayItem> {
    let mut items = vec![TrayItem::action("open", "Open wair-pods"), TrayItem::Separator];
    items.extend(DEMOS.iter().map(|(id, title, _)| TrayItem::action(*id, *title)));
    items.extend([TrayItem::Separator, TrayItem::action("quit", "Quit")]);
    items
}

fn show_demo(demo: Demo) {
    if let Some(h) = popup::HANDLE.get() {
        h.update(move |s, tx| popup::start(s, demo, tx));
        h.fade_in(Duration::from_millis(180));
    }
}

fn main() {
    let spec = AppSpec { setup: Some(setup), ..AppSpec::new("wair-pods", (400.0, 880.0), state, view) };
    let mut app = App::new(spec).keep_running();
    let overlay = app.overlay(
        OverlaySpec::new("wair-pods popup", popup::WINDOW, popup::view)
            .options(OverlayOptions {
                display: DisplayTarget::Primary,
                placement: Some(OverlayPlacement::Edge { edge: rune::ScreenEdge::Bottom, margin: 0.0, align: rune::Align::End, inset: 0.0 }),
                // Only the card takes clicks; the transparent rest of the window lets them through.
                input: OverlayInput::Regions,
                keys: KeyPolicy::None,
                prewarm: true,
                ..Default::default()
            })
            .setup(popup::setup)
            .poll(popup::poll)
            .scenes(popup::SCENES),
        popup::PopupState::default(),
    );
    popup::HANDLE.set(overlay).ok();
    let handle = app.handle();
    let opener = handle.clone();
    popup::OPEN_MAIN.set(Box::new(move || opener.open())).ok();
    app.on_ready(move |_| {
        if TRAY.get().is_some() {
            return;
        }
        let icon = TrayIcon::from_png(TRAY_PNG).expect("tray icon");
        let app = handle.clone();
        let tray = Tray::new(TraySpec::new(APP_ID, "wair-pods", icon).tooltip("wair-pods").menu(tray_menu()), move |event| match event {
            TrayEvent::Activate { .. } => app.open(),
            TrayEvent::Menu(id) => match id.as_str() {
                "open" => app.open(),
                "quit" => app.quit(),
                other => {
                    if let Some((_, _, demo)) = DEMOS.iter().find(|(d, _, _)| *d == other) {
                        show_demo(*demo);
                    }
                }
            },
            _ => {}
        });
        if let Err(e) = &tray {
            eprintln!("tray icon not created: {e:?}");
        }
        TRAY.set(Mutex::new(tray.ok())).ok();
        // WAIR_DEMO=demo-nearby (a tray item's id) starts that popup flow at launch.
        if let Some((_, _, demo)) = std::env::var("WAIR_DEMO").ok().and_then(|id| DEMOS.iter().find(|(d, _, _)| *d == id)) {
            show_demo(*demo);
        }
    }).run();
}
