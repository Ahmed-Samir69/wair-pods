//! What the service's state drives (`restartNeeded.tsx`, limited mode's note, the update note of
//! `home.tsx` and the Updates group of `windowsSettings.tsx`).

use rune::{Align, El, TextStyle, Tx, col, icon, row, text};

use super::{group_with, switch_row, texts};
use crate::backend::ServiceView;
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, blue, label, surface};
use crate::{State, command};
use wair_win::service_status::UpdateStatus;

/// An empty state's card: a symbol in a tinted circle, a title, a body and the buttons under it.
fn notice(key: &str, glyph: &'static rune::Icon, tint: rune::Color, title: &str, body: &str, actions: Vec<El>, p: &Pal) -> El {
    surface(col().key(key.to_string()).w_full().px(24.0).pt(28.0).pb(24.0).gap(12.0).items_center(), 22.0, p)
        .child(row().size(64.0, 64.0).radius(32.0).center().fill(tint.alpha(0.14)).child(icon(glyph, 30.0).color(tint)))
        .child(text(title).font(TextStyle::new(19.0, 680.0)).color(ui::ink().alpha(0.92)).wrap().align(Align::Center).w(312.0))
        .child(text(body).role("alert").font(TextStyle::new(14.0, 480.0)).color(ui::ink().alpha(0.62)).wrap().align(Align::Center).w(312.0))
        .child(col().w_full().pt(8.0).gap(8.0).items_center().children(actions))
}

/// After a first install: usbip-win2 works only after Windows restarts. "Restart now" asks first,
/// as open work would be lost; "Later" closes the window.
pub fn restart_needed(confirming: bool, p: &Pal) -> Vec<El> {
    let actions = if confirming {
        vec![
            ui::primary("restart-confirm", &t("restart.confirmRestart"), false).w(260.0)
                .on_press(|_: &mut State| command(|c| c.restart_windows())),
            ui::subtle("restart-cancel", &t("restart.cancel"), p).w(260.0)
                .on_press(|s: &mut State| s.restart_confirm = false),
        ]
    } else {
        vec![
            ui::primary("restart-now", &t("restart.now"), false).w(260.0)
                .on_press(|s: &mut State| s.restart_confirm = true),
            ui::subtle("restart-later", &t("restart.later"), p).w(260.0)
                .on_press(|_: &mut State, tx: &mut Tx| tx.close_window()),
        ]
    };
    let body = t(if confirming { "restart.confirm" } else { "restart.body" });
    vec![notice("restart", &ui::POWER, blue(), &t("restart.title"), &body, actions, p)]
}

/// Limited mode's note at the top of home: the adapter is not on USB (B3), so only what Windows
/// and the AirPods' adverts give works.
pub fn limited_note(p: &Pal) -> El {
    let body = tf("adapter.limitedBody", &[("code", "B3")]);
    surface(row().key("limited-note").w_full().padding(14.0).gap(12.0), 16.0, p)
        .role("group").label(t("adapter.limitedTitle"))
        .child(row().size(36.0, 36.0).radius(18.0).center().fill(ui::amber().alpha(0.14)).child(icon(&ui::WARNING, 18.0).color(ui::amber())))
        .child(col().grow(1.0).min_w(0.0).gap(3.0).pt(1.0)
            .child(text(t("adapter.limitedTitle")).font(TextStyle::new(14.0, 640.0)).color(ui::ink().alpha(0.9)).wrap())
            .child(text(body).role("note").font(TextStyle::new(13.0, 460.0)).color(ui::ink().alpha(0.62)).wrap()))
}

/// The home page's note while a newer version is available and not hidden: what's new, hide,
/// and Update now (busy while the updater works).
pub fn update_note(service: &ServiceView, p: &Pal) -> Option<El> {
    if !service.update_note() {
        return None;
    }
    let busy = service.update_busy();
    let link = |key: &str, words: String, press: fn(&mut State)| {
        row().key(key.to_string()).py(2.0).radius(4.0).role("link").label(words.clone())
            .on_press(press)
            .child(label(&words, 13.0, 600.0, blue()))
    };
    let mut now = row().key("update-now").h(32.0).px(14.0).gap(6.0).radius(16.0).continuous_corners().center()
        .fill(blue()).role("button").label(t("update.now"));
    now = if busy {
        now.fill(blue().alpha(0.7)).disabled(true).child(ui::small_spinner(rune::Color::WHITE))
    } else {
        now.hover_brightness(1.08).on_press(|s: &mut State| {
            // Busy at once, until the service reports its own status.
            s.snap.service.update.status = UpdateStatus::Checking;
            command(|c| c.update_now());
        })
    };
    let now = now.child(label(&t("update.now"), 13.0, 640.0, rune::Color::WHITE));
    Some(surface(row().key("update-note").w_full().padding(14.0).gap(12.0).center_y(), 16.0, p)
        .role("group").label(t("update.title"))
        .child(row().size(36.0, 36.0).radius(18.0).center().fill(blue().alpha(0.13)).child(icon(&ui::DOWNLOAD, 18.0).color(blue())))
        .child(col().grow(1.0).min_w(0.0).gap(4.0)
            .child(text(service.update_text()).role("status").font(TextStyle::new(14.0, 560.0)).color(ui::ink().alpha(0.9)).wrap())
            .child(row().gap(8.0).center_y()
                .child(link("whats-new", t("update.whatsNew"), |_| command(|c| c.open_release_notes())))
                .child(label("·", 13.0, 600.0, ui::ink().alpha(0.35)))
                .child(link("hide-update", t("update.hide"), |s| {
                    // A newer version shows the note again.
                    s.snap.service.dismissed = Some(s.snap.service.update.available.clone());
                    command(|c| c.dismiss_update());
                }))))
        .child(now))
}

/// The Windows page's Updates group: the version with its status and Check or Update now, and
/// the auto-update switch.
pub fn update_group(service: &ServiceView, p: &Pal) -> Option<El> {
    let u = &service.update;
    let busy = service.update_busy();
    let available = !u.available.is_empty();
    // "Update now" restarts the service, which pauses Bluetooth.
    let status = service.update_text();
    let desc = if available && !busy { format!("{status} {}", t("update.nowDesc")) } else { status };
    let title = tf("update.version", &[("version", &service.version())]);
    let words = t(if available { "update.now" } else { "update.check" });
    let mut button = row().key("update-button").h(30.0).px(14.0).radius(15.0).continuous_corners().center()
        .fill(ui::fill()).role("button").label(words.clone())
        .child(label(&words, 13.0, 600.0, blue()));
    button = if busy {
        button.opacity(0.45).disabled(true)
    } else {
        button.hover_brightness(1.04).on_press(move |s: &mut State| {
            if available {
                s.snap.service.update.status = UpdateStatus::Checking;
                command(|c| c.update_now());
            } else {
                command(|c| c.check_update());
            }
        })
    };
    let version = row().key("update-version").w_full().min_h(48.0).px(16.0).py(11.0).gap(12.0).center_y()
        .child(texts(&title, (!desc.is_empty()).then_some(desc.as_str())))
        .child(button);
    let auto = u.auto;
    let switch = switch_row("auto-update", &t("update.auto"), Some(&t("update.autoDesc")), auto, move |s| {
        s.snap.service.update.auto = !auto;
        command(move |c| c.set_auto_update(!auto));
    });
    group_with("updates", Some(label(&t("update.title"), 13.0, 600.0, p.label2).px(16.0)), vec![version, switch], p)
}
