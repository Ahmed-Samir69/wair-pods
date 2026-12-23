//! wair-pods on Rune (phase 3 of docs/rune-rewrite-plan.md).
//!
//! A liquid-glass main window over a soft colour field showing the paired AirPods from the core
//! (`backend`), the nearby popup as a non-activating overlay, and the tray icon. The tray's "Popup
//! demo" items still start each popup flow with simulated data.
//!
//! Until this app replaces the C# one it works on a copy of the profile (`--real-profile` for the
//! real one), so the installed app's settings are never written.
//!
//! Headless checks (debug builds):
//!   wair-pods --snap main.png --at 1 --realtime
//!   wair-pods --window "wair-pods popup" --scene several --snap popup.png --at 1 --realtime
//!   wair-pods --demo --page controls --lang it-IT --snap controls.png --at 1 --realtime
//!   wair-pods --demo --page mixer --size 400x880 --snap mixer.png --at 1 --realtime
//!   wair-pods --demo --page micmodes --mic problem --size 400x880 --snap mic.png --at 1 --realtime
//!   wair-pods --demo --service restart --snap restart.png --at 1 --realtime
//!   wair-pods --demo --page hotkeys --size 400x1400 --snap hotkeys.png --at 1 --realtime

#![forbid(unsafe_code)]
// A windowed app: Windows opens no console for it. Started from a terminal, it writes its log
// lines to that terminal's console (`wair_win::console::attach_parent`).
#![windows_subsystem = "windows"]

mod audio;
mod backend;
mod case_popup;
mod external;
mod heart_overlay;
mod hotkeys;
mod i18n;
mod logging;
mod osd;
mod pages;
mod popup;
mod sounds;
mod tray_glyph;
mod ui;

use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::tok::motion;
use rune::{
    Align, AnimationControl, App, AppHandle, AppSpec, Color, Cx, DisplayTarget, El, Icon, Image, ImageCache, ImageLimits, KeyPolicy, Pixels,
    OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec, ScrollSpec, Shadow, SurfaceFit, TextStyle, Titlebar, Tray, TrayEvent,
    TrayItem, TraySpec, Tx, Waker, col, el, icon, row, text,
};

use backend::{Conn, Core, Pair, Snapshot, Toast};
use i18n::{t, tf};
use popup::Demo;
use ui::{blue, label, surface};
use wair_core::device::{Battery, BatteryStatus, ListeningMode};
use wair_core::settings::Capabilities;

const APP_ID: &str = "org.wair-pods.app";
const TOAST_FOR: Duration = Duration::from_secs(5);
/// Height of the titlebar the window draws itself, in points.
const TITLEBAR: f32 = 48.0;
/// The content's side margins.
const MARGIN: f32 = 16.0;

static MARK: Icon = Icon {
    name: "wair-pods-mark",
    view: 256.0,
    body: concat!(r#"<path d=""#, include_str!("../assets/mark.d"), r#"" fill="currentColor"/>"#),
};

/// Kept alive for the whole run: dropping the tray removes the icon.
static TRAY: OnceLock<Mutex<Option<Tray>>> = OnceLock::new();
/// The tray's icon and tooltip for the last snapshot, and the ones it shows.
static TRAY_WANT: Mutex<Option<(tray_glyph::Glyph, String)>> = Mutex::new(None);
static TRAY_SHOWN: Mutex<Option<(tray_glyph::Glyph, String)>> = Mutex::new(None);

/// The window's pages; each one below home has a back button and its title in the titlebar.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Page {
    Home,
    Controls,
    Hearing,
    Windows,
    Language,
    Legal,
    Pair,
    Mixer,
    MicModes,
    Enhancement,
    Hotkeys,
}

impl Page {
    fn title(self) -> Option<&'static str> {
        match self {
            Page::Home => None,
            Page::Controls => Some("controls.title"),
            Page::Hearing => Some("hearing.title"),
            Page::Windows => Some("windows.title"),
            Page::Language => Some("lang.title"),
            Page::Legal => Some("legal.title"),
            Page::Pair => Some("pair.title"),
            Page::Mixer => Some("mixer.title"),
            Page::MicModes => Some("mic.modes"),
            Page::Enhancement => Some("mic.enhancement"),
            Page::Hotkeys => Some("hotkeys.title"),
        }
    }

    /// Where back goes.
    fn parent(self) -> Page {
        match self {
            Page::Language | Page::Mixer | Page::MicModes | Page::Hotkeys => Page::Windows,
            _ => Page::Home,
        }
    }

    /// Shows the attached pair's live settings, so it needs them.
    fn needs_live(self) -> bool { matches!(self, Page::Controls | Page::Hearing) }
    /// The mic's pages: they need the AirPods' mic through AAP.
    fn needs_aap_mic(self) -> bool { matches!(self, Page::MicModes | Page::Enhancement) }
}

struct State {
    snap: Snapshot,
    page: Page,
    /// The pair the window shows; the attached one whenever that changes.
    selected: Option<u64>,
    toast: Option<(Toast, Instant)>,
    /// The slider being dragged, whose value the snapshots don't have yet.
    slide: Option<pages::Slide>,
    _cache: Option<ImageCache>,
    /// Each art's animation and its view played by `HOME_TURN`, made once (each view takes an atlas slot).
    animations: Vec<(&'static str, Image, Pixels)>,
    /// The restart page asks before restarting.
    restart_confirm: bool,
    /// The Hotkeys page's row recording a shortcut.
    recording: Option<pages::Recording>,
}

fn state() -> State {
    State {
        snap: Snapshot::default(),
        page: Page::Home,
        selected: None,
        toast: None,
        slide: None,
        _cache: None,
        animations: Vec::new(),
        restart_confirm: false,
        recording: None,
    }
}

fn setup(s: &mut State, waker: Waker) {
    // Stream the animations instead of keeping every decoded frame (90 MB eager, under 2 MB streamed).
    let cache = ImageCache::new(waker)
        .with_default_limits(ImageLimits::new().with_stream_animations_over(4 << 20).with_mips(false));
    s.animations = popup::ARTS.iter().map(|(art, bytes)| {
        let img = cache.load(*bytes);
        let turn = img.controlled(&HOME_TURN);
        (*art, img, turn)
    }).collect();
    s._cache = Some(cache);
}

/// A new snapshot from the core.
fn apply(s: &mut State, mut snap: Snapshot) {
    let before = s.selected;
    if let Some(slide) = &s.slide {
        slide.patch(&mut snap);
    }
    if snap.attached.is_some() && snap.attached != s.snap.attached {
        s.selected = snap.attached;
    }
    if !s.selected.is_some_and(|a| snap.pair(a).is_some()) {
        s.selected = snap.attached.or_else(|| snap.pairs.first().map(|p| p.address));
    }
    if s.selected != before {
        turn_home();
    }
    ui::set_theme(&snap.prefs.theme);
    s.snap = snap;
}

fn shown(s: &State) -> Option<&Pair> { s.selected.and_then(|a| s.snap.pair(a)) }

/// Runs `f` with the core, if it started.
fn command(f: impl FnOnce(&Arc<Core>)) {
    if let Some(c) = backend::get() {
        f(c);
    }
}

// ---- main window ------------------------------------------------------------------------------

/// The grouped background behind everything.
fn backdrop(w: f32, h: f32, p: &ui::Pal) -> El { el().key("backdrop").absolute(0.0, 0.0).size(w, h).fill(p.bg) }

/// The home card's animation: one turn, then it rests on its first pose (the loop is seamless), so
/// an open window costs no frames once it was shown.
static HOME_TURN: LazyLock<AnimationControl> = LazyLock::new(|| {
    let c = AnimationControl::new();
    c.set_looping(false);
    c
});

/// Plays the home card's turn again from the start: the window came to the front, the home page
/// came back, or another pair shows.
pub(crate) fn turn_home() {
    HOME_TURN.seek(0.0);
    HOME_TURN.play();
}

fn animation(s: &State, art: &str, w: f32, h: f32) -> El {
    let art = popup::art_of(art);
    let e = el().key(format!("animation-{art}")).size(w, h);
    match s.animations.iter().find(|(a, ..)| *a == art) {
        Some((_, _, turn)) => e.pixels_fit(turn, SurfaceFit::Fit),
        None => e,
    }
}

/// The window's titlebar (`App::titlebar` took Windows' own away): drags the window, and keeps
/// clear of the caption buttons Rune draws at its trailing edge (`trailing` points wide). Below
/// home it holds a back button and the page's title.
fn header(trailing: f32, page: Page, p: &ui::Pal) -> El {
    // Floats over the content, which scrolls under its glass.
    let bar = ui::bar_glass(row().key("header").absolute(0.0, 0.0).w_full().h(TITLEBAR), p)
        .pr(trailing.max(18.0)).gap(10.0).center_y().window_drag();
    match page.title() {
        None => bar.pl(18.0)
            .child(icon(&MARK, 22.0).color(blue()))
            .child(label("wair-pods", 15.0, 620.0, ui::ink().alpha(0.85))),
        Some(title) => bar.pl(8.0)
            .child(row().key("back").size(36.0, 36.0).center().radius(18.0).hover_fill(ui::ink().alpha(0.06))
                .role("button").label(t("common.back"))
                .on_press(move |s: &mut State| {
                    pages::stop_recording(s);
                    s.page = page.parent();
                    if s.page == Page::Home {
                        turn_home();
                    }
                })
                .child(icon(&ui::BACK, 20.0).color(ui::ink().alpha(0.75))))
            .child(label(&t(title), 15.0, 620.0, ui::ink().alpha(0.85))),
    }
}

fn status_text(conn: Conn) -> (String, Color) {
    let (key, dot) = match conn {
        Conn::Connected => ("status.connected", ui::green()),
        Conn::Connecting => ("status.connecting", ui::amber()),
        Conn::Reconnecting => ("status.reconnecting", ui::amber()),
        Conn::NotConnected => ("status.notConnected", ui::ink().alpha(0.3)),
        Conn::Elsewhere => ("status.elsewhere", blue()),
        Conn::AttachFailed => ("status.attachFailed", ui::red()),
    };
    (t(key), dot)
}

/// The levels as the case card shows them (`popup::battery_row`), under the art.
fn batteries(s: &State, d: &Pair, p: &ui::Pal) -> Option<El> {
    let live = s.snap.live.as_ref()?;
    let dev = popup::Device {
        address: d.address,
        name: d.name.clone(),
        art: d.model.art,
        left: popup::bat_of(live.left),
        right: popup::bat_of(live.right),
        case: popup::bat_of(live.case),
        headphone: popup::bat_of(live.headphone),
    };
    let any = [dev.left, dev.right, dev.case, dev.headphone].iter().any(Option::is_some);
    any.then(|| popup::battery_row(&dev, HOME_ART_W, p).py(4.0))
}

/// The home card's art width (2:1, as on the case card); its batteries sit under its two halves.
const HOME_ART_W: f32 = 328.0;

fn device_card(s: &State, d: &Pair, p: &ui::Pal) -> El {
    let (status, dot) = status_text(d.conn);
    let address = d.address;
    let button = match d.conn {
        Conn::Connected => row().key("connect").h(34.0).px(20.0).center().radius(17.0).continuous_corners()
            .fill(ui::fill()).hover_brightness(1.04)
            .role("button").label(t("home.disconnect"))
            .on_press(move |_: &mut State| command(|c| c.disconnect(address)))
            .child(label(&t("home.disconnect"), 15.0, 600.0, blue())),
        Conn::Connecting => row().key("connect").h(34.0).px(20.0).gap(8.0).center().radius(17.0).continuous_corners()
            .fill(ui::fill()).role("button").label(t("popup.cancel"))
            .on_press(move |_: &mut State| command(|c| c.cancel_connect(address)))
            .child(ui::spinner(blue()))
            .child(label(&t("popup.cancel"), 15.0, 600.0, blue())),
        _ => ui::primary("connect", &t("home.connect"), false).w(160.0)
            .on_press(move |_: &mut State| command(|c| c.connect(address))),
    };
    let mut card = col().key("device").w_full().px(16.0).pb(4.0).gap(10.0).items_center()
        .child(animation(s, d.model.art, HOME_ART_W, HOME_ART_W / 2.0))
        .child(label(&d.name, 22.0, 700.0, ui::ink()))
        .child(row().gap(6.0).center_y()
            .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
            .child(label(&status, 13.0, 500.0, p.label2)));
    if d.conn == Conn::Connected {
        card = card.children(batteries(s, d, p));
    }
    card.child(button)
}

const MODES: [(ListeningMode, &str); 4] = [
    (ListeningMode::Off, "nc.off"),
    (ListeningMode::Transparency, "nc.transparency"),
    (ListeningMode::Adaptive, "nc.adaptive"),
    (ListeningMode::NoiseCancellation, "nc.noiseCancellation"),
];

/// `width`: the content's, so the modes span it like the groups below.
fn noise_control(s: &State, width: f32, p: &ui::Pal) -> Option<El> {
    let w = width;
    let live = s.snap.live.as_ref()?;
    if !live.caps.has(Capabilities::LISTENING_MODE) {
        return None;
    }
    let modes: Vec<_> = MODES.iter().copied()
        .filter(|(m, _)| match m {
            ListeningMode::Off => live.caps.has(Capabilities::ALLOW_OFF),
            ListeningMode::Adaptive => live.caps.has(Capabilities::ADAPTIVE),
            _ => true,
        })
        .collect();
    let seg = (w - 8.0) / modes.len() as f32;
    let at = modes.iter().position(|(m, _)| Some(*m) == live.listening_mode);
    let mut track = surface(el().key("modes").size(w, 68.0), 12.0, p);
    if let Some(i) = at {
        // The one tinted control of the view: the mode in use.
        track = track.child(el().key("mode-knob").absolute(4.0 + seg * i as f32, 4.0).size(seg, 60.0).radius(9.0).continuous_corners()
            .fill(blue().alpha(if p.dark { 0.24 } else { 0.12 }))
            .motion(motion::SNAPPY));
    }
    let options = modes.iter().enumerate().map(|(i, &(mode, key))| {
        let on = at == Some(i);
        let name = t(key);
        let tint = if on { blue() } else { ui::ink().alpha(0.7) };
        col().key(format!("mode-{i}")).absolute(4.0 + seg * i as f32, 4.0).size(seg, 60.0).center().gap(4.0)
            .role("radio").label(name.clone()).checked(on)
            .on_press(move |s: &mut State| {
                // Shown at once; the next snapshot has what the AirPods reported.
                if let Some(live) = s.snap.live.as_mut() {
                    live.listening_mode = Some(mode);
                }
                command(move |c| c.command("listening mode", move |session| session.set_listening_mode(mode)));
            })
            .child(icon(mode_icon(mode), 18.0).color(tint))
            .child(label(&name, 11.5, if on { 650.0 } else { 520.0 }, tint)
                .wrap().align(Align::Center).w(seg - 6.0))
    });
    Some(col().key("noise").w_full().gap(7.0)
        .child(label(&t("nc.title"), 13.0, 600.0, p.label2).px(16.0))
        .child(track.children(options)))
}

/// The mode's line icon (the C# app's `icons.tsx`).
fn mode_icon(mode: ListeningMode) -> &'static Icon {
    match mode {
        ListeningMode::Off => &ui::NC_OFF,
        ListeningMode::Transparency => &ui::NC_TRANSPARENCY,
        ListeningMode::Adaptive => &ui::NC_ADAPTIVE,
        _ => &ui::NC_ANC,
    }
}

/// Apple's switch: green when on, the knob riding over a grey track when off.
pub(crate) fn switch(on: bool) -> El {
    el().size(46.0, 28.0).radius(14.0).fill(if on { ui::green() } else { Color::srgb_u8(120, 120, 128).alpha(0.32) })
        .motion(motion::SNAPPY)
        .child(el().size(24.0, 24.0).radius(12.0).fill(Color::WHITE).absolute(if on { 20.0 } else { 2.0 }, 2.0)
            .box_shadow(Shadow::core_animation(0.0, 2.0, 5.0, Color::BLACK.alpha(0.18))).motion(motion::SNAPPY))
}

fn no_pairs(p: &ui::Pal) -> El {
    surface(col().key("empty").w_full().padding(24.0).gap(12.0).items_center(), 22.0, p)
        .child(label(&t("empty.title"), 18.0, 660.0, ui::ink().alpha(0.9)))
        .child(text(t("empty.body"))
            .font(TextStyle::new(13.0, 500.0)).color(ui::ink().alpha(0.6)).wrap().align(Align::Center).w(300.0))
        .child(ui::primary("open-bluetooth", &t("empty.openBluetooth"), false).w(260.0)
            .on_press(|_: &mut State| pages::launch("ms-settings:bluetooth")))
        .child(row().key("to-pair").px(10.0).py(6.0).radius(8.0).hover_fill(ui::ink().alpha(0.05))
            .role("link").label(t("menu.pairNew"))
            .on_press(|s: &mut State| s.page = Page::Pair)
            .child(label(&t("menu.pairNew"), 13.0, 600.0, blue())))
}

fn toast_bar(s: &State) -> Option<El> {
    let (toast, _) = s.toast?;
    let coded = |key: &str, code: Option<&str>| tf(key, &[("code", code.unwrap_or("M0"))]);
    // Only Bluetooth handed back to Windows has an action here: the service tries again.
    let action = (toast == Toast::BluetoothNative).then(|| {
        let words = t("toast.action.tryAgain");
        row().key("toast-action").h(28.0).px(12.0).radius(14.0).center().fill(Color::WHITE.alpha(0.18)).hover_brightness(1.1)
            .role("button").label(words.clone())
            .on_press(|s: &mut State| {
                s.toast = None;
                command(|c| c.retry_bluetooth());
            })
            .child(label(&words, 13.0, 640.0, Color::WHITE))
    });
    let words = match toast {
        Toast::ConnectFailed => t("toast.connectFailed"),
        Toast::ConnectDropped => t("toast.connectDropped"),
        Toast::BluetoothOff => t("toast.bluetoothOff"),
        Toast::DisconnectFailed => t("toast.disconnectFailed"),
        Toast::NoResponse => t("toast.noResponse"),
        Toast::LowLatencyFailed => t("toast.lowLatencyFailed"),
        Toast::MicFailed(code) => coded("toast.micFailed", code),
        Toast::MicModelFailed(code) => coded("toast.micModelFailed", code),
        Toast::MicModeStopped => coded("toast.micModeStopped", Some("M3")),
        Toast::ServiceDown => coded("toast.serviceDown", Some("B1")),
        Toast::RestartToFinish => t("toast.restartToFinish"),
        Toast::BluetoothNative => coded("toast.bluetoothNative", Some("B2")),
        Toast::UpdateFailed(code) => coded("toast.updateFailed", Some(code)),
    };
    Some(row().key("toast").w_full().padding(12.0).gap(10.0).center_y().radius(14.0).continuous_corners().fill(ui::toast_fill())
        .role("status").label(words.clone())
        .child(text(words).font(TextStyle::new(13.0, 560.0)).color(Color::WHITE).wrap().grow(1.0).min_w(0.0))
        .children(action))
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = ui::begin_frame(cx.system_dark());
    let p = ui::pal(dark);
    let (w, h) = cx.window_size();
    // The caption buttons follow the window's theme, which may differ from Windows'.
    cx.caption_color(ui::ink().alpha(0.8));
    // Limited mode (an adapter AAP cannot use): only what Windows and the adverts give.
    let limited = s.snap.limited();
    // Controls and Hearing need the pair's live settings; without them the window goes home, as
    // it does from the mic pages in limited mode.
    let live = shown(s).filter(|d| d.conn == Conn::Connected).and(s.snap.live.as_ref());
    let page = if (s.page.needs_live() && (live.is_none() || limited)) || (limited && s.page.needs_aap_mic()) { Page::Home } else { s.page };
    // The welcome page comes first; only the terms it links to show over it. Then, as the TS
    // `renderPage`, the restart a first install needs.
    let welcome = s.snap.prefs.first_run && page != Page::Legal;
    let service = &s.snap.service;
    let restart = !welcome && service.restart_pending && page != Page::Legal;
    let blocked = welcome || restart;
    // The titlebar spans the whole width; the rest keeps the 18-point margins.
    // Starts under the floating bar and scrolls beneath it.
    let mut content = col().key(format!("content-{page:?}")).w_full().gap(22.0).padding(MARGIN).pt(TITLEBAR + 4.0).pb(24.0);
    match (page, shown(s), live) {
        _ if welcome => content = content.children(pages::first_run(&s.snap.prefs, &p)),
        _ if restart => content = content.children(pages::restart_needed(s.restart_confirm, &p)),
        (Page::Pair, ..) => content = content.children(pages::pair_guide(&p)),
        (Page::Controls, d, Some(live)) => content = content.children(pages::controls(live, d, &p)),
        (Page::Hearing, _, Some(live)) => content = content.children(pages::hearing(live, &p)),
        (Page::Windows, d, _) => content = content.children(pages::windows(d, &s.snap.prefs, &s.snap.service, &p)),
        (Page::Hotkeys, ..) => content = content.children(pages::hotkeys(&s.snap.prefs, &s.snap.pairs, limited, s.recording, &p)),
        (Page::Language, ..) => content = content.children(pages::language(&s.snap.prefs, &p)),
        (Page::Legal, ..) => content = content.children(pages::legal(&p)),
        (Page::Mixer, ..) => content = content.children(pages::mixer(&s.snap.mixer, &p)),
        (Page::MicModes, d, _) => content = content.children(pages::mic_modes(&s.snap.mic, d, &p)),
        (Page::Enhancement, ..) => content = content.children(pages::enhancement(&s.snap.mic, &p)),
        (_, Some(d), _) => {
            content = content.children(limited.then(|| pages::limited_note(&p))).children(pages::update_note(service, &p))
                .children(pages::pair_picker(&s.snap.pairs, d.address, &p)).child(device_card(s, d, &p));
            if let Some(live) = live.filter(|_| !limited) {
                let max = popup::art_of(d.model.art) == "max";
                content = content
                    .children(noise_control(s, w - 2.0 * MARGIN, &p))
                    .children(pages::mic(d, live, &s.snap.mic, &p))
                    .children(pages::features(live, max, &p));
            }
            content = content.children(pages::more(live.filter(|_| !limited), limited, &p));
        }
        (_, None, _) => {
            content = content.children(limited.then(|| pages::limited_note(&p))).children(pages::update_note(service, &p))
                .child(no_pairs(&p)).children(pages::more(None, limited, &p));
        }
    }
    if page == Page::Home && !blocked {
        content = content.child(pages::legal_foot());
    }
    let scroller = col().key("scroller").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(content);
    el().key("root").w_full().h_full()
        .on_window_focus(|_: &mut State, focused, tx| {
            // In the background no animation advances (none costs frames there).
            tx.set_animated_images_paused(!focused);
            if focused {
                turn_home();
            }
        })
        .child(backdrop(w, h, &p))
        .child(col().w_full().h_full()
            .child(scroller)
            .children(toast_bar(s).map(|t| row().w_full().px(16.0).pb(16.0).child(t))))
        .child(header(cx.chrome_insets().trailing, if blocked { Page::Home } else { page }, &p))
}

/// `--demo`: a connected AirPods Pro 3 with every setting, to look at the screens without a
/// pair; `--page controls` (or hearing, windows, language, legal, pair, mixer, micmodes,
/// enhancement) opens that page, `--no-mixer` shows the Mixer page with no endpoints and its
/// engine off, `--mic <status>` (notActive, starting, live, problem) the mic's status, with a
/// model loading while starting.
fn demo_state() -> State {
    use backend::Live;
    use wair_core::settings::{MicSide, StemModes};
    let bat = |pct, charging| Battery {
        percent: Some(pct),
        status: if charging { BatteryStatus::Charging } else { BatteryStatus::Discharging },
    };
    let model = wair_core::models::from_proximity_id(0x2027).unwrap_or(&wair_core::models::UNKNOWN);
    let address = 0x0011_2233_4455;
    let snap = Snapshot {
        pairs: vec![Pair {
            address,
            name: "AirPods Pro".into(),
            model,
            conn: Conn::Connected,
            hands_free_off: true,
            stereo_mic: true,
            low_latency: true,
            duck_percent: wair_core::settings::DEFAULT_DUCK_PERCENT,
            low_latency_mic: true,
            mic_mode: wair_core::settings::MicMode::VoiceIsolation,
            hd_voice: false,
        }],
        mic: demo_mic(),
        mixer: demo_mixer(),
        prefs: backend::Prefs { case_popup: true, connect_on_open: false, heart_overlay: Default::default(), language: "system".into(), startup: false, first_run: false, theme: theme_arg(), hotkeys: Default::default() },
        attached: Some(address),
        live: Some(Live {
            caps: model.capabilities,
            listening_mode: Some(ListeningMode::Adaptive),
            left: bat(85, false),
            right: bat(90, false),
            case: bat(65, true),
            headphone: Battery::default(),
            buds_in_case: false,
            left_in_ear: Some(true),
            right_in_ear: Some(true),
            heart_rate: Some(72),
            heart_rate_on: true,
            ear_detection: Some(true),
            conversation_awareness: Some(true),
            personalized_volume: Some(false),
            one_bud_anc: Some(false),
            allow_off: Some(true),
            mic_side: Some(MicSide::Automatic),
            press_speed: Some(0),
            hold_duration: Some(1),
            tone_volume: Some(70),
            stem_modes: Some(StemModes::DEFAULT.0 | StemModes::ADAPTIVE),
            hearing_aid_enrolled: Some(true),
            hearing_aid_enabled: false,
            media_assist_media: Some(true),
            media_assist_calls: Some(false),
        }),
        ..Snapshot::default()
    };
    let args: Vec<String> = std::env::args().collect();
    let page = match args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1)).map(String::as_str) {
        Some("controls") => Page::Controls,
        Some("hearing") => Page::Hearing,
        Some("windows") => Page::Windows,
        Some("language") => Page::Language,
        Some("legal") => Page::Legal,
        Some("pair") => Page::Pair,
        Some("mixer") => Page::Mixer,
        Some("micmodes") => Page::MicModes,
        Some("enhancement") => Page::Enhancement,
        Some("hotkeys") => Page::Hotkeys,
        _ => Page::Home,
    };
    let mut s = State { page, ..state_from(snap) };
    s.snap.prefs.first_run = args.iter().any(|a| a == "--first-run");
    // The heart-rate overlay switched on: its settings, and the overlay itself once one changes.
    s.snap.prefs.heart_overlay.enabled = args.iter().any(|a| a == "--heart");
    if args.iter().any(|a| a == "--two-pairs") {
        let max = wair_core::models::from_proximity_id(0x200A).unwrap_or(&wair_core::models::UNKNOWN);
        s.snap.pairs.push(Pair {
            address: 0x0066_7788_99AA,
            name: "AirPods Max".into(),
            model: max,
            conn: Conn::NotConnected,
            hands_free_off: false,
            stereo_mic: false,
            low_latency: false,
            duck_percent: wair_core::settings::DEFAULT_DUCK_PERCENT,
            low_latency_mic: false,
            mic_mode: wair_core::settings::MicMode::Standard,
            hd_voice: true,
        });
    }
    if args.iter().any(|a| a == "--no-pairs") {
        s.snap.pairs.clear();
        s.snap.live = None;
        s.selected = None;
    }
    // The Mixer page when Windows lists no endpoints and the engine did not start.
    if args.iter().any(|a| a == "--no-mixer") {
        s.snap.mixer = backend::MixerView { enabled: true, ..Default::default() };
    }
    demo_service(&mut s, args.iter().position(|a| a == "--service").and_then(|i| args.get(i + 1)).map(String::as_str));
    // A shortcut of every kind on the Hotkeys page.
    if s.page == Page::Hotkeys {
        use wair_core::settings::Shortcut;
        let key = |vk, mods| Shortcut { vk, mods };
        let bindings = [
            ("noise.cycle", key(0x4E, hotkeys::WIN | hotkeys::ALT)),
            ("noise.off", key(0x30, hotkeys::CTRL | hotkeys::ALT)),
            ("mic.cycle", key(0x56, hotkeys::WIN | hotkeys::ALT)),
            ("lowLatencyMic.on", key(0x4C, hotkeys::WIN | hotkeys::ALT)),
            ("lowLatencyMic.off", key(0x4C, hotkeys::WIN | hotkeys::ALT)),
            ("conversation.on", key(0x4E, hotkeys::WIN | hotkeys::ALT)),
            ("window.toggle", key(0x7C, 0)),
        ];
        s.snap.prefs.hotkeys.bindings = Some(bindings.iter().map(|(a, k)| (a.to_string(), *k)).collect());
        if args.iter().any(|a| a == "--recording") {
            s.recording = Some(pages::Recording { action: "mic.standard", held: hotkeys::CTRL, needs_modifier: true });
        }
    }
    s.toast = match args.iter().position(|a| a == "--toast").and_then(|i| args.get(i + 1)).map(String::as_str) {
        Some("native") => Some((Toast::BluetoothNative, Instant::now())),
        Some("update") => Some((Toast::UpdateFailed("D2"), Instant::now())),
        Some("down") => Some((Toast::ServiceDown, Instant::now())),
        _ => None,
    };
    s
}

/// `--service <state>`: restart (a first install waits for Windows to restart), confirm (its
/// question), unsupported (B3: limited mode, with the levels in the clear's 10 % steps), update (a
/// version available), downloading, ready, uptodate.
fn demo_service(s: &mut State, which: Option<&str>) {
    use wair_win::service_status::{State as Service, UpdateStatus};
    let svc = &mut s.snap.service;
    svc.state = Some(Service::Running);
    svc.update.installed = env!("CARGO_PKG_VERSION").into();
    svc.update.checked = true;
    let available = |svc: &mut backend::ServiceView, status| {
        svc.update.available = "1.4.0".into();
        svc.update.status = status;
    };
    match which {
        Some("restart") => svc.restart_pending = true,
        Some("confirm") => {
            svc.restart_pending = true;
            s.restart_confirm = true;
        }
        Some("unsupported") => {
            svc.state = Some(Service::Unsupported);
            svc.detail = "not-usb".into();
            if let Some(live) = s.snap.live.as_mut() {
                let tens = |b: Battery| Battery { percent: b.percent.map(|p| p / 10 * 10), ..b };
                *live = backend::Live {
                    left: tens(live.left),
                    right: tens(live.right),
                    case: tens(live.case),
                    headphone: tens(live.headphone),
                    buds_in_case: live.buds_in_case,
                    ..backend::Live::default()
                };
            }
        }
        Some("update") => available(svc, UpdateStatus::Idle),
        Some("downloading") => available(svc, UpdateStatus::Downloading),
        Some("ready") => available(svc, UpdateStatus::Ready),
        _ => {}
    }
}

/// The demo's mic: Voice Isolation picked with its 4-thread model, the Apple-inspired enhancement,
/// and the status `--mic` names (live by default).
fn demo_mic() -> backend::MicView {
    use wair_audio::pipeline::MicStatus;
    use wair_core::settings::{MicConfig, MicMode};
    let args: Vec<String> = std::env::args().collect();
    let status = match args.iter().position(|a| a == "--mic").and_then(|i| args.get(i + 1)).map(String::as_str) {
        Some("notActive") => MicStatus::NotActive,
        Some("starting") => MicStatus::Starting,
        Some("problem") => MicStatus::Problem,
        _ => MicStatus::Live,
    };
    let mut config = MicConfig::default();
    config.models.insert(MicMode::VoiceIsolation, "dpdfnet8-t4".into());
    config.enhancement = Some("appleInspired".into());
    let loading = (status == MicStatus::Starting).then(|| "dpdfnet8-t4".to_string());
    backend::MicView {
        status,
        fault: (status == MicStatus::Problem).then_some("M5"),
        config,
        loading: audio::MicLoading { mode: loading, enhancement: None },
    }
}

/// The demo's Mixer page: a few inputs and outputs, two of them ticked, one disabled and two
/// unplugged.
fn demo_mixer() -> backend::MixerView {
    use wair_audio::mixer::MixerState;
    let item = |id: &str, name: &str, input: bool, state: MixerState, on: bool, volume: i32| backend::MixerItem {
        id: id.into(),
        name: name.into(),
        input,
        state,
        on,
        volume,
    };
    backend::MixerView {
        available: true,
        enabled: true,
        hide_disconnected: false,
        hide_disabled: false,
        devices: vec![
            item("in-usb", "Microphone (USB Audio Device)", true, MixerState::Active, true, 80),
            item("in-wair", "wair-pods Microphone", true, MixerState::Active, false, 100),
            item("in-line", "Line In (Realtek Audio)", true, MixerState::Unplugged, false, 100),
            item("in-mix", "Stereo Mix (Realtek Audio)", true, MixerState::Disabled, false, 100),
            item("out-usb", "Headphones (USB DAC)", false, MixerState::Active, false, 100),
            item("out-speakers", "Speakers (Realtek Audio)", false, MixerState::Active, true, 45),
            item("out-hdmi", "Monitor (HDMI Audio)", false, MixerState::Unplugged, false, 100),
        ],
    }
}

fn state_from(snap: Snapshot) -> State {
    let mut s = state();
    apply(&mut s, snap);
    s
}

/// Clears the toast once its time is up.
fn poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    match s.toast {
        Some((_, at)) if at.elapsed() >= TOAST_FOR => {
            s.toast = None;
            true
        }
        Some((_, at)) => {
            tx.wake_after(TOAST_FOR.saturating_sub(at.elapsed()));
            false
        }
        None => false,
    }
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
    let mut items = vec![TrayItem::action("open", t("tray.open")), TrayItem::Separator];
    // The popup demos are for looking at the popups without a pair: `--demo` only.
    if std::env::args().any(|a| a == "--demo") {
        items.extend(DEMOS.iter().map(|(id, title, _)| TrayItem::action(*id, *title)));
        items.push(TrayItem::Separator);
    }
    items.extend([
        TrayItem::Check { id: "startup".into(), label: t("tray.startup"), enabled: true, checked: wair_win::startup::is_enabled() },
        TrayItem::Separator,
        TrayItem::action("quit", t("tray.quit")),
    ]);
    items
}

/// Rebuilds the tray menu: its words follow the language, and its check the startup setting.
pub(crate) fn refresh_tray() {
    let Some(tray) = TRAY.get() else { return };
    if let Some(tray) = tray.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        tray.set_menu(tray_menu());
    }
}

/// The glyph with no pair attached, for the tray's first frame.
fn idle_glyph() -> tray_glyph::Glyph {
    tray_glyph::Glyph {
        light: wair_win::theme::taskbar_uses_light(),
        connected: false,
        level: None,
        charging: false,
        mic: false,
    }
}

/// The battery in the tray follows each snapshot.
fn tray_follow(snap: &backend::Snapshot) {
    let look = tray_glyph::for_snapshot(snap, wair_win::theme::taskbar_uses_light());
    *TRAY_WANT.lock().unwrap_or_else(|e| e.into_inner()) = Some(look);
    show_tray_look();
}

/// Draws the icon again only when its glyph changed.
fn show_tray_look() {
    let Some(tray) = TRAY.get() else { return };
    let tray = tray.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tray) = tray.as_ref() else { return };
    let Some(want) = TRAY_WANT.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
    let mut shown = TRAY_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    if shown.as_ref().map(|s| s.0) != Some(want.0)
        && let Err(e) = tray.set_icon(tray_glyph::icon(want.0))
    {
        log::warn!("tray icon not updated: {e:?}");
    }
    if shown.as_ref().map(|s| &s.1) != Some(&want.1) {
        tray.set_tooltip(want.1.clone());
    }
    *shown = Some(want);
}

fn show_demo(demo: Demo) {
    if let Some(h) = popup::HANDLE.get() {
        h.update(move |s, tx| popup::start(s, demo, tx));
        h.fade_in(Duration::from_millis(180));
    }
}

// ---- core -------------------------------------------------------------------------------------

/// Starts the core and feeds its snapshots and failures to the windows.
/// `--lang <code>` picks the interface language over the settings' one.
fn lang_arg() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == "--lang").and_then(|i| args.get(i + 1).cloned())
}

/// `--theme light|dark|auto` for the demo.
fn theme_arg() -> String {
    let args: Vec<String> = std::env::args().collect();
    let theme = args.iter().position(|a| a == "--theme").and_then(|i| args.get(i + 1).cloned()).unwrap_or_else(|| "auto".into());
    ui::set_theme(&theme);
    theme
}

fn start_backend(main: AppHandle<State>) {
    let language = backend::start();
    i18n::init(&lang_arg().or_else(|| language.as_ref().ok().cloned()).unwrap_or_else(|| "system".into()));
    if let Err(e) = language {
        log::error!("core not started: {e}");
        return;
    }
    let Some(core) = backend::get() else { return };
    let m = main.clone();
    core.subscribe(move |snap| {
        let snap = snap.clone();
        m.update(move |s, _| apply(s, snap));
    });
    core.subscribe(popup::live);
    core.subscribe(tray_follow);
    core.subscribe(hotkeys::track);
    core.subscribe(external::follow);
    core.subscribe(heart_overlay::follow);
    let quit = main.clone();
    core.on_exit(move || quit.quit());
    core.on_toast(move |t, _| {
        main.update(move |s, tx| {
            s.toast = Some((t, Instant::now()));
            tx.wake_after(TOAST_FOR);
        });
    });
}

fn main() {
    wair_win::console::attach_parent();
    logging::init();
    // Title bar, taskbar and Alt+Tab icon of every window opened from here on.
    if let Err(e) = rune::set_app_icon(include_bytes!("../assets/app-icon-256.png").as_slice()) {
        log::warn!("app icon: {e}");
    }
    // Setup's "Start wair-pods when I sign in": register and end at once, with no UI.
    if std::env::args().any(|a| a == "--register-startup") {
        if let Err(e) = wair_win::startup::set_enabled(true) {
            log::warn!("startup: {e}");
        }
        return;
    }
    let demo = std::env::args().any(|a| a == "--demo");
    let headless = std::env::args().any(|a| a == "--snap" || a == "--scene");
    // Started with Windows: the tray only, no window.
    let startup = std::env::args().any(|a| a == "--startup");
    // One running app: a second launch hands its arguments to this one and ends.
    if !demo && !headless && !rune::single_instance(APP_ID) {
        log::info!("another wair-pods runs; arguments handed to it");
        return;
    }
    if !demo && !headless {
        match wair_win::startup::adopt_legacy() {
            Ok(true) => log::info!("startup: the C# app's Run value moved to wair-pods"),
            Ok(false) => {}
            Err(e) => log::warn!("startup: the C# app's Run value not moved: {e}"),
        }
    }
    let make: fn() -> State = if demo { demo_state } else { state };
    let spec = AppSpec { setup: Some(setup), poll: Some(poll), ..AppSpec::new("wair-pods", (400.0, 880.0), make, view) };
    let mut app = App::new(spec)
        .titlebar(Titlebar::new(TITLEBAR))
        // The Hotkeys page shows the modifiers held while it records.
        .modifier_keys()
        .keep_running()
        // In the tray the app holds no GPU device, window or renderer (about 90 MB with them).
        .release_gpu_when_closed()
        .on_open_args(|_, launch, _| {
            let args: Vec<String> = launch.args().iter().map(|a| a.to_string_lossy().into_owned()).collect();
            log::info!("second launch: {} argument(s)", args.len());
            // A background launch never surfaces the window of the running app.
            if args.iter().any(|a| a == "--startup") {
                return;
            }
            match external::listening_mode_action(&args) {
                Some(action) => hotkeys::run_action(action),
                // A plain second launch opens the window, as the tray icon does.
                None => {
                    if let Some(open) = popup::OPEN_MAIN.get() {
                        open();
                    }
                }
            }
        });
    if startup && !demo && !headless {
        app = app.windowless();
    }
    let overlay = app.overlay(
        OverlaySpec::new("wair-pods popup", popup::WINDOW, popup::view)
            .options(OverlayOptions {
                display: DisplayTarget::Primary,
                placement: Some(OverlayPlacement::Edge { edge: rune::ScreenEdge::Bottom, margin: 0.0, align: Align::End, inset: 0.0 }),
                // Only the card takes clicks; the transparent rest of the window lets them through.
                input: OverlayInput::Regions,
                keys: KeyPolicy::None,
                // Not made ahead: a prewarmed overlay keeps a GPU device for good (about 40 MB in the
                // tray). Its first show after five idle minutes makes one, about 0.3 s.
                prewarm: false,
                ..Default::default()
            })
            .setup(popup::setup)
            .poll(popup::poll)
            .scenes(popup::SCENES)
            .release_gpu_when_hidden(),
        popup::PopupState::default(),
    );
    popup::HANDLE.set(overlay).ok();
    let osd_overlay = app.overlay(
        OverlaySpec::new("wair-pods osd", osd::WINDOW, osd::view)
            .options(OverlayOptions {
                display: DisplayTarget::Primary,
                placement: Some(OverlayPlacement::Edge { edge: rune::ScreenEdge::Bottom, margin: 0.0, align: Align::Center, inset: 0.0 }),
                // It never takes clicks, keys or focus.
                input: OverlayInput::None,
                keys: KeyPolicy::None,
                prewarm: false,
                ..Default::default()
            })
            .poll(osd::poll)
            .scenes(osd::SCENES)
            .release_gpu_when_hidden(),
        osd::OsdState::default(),
    );
    osd::HANDLE.set(osd_overlay).ok();
    let heart = app.overlay(
        OverlaySpec::new("wair-pods heart", heart_overlay::WINDOW, heart_overlay::view)
            .options(OverlayOptions {
                display: DisplayTarget::Primary,
                placement: Some(OverlayPlacement::Edge { edge: rune::ScreenEdge::Top, margin: heart_overlay::MARGIN, align: Align::End, inset: heart_overlay::MARGIN }),
                // Click-through over games, except while it is being moved; never keys or focus.
                input: OverlayInput::None,
                keys: KeyPolicy::None,
                prewarm: false,
                ..Default::default()
            })
            .poll(heart_overlay::poll)
            .scenes(heart_overlay::SCENES)
            .release_gpu_when_hidden(),
        heart_overlay::HeartState::default(),
    );
    heart_overlay::HANDLE.set(heart).ok();
    let handle = app.handle();
    let opener = handle.clone();
    popup::OPEN_MAIN.set(Box::new(move || opener.open())).ok();
    // Headless snapshots and scenes run without the core, unless asked for with --live.
    if !demo && (std::env::args().any(|a| a == "--live") || !std::env::args().any(|a| a == "--snap" || a == "--scene")) {
        start_backend(handle.clone());
    } else {
        i18n::init(&lang_arg().unwrap_or_else(|| "system".into()));
    }
    app.on_ready(move |_| {
        if TRAY.get().is_some() {
            return;
        }
        let icon = tray_glyph::icon(idle_glyph());
        let app = handle.clone();
        let hotkey_main = handle.clone();
        let tray = Tray::new(TraySpec::new(APP_ID, "wair-pods", icon).tooltip("wair-pods").menu(tray_menu()), move |event| match event {
            TrayEvent::Activate { .. } => app.open(),
            TrayEvent::Menu(id) => match id.as_str() {
                "open" => app.open(),
                "startup" => {
                    let on = !wair_win::startup::is_enabled();
                    if let Err(e) = wair_win::startup::set_enabled(on) {
                        log::warn!("startup {on}: {e}");
                    }
                    refresh_tray();
                    command(|c| c.mark());
                }
                "quit" => {
                    command(|c| c.stop());
                    app.quit();
                }
                other => {
                    if let Some((_, _, demo)) = DEMOS.iter().find(|(d, _, _)| *d == other) {
                        show_demo(*demo);
                    }
                }
            },
            _ => {}
        });
        if let Err(e) = &tray {
            log::warn!("tray icon not created: {e:?}");
        }
        TRAY.set(Mutex::new(tray.ok())).ok();
        if demo {
            tray_follow(&demo_state().snap);
        }
        show_tray_look();
        let hotkeys = backend::get().map(|c| c.profile().lock().settings.hotkeys.clone()).unwrap_or_default();
        hotkeys::apply(&hotkey_main, &hotkeys);
        // WAIR_DEMO=demo-nearby (a tray item's id) starts that popup flow at launch.
        if let Some((_, _, demo)) = std::env::var("WAIR_DEMO").ok().and_then(|id| DEMOS.iter().find(|(d, _, _)| *d == id)) {
            show_demo(*demo);
        }
    }).run();
}
