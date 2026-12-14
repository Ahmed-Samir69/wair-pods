//! For other apps (issue #54): a JSON state file that follows every snapshot, and
//! `wair-pods.exe --listening-mode <mode>`, which a running app takes from a second launch.
//!
//! `%LOCALAPPDATA%\WPods\state.json`, replaced whole on each change (written beside, then
//! renamed), UTF-8. The fields stay stable; new ones may be added:
//!
//! ```json
//! {
//!   "version": 1,
//!   "connected": true,
//!   "name": "AirPods Pro",
//!   "model": "AirPods Pro 2",
//!   "listeningMode": "noiseCancellation",
//!   "battery": { "left": 80, "right": 75, "case": 60, "headphone": null },
//!   "charging": { "left": false, "right": false, "case": true, "headphone": false },
//!   "inEar": { "left": true, "right": true },
//!   "heartRate": null
//! }
//! ```
//!
//! `listeningMode` is `off`, `transparency`, `adaptive`, `noiseCancellation` or null; levels are
//! 0 to 100 or null when not reported; with no pair connected only `version` and `connected` are
//! meaningful.

use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};
use wair_core::device::{Battery, BatteryStatus, ListeningMode};

use crate::backend::{Conn, Snapshot};

/// The `--listening-mode` values, and the hotkey action each runs.
const MODES: [(&str, &str); 6] = [
    ("off", "noise.set.off"),
    ("transparency", "noise.set.transparency"),
    ("adaptive", "noise.set.adaptive"),
    ("anc", "noise.set.anc"),
    ("noise-cancellation", "noise.set.anc"),
    ("noisecancellation", "noise.set.anc"),
];

/// The action for `--listening-mode <mode>` in `args` (after the executable), if any.
pub fn listening_mode_action(args: &[String]) -> Option<&'static str> {
    let i = args.iter().position(|a| a == "--listening-mode")?;
    let value = args.get(i + 1)?.to_ascii_lowercase();
    let found = MODES.iter().find(|(name, _)| *name == value).map(|(_, action)| *action);
    if found.is_none() {
        log::warn!("--listening-mode {value}: not one of off, transparency, adaptive, anc");
    }
    found
}

fn mode_name(mode: Option<ListeningMode>) -> Value {
    match mode {
        Some(ListeningMode::Off) => "off".into(),
        Some(ListeningMode::Transparency) => "transparency".into(),
        Some(ListeningMode::Adaptive) => "adaptive".into(),
        Some(ListeningMode::NoiseCancellation) => "noiseCancellation".into(),
        _ => Value::Null,
    }
}

/// The file's contents for a snapshot.
pub fn state_json(snap: &Snapshot) -> Value {
    let attached = snap.attached.and_then(|a| snap.pair(a)).filter(|p| p.conn == Conn::Connected);
    let (Some(pair), Some(live)) = (attached, snap.live.as_ref()) else {
        return json!({ "version": 1, "connected": false });
    };
    let level = |b: Battery| b.percent.map_or(Value::Null, Value::from);
    let charging = |b: Battery| b.status == BatteryStatus::Charging;
    json!({
        "version": 1,
        "connected": true,
        "name": pair.name,
        "model": pair.model.name,
        "listeningMode": mode_name(live.listening_mode),
        "battery": { "left": level(live.left), "right": level(live.right), "case": level(live.case), "headphone": level(live.headphone) },
        "charging": { "left": charging(live.left), "right": charging(live.right), "case": charging(live.case), "headphone": charging(live.headphone) },
        "inEar": { "left": live.left_in_ear, "right": live.right_in_ear },
        "heartRate": live.heart_rate.map_or(Value::Null, Value::from),
    })
}

fn path() -> Option<PathBuf> { wair_core::settings::SettingsStore::default_dir().map(|d| d.join("state.json")) }

/// The last text written, so an unchanged snapshot writes nothing.
static WRITTEN: Mutex<Option<String>> = Mutex::new(None);

/// Follows each snapshot (`Core::subscribe`).
pub fn follow(snap: &Snapshot) {
    let text = match serde_json::to_string_pretty(&state_json(snap)) {
        Ok(t) => t,
        Err(e) => return log::warn!("state.json: {e}"),
    };
    let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    if written.as_deref() == Some(text.as_str()) {
        return;
    }
    let Some(path) = path() else { return };
    let temp = path.with_extension("json.tmp");
    let result = std::fs::create_dir_all(path.parent().unwrap_or(&path))
        .and_then(|()| std::fs::write(&temp, &text))
        .and_then(|()| std::fs::rename(&temp, &path));
    match result {
        Ok(()) => *written = Some(text),
        Err(e) => log::warn!("state.json not written: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> { a.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn listening_mode_argument() {
        assert_eq!(listening_mode_action(&args(&["--listening-mode", "ANC"])), Some("noise.set.anc"));
        assert_eq!(listening_mode_action(&args(&["--x", "--listening-mode", "transparency"])), Some("noise.set.transparency"));
        assert_eq!(listening_mode_action(&args(&["--listening-mode", "loud"])), None);
        assert_eq!(listening_mode_action(&args(&["--listening-mode"])), None);
        assert_eq!(listening_mode_action(&args(&[])), None);
    }

    #[test]
    fn no_pair_is_not_connected() {
        let v = state_json(&Snapshot::default());
        assert_eq!(v, json!({ "version": 1, "connected": false }));
    }
}
