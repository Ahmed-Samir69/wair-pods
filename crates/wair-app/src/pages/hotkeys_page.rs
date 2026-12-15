//! The Hotkeys page (`hotkeys.tsx`): one row per action, grouped by setting. Pressing a row's
//! field records a shortcut (Esc cancels, Backspace or Delete clears); every hotkey is let go
//! meanwhile so the keys reach the page. A group or row shows when one of the pairs has the
//! feature, or when it already has a shortcut.

use std::collections::BTreeMap;

use rune::{El, Key, KeyEvent, Mods, PhysicalKeyCode, TextStyle, Tx, col, el, icon, row, text};
use wair_core::settings::{Capabilities, HotkeyConfig, Shortcut};

use super::{foot, group_with, switch_row, texts};
use crate::backend::{Pair, Prefs};
use crate::hotkeys::{self, ALT, CTRL, SHIFT, Status, WIN};
use crate::i18n::{list, t, tf};
use crate::ui::{self, Pal, blue, label, surface};
use crate::{State, command};

/// The row recording a shortcut, and what it saw so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recording {
    pub action: &'static str,
    /// Modifiers held, shown before the main key comes.
    pub held: i32,
    /// The last key pressed needs Ctrl, Alt or Win.
    pub needs_modifier: bool,
}

struct RowDef {
    action: &'static str,
    title: &'static str,
    desc: Option<&'static str>,
    icon: Option<&'static rune::Icon>,
    cap: Option<u32>,
}

struct GroupDef {
    title: &'static str,
    cap: Option<u32>,
    foot: Option<&'static str>,
    rows: Vec<RowDef>,
}

const fn action(action: &'static str, title: &'static str, icon: Option<&'static rune::Icon>) -> RowDef {
    RowDef { action, title, desc: None, icon, cap: None }
}

fn toggle(title: &'static str, on: &'static str, off: &'static str, cap: Option<u32>, foot: Option<&'static str>) -> GroupDef {
    GroupDef { title, cap, foot, rows: vec![action(on, "hotkeys.on", None), action(off, "hotkeys.off", None)] }
}

fn groups() -> Vec<GroupDef> {
    vec![
        GroupDef {
            title: "hotkeys.connection",
            cap: None,
            foot: None,
            rows: vec![action("connection.on", "home.connect", None), action("connection.off", "home.disconnect", None)],
        },
        GroupDef {
            title: "nc.title",
            cap: Some(Capabilities::LISTENING_MODE),
            foot: Some("hotkeys.againFoot"),
            rows: vec![
                RowDef { desc: Some("hotkeys.nextNoiseDesc"), ..action("noise.cycle", "hotkeys.next", Some(&ui::CYCLE)) },
                action("noise.off", "nc.off", Some(&ui::NC_OFF)),
                action("noise.transparency", "nc.transparency", Some(&ui::NC_TRANSPARENCY)),
                RowDef { cap: Some(Capabilities::ADAPTIVE), ..action("noise.adaptive", "nc.adaptive", Some(&ui::NC_ADAPTIVE)) },
                action("noise.noiseCancellation", "nc.noiseCancellation", Some(&ui::NC_ANC)),
            ],
        },
        GroupDef {
            title: "mic.mode",
            cap: None,
            foot: Some("hotkeys.againFoot"),
            rows: vec![
                RowDef { desc: Some("hotkeys.nextMicDesc"), ..action("mic.cycle", "hotkeys.next", Some(&ui::CYCLE)) },
                action("mic.standard", "mic.standard", Some(&ui::MIC)),
                action("mic.voiceIsolation", "mic.voiceIsolation", Some(&ui::MIC_VOICE)),
                action("mic.wideSpectrum", "mic.wideSpectrum", Some(&ui::MIC_WIDE)),
            ],
        },
        toggle("mixer.title", "mixer.on", "mixer.off", None, None),
        toggle("windows.latency", "lowLatency.on", "lowLatency.off", None, None),
        toggle("windows.latencyMic", "lowLatencyMic.on", "lowLatencyMic.off", None, None),
        toggle("hotkeys.handsFree", "handsFree.on", "handsFree.off", None, None),
        toggle("features.conversation", "conversation.on", "conversation.off", Some(Capabilities::CONVERSATION_AWARENESS), None),
        toggle("features.hearingAid", "hearingAid.on", "hearingAid.off", Some(Capabilities::HEARING_AID), None),
        toggle("hearing.mediaAssist", "mediaAssist.on", "mediaAssist.off", Some(Capabilities::MEDIA_ASSIST), Some("hotkeys.mediaAssistFoot")),
        GroupDef { title: "app.name", cap: None, foot: None, rows: vec![action("window.toggle", "hotkeys.window", Some(&ui::WINDOW))] },
    ]
}

/// "Noise control: Off", for the messages.
fn action_name(action: &str) -> String {
    for g in groups() {
        if let Some(r) = g.rows.iter().find(|r| r.action == action) {
            return tf("hotkeys.actionName", &[("group", &t(g.title)), ("action", &t(r.title))]);
        }
    }
    action.to_string()
}

fn names(actions: &[&str]) -> String { list(&actions.iter().map(|a| action_name(a)).collect::<Vec<_>>()) }

/// Same setting, or noise control with a mic mode (the AirPods' chime would hide the mic mode's sound).
fn clash(a: &str, b: &str) -> bool { a == b || matches!((a, b), ("noise", "mic") | ("mic", "noise")) }

// ---- keycaps ----------------------------------------------------------------------------------

/// The main key's cap; `None` for keys a hotkey can't use (modifiers, Esc, media keys and the like).
fn key_cap(vk: i32) -> Option<String> {
    let named = |key: &str| Some(t(key));
    match vk {
        0x30..=0x39 | 0x41..=0x5A => Some(char::from(vk as u8).to_string()),
        0x60..=0x69 => Some(tf("key.num", &[("key", &(vk - 0x60).to_string())])),
        0x6A => Some(tf("key.num", &[("key", "*")])),
        0x6B => Some(tf("key.num", &[("key", "+")])),
        0x6D => Some(tf("key.num", &[("key", "-")])),
        0x6E => Some(tf("key.num", &[("key", ".")])),
        0x6F => Some(tf("key.num", &[("key", "/")])),
        0x70..=0x87 => Some(format!("F{}", vk - 0x6F)),
        0x08 => named("key.backspace"),
        0x09 => named("key.tab"),
        0x0D => named("key.enter"),
        0x13 => named("key.pause"),
        0x20 => named("key.space"),
        0x21 => named("key.pageUp"),
        0x22 => named("key.pageDown"),
        0x23 => named("key.end"),
        0x24 => named("key.home"),
        0x25 => Some("←".into()),
        0x26 => Some("↑".into()),
        0x27 => Some("→".into()),
        0x28 => Some("↓".into()),
        0x2D => named("key.insert"),
        0x2E => named("key.delete"),
        // Punctuation keys show what they type in the active layout, as the C# host reported it;
        // the US layout's characters where the layout types none.
        0xBA..=0xC0 | 0xDB..=0xDF | 0xE2 => wair_win::keyboard::key_char(vk).map(String::from).or_else(|| us_punctuation(vk).map(String::from)),
        _ => None,
    }
}

/// The US layout's character for a punctuation key.
fn us_punctuation(vk: i32) -> Option<&'static str> {
    Some(match vk {
        0xBA => ";",
        0xBB => "=",
        0xBC => ",",
        0xBD => "-",
        0xBE => ".",
        0xBF => "/",
        0xC0 => "`",
        0xDB => "[",
        0xDC => "\\",
        0xDD => "]",
        0xDE => "'",
        0xE2 => "<",
        _ => return None,
    })
}

/// Modifier caps in Windows' order: Win, Ctrl, Alt, Shift.
fn mod_caps(mods: i32) -> Vec<String> {
    [(WIN, "key.win"), (CTRL, "key.ctrl"), (ALT, "key.alt"), (SHIFT, "key.shift")]
        .into_iter()
        .filter(|(bit, _)| mods & bit != 0)
        .map(|(_, key)| t(key))
        .collect()
}

fn keycap(words: &str, p: &Pal) -> El {
    let cap = row().h(22.0).px(7.0).gap(4.0).radius(5.0).continuous_corners().center()
        .fill(p.cell).border(0.5, ui::ink().alpha(0.16))
        .box_shadow(rune::Shadow::core_animation(0.0, 1.0, 0.0, ui::ink().alpha(0.12)));
    // The Windows key shows its logo alone, as on the keyboard.
    if words == t("key.win") {
        return cap.w(28.0).px(0.0).role("img").label(words).child(icon(&ui::WIN_KEY, 11.0).color(ui::ink().alpha(0.75)));
    }
    cap.child(label(words, 12.0, 600.0, ui::ink().alpha(0.8)))
}

// ---- recording --------------------------------------------------------------------------------

fn mods_of(m: Mods) -> i32 {
    (if m.alt { ALT } else { 0 }) | (if m.ctrl { CTRL } else { 0 }) | (if m.shift { SHIFT } else { 0 }) | (if m.logo { WIN } else { 0 })
}

/// The virtual-key code RegisterHotKey takes, in the active layout: letters and digits as the layout
/// types them, punctuation by where the key sits.
fn vk_of(key: &Key, tx: &Tx) -> Option<i32> {
    if let Some(c) = tx.key_base().filter(char::is_ascii_alphanumeric) {
        return Some(c.to_ascii_uppercase() as i32);
    }
    match key {
        Key::Function(n @ 1..=24) => return Some(0x6F + i32::from(*n)),
        Key::Enter => return Some(0x0D),
        Key::Backspace => return Some(0x08),
        Key::Delete => return Some(0x2E),
        Key::Insert => return Some(0x2D),
        Key::Home => return Some(0x24),
        Key::End => return Some(0x23),
        Key::PageUp => return Some(0x21),
        Key::PageDown => return Some(0x22),
        Key::Left => return Some(0x25),
        Key::Up => return Some(0x26),
        Key::Right => return Some(0x27),
        Key::Down => return Some(0x28),
        Key::Pause => return Some(0x13),
        Key::Escape => return Some(0x1B),
        Key::Tab => return Some(0x09),
        _ => {}
    }
    use PhysicalKeyCode as K;
    let vk = match tx.physical_key()? {
        K::Space => 0x20,
        K::Numpad0 => 0x60,
        K::Numpad1 => 0x61,
        K::Numpad2 => 0x62,
        K::Numpad3 => 0x63,
        K::Numpad4 => 0x64,
        K::Numpad5 => 0x65,
        K::Numpad6 => 0x66,
        K::Numpad7 => 0x67,
        K::Numpad8 => 0x68,
        K::Numpad9 => 0x69,
        K::NumpadMultiply => 0x6A,
        K::NumpadAdd => 0x6B,
        K::NumpadSubtract => 0x6D,
        K::NumpadDecimal => 0x6E,
        K::NumpadDivide => 0x6F,
        // Punctuation: the layout's virtual key for the key's place (scan code), which is what
        // RegisterHotKey and the C# app's settings use.
        K::Semicolon => return wair_win::keyboard::virtual_key(0x27),
        K::Equal => return wair_win::keyboard::virtual_key(0x0D),
        K::Comma => return wair_win::keyboard::virtual_key(0x33),
        K::Minus => return wair_win::keyboard::virtual_key(0x0C),
        K::Period => return wair_win::keyboard::virtual_key(0x34),
        K::Slash => return wair_win::keyboard::virtual_key(0x35),
        K::Backquote => return wair_win::keyboard::virtual_key(0x29),
        K::BracketLeft => return wair_win::keyboard::virtual_key(0x1A),
        K::Backslash => return wair_win::keyboard::virtual_key(0x2B),
        K::BracketRight => return wair_win::keyboard::virtual_key(0x1B),
        K::Quote => return wair_win::keyboard::virtual_key(0x28),
        K::IntlBackslash => return wair_win::keyboard::virtual_key(0x56),
        _ => return None,
    };
    Some(vk)
}

/// Starts recording on `action`'s row; every hotkey is let go meanwhile.
fn start(s: &mut State, action: &'static str) {
    if s.recording.is_some_and(|r| r.action == action) {
        return;
    }
    stop(s);
    s.recording = Some(Recording { action, held: 0, needs_modifier: false });
    hotkeys::pause(true, &s.snap.prefs.hotkeys);
}

/// Ends recording, if it runs, and registers the hotkeys again.
pub fn stop(s: &mut State) {
    if s.recording.take().is_some() {
        hotkeys::pause(false, &s.snap.prefs.hotkeys);
    }
}

/// Binds `action` to `shortcut` (or clears it), shown at once and saved.
fn save(s: &mut State, action: &'static str, shortcut: Option<Shortcut>) {
    let mut config = s.snap.prefs.hotkeys.clone();
    let mut bindings: BTreeMap<String, Shortcut> = hotkeys::effective(&config).into_iter().map(|(a, s)| (a.to_string(), s)).collect();
    match shortcut {
        Some(sc) => bindings.insert(action.to_string(), sc),
        None => bindings.remove(action),
    };
    config.bindings = Some(bindings);
    s.snap.prefs.hotkeys = config.clone();
    if s.recording.is_none() {
        hotkeys::reapply(&config);
    }
    command(move |c| c.set_hotkeys(config));
}

/// A key while `action`'s field records.
fn on_key(s: &mut State, action: &'static str, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(mut rec) = s.recording.filter(|r| r.action == action) else { return false };
    let mods = mods_of(ev.mods);
    match ev.key {
        Key::Modifier { .. } => {
            rec.held = mods;
            rec.needs_modifier = false;
            s.recording = Some(rec);
            return true;
        }
        // Tab moves on, as in any field.
        Key::Tab if mods & (CTRL | ALT | WIN) == 0 => {
            stop(s);
            return false;
        }
        _ => {}
    }
    if tx.key_repeat() {
        return true;
    }
    if mods == 0 && ev.key == Key::Escape {
        stop(s);
        return true;
    }
    if mods == 0 && matches!(ev.key, Key::Backspace | Key::Delete) {
        stop(s);
        save(s, action, None);
        return true;
    }
    let Some(vk) = vk_of(&ev.key, tx).filter(|&vk| key_cap(vk).is_some()) else { return true };
    if mods & (CTRL | ALT | WIN) == 0 && !(0x7C..=0x87).contains(&vk) {
        s.recording = Some(Recording { held: mods, needs_modifier: true, ..rec });
        return true;
    }
    stop(s);
    save(s, action, Some(Shortcut { vk, mods }));
    true
}

// ---- page -------------------------------------------------------------------------------------

/// A message under a row: an info sign, or a warning in amber.
fn message(words: &str, warn: bool) -> El {
    let tint = if warn { ui::amber() } else { ui::ink().alpha(0.45) };
    row().w_full().px(16.0).pb(11.0).gap(7.0)
        .child(icon(if warn { &ui::WARNING } else { &ui::INFO }, 14.0).color(tint))
        .child(text(words).role("status").font(TextStyle::new(12.0, 500.0)).color(ui::ink().alpha(if warn { 0.75 } else { 0.55 })).wrap().grow(1.0).min_w(0.0))
}

fn hotkey_row(def: &RowDef, bound: &[(&'static str, Shortcut)], planned: &[(&'static str, Status)], rec: Option<Recording>, p: &Pal) -> El {
    let action = def.action;
    let recording = rec.filter(|r| r.action == action);
    let shortcut = bound.iter().find(|(a, _)| *a == action).map(|(_, s)| *s);
    let name = action_name(action);
    let field_key = format!("hk-{action}");
    let mut field = row().key(field_key.clone()).h(30.0).px(10.0).gap(4.0).radius(8.0).continuous_corners().center()
        .focusable(true).role("button")
        .on_press(move |s: &mut State| start(s, action))
        .on_key(move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| on_key(s, action, ev, tx))
        .on_focus_change(move |s: &mut State, focused, _: &mut Tx| {
            if !focused && s.recording.is_some_and(|r| r.action == action) {
                stop(s);
            }
        });
    let mut msg = None;
    if let Some(r) = recording {
        field = field.fill(blue().alpha(0.1)).border(1.5, blue()).label(format!("{name}: {}", t("hotkeys.press")));
        field = if r.held != 0 {
            field.children(mod_caps(r.held).iter().map(|c| keycap(c, p)))
        } else {
            field.child(label(&t("hotkeys.press"), 13.0, 560.0, blue()))
        };
        msg = Some(message(&t(if r.needs_modifier { "hotkeys.needModifier" } else { "hotkeys.recordHint" }), r.needs_modifier));
    } else if let Some(sc) = shortcut.filter(|sc| key_cap(sc.vk).is_some()) {
        let mut caps = mod_caps(sc.mods);
        caps.extend(key_cap(sc.vk));
        field = field.fill(ui::fill()).hover_brightness(1.04).label(format!("{name}: {}", caps.join(" + ")))
            .children(caps.iter().map(|c| keycap(c, p)));
        let setting = hotkeys::setting_of(action);
        let (same, others): (Vec<&str>, Vec<&str>) = bound.iter()
            .filter(|(a, s)| *a != action && *s == sc)
            .map(|(a, _)| *a)
            .partition(|a| clash(hotkeys::setting_of(a), setting));
        // Conflicts and toggles follow the bindings at once; "taken" only registering tells.
        let status = match hotkeys::status_of(action) {
            Some(Status::Taken) => Some(Status::Taken),
            _ => planned.iter().find(|(a, _)| *a == action).map(|(_, s)| *s),
        };
        msg = match status {
            Some(Status::Conflict) => Some(message(&tf("hotkeys.conflict", &[("action", &names(&same))]), true)),
            Some(Status::Taken) => Some(message(&t("hotkeys.taken"), true)),
            Some(Status::Reserved) => Some(message(&t("hotkeys.reserved"), true)),
            Some(Status::Toggle) => Some(message(&t("hotkeys.toggle"), false)),
            _ if !others.is_empty() => Some(message(&tf("hotkeys.alsoRuns", &[("action", &names(&others))]), false)),
            _ => None,
        };
    } else {
        field = field.fill(ui::fill()).hover_brightness(1.04).label(format!("{name}: {}", t("hotkeys.none")))
            .child(icon(&ui::PLUS, 12.0).color(blue()))
            .child(label(&t("hotkeys.add"), 13.0, 600.0, blue()));
    }
    let mut head = row().w_full().min_h(if def.desc.is_some() { 40.0 } else { 48.0 }).px(16.0).pt(9.0).pb(if def.desc.is_some() { 3.0 } else { 9.0 }).gap(12.0).center_y();
    if let Some(glyph) = def.icon {
        head = head.child(icon(glyph, 18.0).color(ui::ink().alpha(0.6)));
    }
    head = head.child(texts(&t(def.title), None)).child(field);
    if shortcut.is_some() && recording.is_none() {
        head = head.child(row().key(format!("hk-clear-{action}")).size(28.0, 28.0).radius(14.0).center()
            .hover_fill(ui::ink().alpha(0.06)).role("button").label(t("hotkeys.clear"))
            .on_press(move |s: &mut State| save(s, action, None))
            .child(icon(&ui::TRASH, 16.0).color(ui::ink().alpha(0.5))));
    }
    // The description runs under the whole row, so the keycaps leave the title its room.
    let desc = def.desc.map(|d| {
        let indent = if def.icon.is_some() { 46.0 } else { 16.0 };
        text(t(d)).font(TextStyle::new(13.0, 450.0)).color(ui::ink().alpha(0.56)).wrap().pl(indent).pr(16.0).pb(10.0)
    });
    col().key(format!("hk-row-{action}")).w_full().child(head).children(desc).children(msg)
}

/// The page: the note, "Play sounds", then the groups; in limited mode only the actions that
/// need no AAP.
pub fn hotkeys(prefs: &Prefs, pairs: &[Pair], limited: bool, rec: Option<Recording>, p: &Pal) -> Vec<El> {
    let config: &HotkeyConfig = &prefs.hotkeys;
    let bound = hotkeys::effective(config);
    let (_, planned) = hotkeys::plan(&bound);
    let any_has = |cap: u32| pairs.iter().any(|d| d.model.capabilities.has(cap));
    let sounds = config.sounds;
    let mut out = vec![
        surface(row().key("hotkeys-note").w_full().padding(14.0).gap(10.0), 12.0, p)
            .child(icon(&ui::INFO, 18.0).color(blue()))
            .child(text(t("hotkeys.note")).font(TextStyle::new(13.0, 480.0)).color(ui::ink().alpha(0.7)).wrap().grow(1.0).min_w(0.0)),
    ];
    out.extend(group_with("hotkey-sounds", None, vec![switch_row("hotkey-sounds", &t("hotkeys.sounds"), Some(&t("hotkeys.soundsDesc")), sounds, move |s| {
        s.snap.prefs.hotkeys.sounds = !sounds;
        let config = s.snap.prefs.hotkeys.clone();
        command(move |c| c.set_hotkeys(config));
    })], p));
    for (i, g) in groups().iter().enumerate() {
        let rows: Vec<El> = g.rows.iter()
            .filter(|r| !limited || hotkeys::works_limited(r.action))
            .filter(|r| r.cap.or(g.cap).is_none_or(any_has) || bound.iter().any(|(a, _)| *a == r.action))
            .map(|r| hotkey_row(r, &bound, &planned, rec, p))
            .collect();
        let head = Some(label(&t(g.title), 13.0, 600.0, p.label2).px(16.0));
        if let Some(group) = group_with(&format!("hk-group-{i}"), head, rows, p) {
            out.push(col().w_full().gap(6.0).child(group).children(g.foot.map(|f| foot(&format!("hk-foot-{i}"), &t(f), p))));
        }
    }
    out.push(el().h(4.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_has_a_row_and_back() {
        let rows: Vec<&str> = groups().iter().flat_map(|g| g.rows.iter().map(|r| r.action)).collect();
        for a in hotkeys::ACTIONS {
            assert!(rows.contains(&a), "{a} has no row");
        }
        assert_eq!(rows.len(), hotkeys::ACTIONS.len());
    }

    #[test]
    fn caps_name_the_keys_hotkeys_can_use() {
        assert_eq!(key_cap(0x4E).as_deref(), Some("N"));
        assert_eq!(key_cap(0x7B).as_deref(), Some("F12"));
        assert_eq!(key_cap(0x1B), None);
        assert_eq!(mods_of(Mods { alt: true, logo: true, ..Mods::default() }), ALT | WIN);
        assert!(clash("noise", "mic") && clash("mixer", "mixer") && !clash("mixer", "mic"));
    }
}
