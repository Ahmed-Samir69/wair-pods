use super::*;

/// A settings.json as the C# app writes it, with made-up addresses.
const FIXTURE: &str = include_str!("../../tests/fixtures/settings.json");

const A: u64 = 0x0A1B_2C3D_4E5F;
const B: u64 = 0xA0B1_C2D3_E4F5;

fn lf(text: &str) -> String { text.replace("\r\n", "\n") }

fn parse(text: &str) -> (Settings, Vec<String>) { Settings::from_json(text).expect("settings parse") }

#[test]
fn fixture_round_trips_byte_for_byte() {
    let (s, warnings) = parse(FIXTURE);
    assert!(warnings.is_empty(), "{warnings:?}");
    let out = s.to_json();
    // Git may check the fixture out with either line ending; the writer always uses CRLF.
    assert_eq!(lf(&out), lf(FIXTURE));
    assert!(!out.replace("\r\n", "").contains('\n'));
    assert!(!out.starts_with('\u{FEFF}'));
}

#[test]
fn fixture_values() {
    let (s, _) = parse(FIXTURE);
    assert_eq!(s.last_used, Some(A));
    assert_eq!(s.ui.theme, "dark");
    assert_eq!(s.ui.window_height, 712.5);
    assert_eq!(s.ui.show_case_popup, None);
    assert_eq!(s.ui.dismissed_update.as_deref(), Some("1.4.0"));
    assert_eq!(s.mic.modes, BTreeSet::from([MicMode::Standard, MicMode::VoiceIsolation]));
    assert_eq!(s.mic.models[&MicMode::VoiceIsolation], "dpdfnet8-t4");
    assert_eq!(s.mic.enhancement.as_deref(), Some("clearAuto"));
    assert_eq!(s.mixer.volumes.values().copied().collect::<Vec<_>>(), [65]);
    assert_eq!(s.hotkeys.bindings.as_ref().unwrap()["cycleListening"], Shortcut { vk: 76, mods: 3 });
    assert!(!s.hotkeys.sounds);
    assert_eq!(s.devices[&A].mic_mode, MicMode::VoiceIsolation);
    assert_eq!(s.devices[&A].duck_percent, 25);
    assert!(s.devices[&B].hd_voice);
    assert_eq!(s.models[&A].name, "AirPods Pro 3 + case");
    assert_eq!(s.capabilities[&A].0, (1 << 14) - 1);
    assert!(s.capabilities[&A].has(Capabilities::HEART_RATE));
    assert_eq!(s.capabilities[&B].0, 0);
    assert_eq!(s.stem_modes[&A].0, 0x0E);
    assert!(!s.ear_detection[&A]);
    assert!(s.allow_off[&B]);
    assert_eq!(s.mic_side[&A], MicSide::Left);
    let pod = &s.pod_settings[&A];
    assert_eq!(pod.listening_mode, Some(4));
    assert_eq!(pod.press_speed, Some(1));
    assert_eq!(pod.hold_duration, Some(0));
    assert_eq!(pod.tone_volume, Some(75));
    assert_eq!(pod.personalized_volume, None);
    assert_eq!(s.pairing_dates[&A], "2026-03-02T09:15:27.1234567Z");
}

#[test]
fn the_heart_overlay_round_trips_and_clamps() {
    let (s, _) = parse("{}");
    assert_eq!(s.heart_overlay, None);
    assert!(!s.to_json().contains("heartOverlay"));
    let (s, warnings) = parse(r##"{"heartOverlay": {"enabled": true, "scale": 900, "opacity": 5, "style": "fancy", "color": "red", "x": 40}}"##);
    assert!(warnings.is_empty(), "{warnings:?}");
    let h = s.heart_overlay.clone().unwrap();
    assert!(h.enabled && h.locked && h.auto_start);
    assert_eq!((h.scale, h.opacity, h.style.as_str(), h.color.as_str(), h.x, h.y), (300, 20, "heartBpm", "#FF3B5C", Some(40), None));
    assert_eq!(h.corner, "topRight", "files without a corner keep the top right");
    assert_eq!(parse(&s.to_json()).0.heart_overlay, Some(h));
    let (s, _) = parse(r#"{"heartOverlay": {"locked": false, "x": -1200, "y": 30, "corner": "bottomLeft", "scale": 10}}"#);
    let h = s.heart_overlay.clone().unwrap();
    assert_eq!((h.locked, h.x, h.y, h.corner.as_str(), h.scale), (false, Some(-1200), Some(30), "bottomLeft", 50));
    assert_eq!(parse(&s.to_json()).0.heart_overlay, Some(h));
    let (s, _) = parse(r#"{"heartOverlay": {"corner": "middle"}}"#);
    assert_eq!(s.heart_overlay.unwrap().corner, "topRight");
}

#[test]
fn the_heart_rate_switch_round_trips() {
    let (mut s, _) = parse("{}");
    assert!(!s.to_json().contains("heartRate"), "absent until set, as in the C# app's files");
    s.heart_rate.insert(0x00AA_0000_0001, true);
    let (back, warnings) = parse(&s.to_json());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(back.heart_rate[&0x00AA_0000_0001]);
}

#[test]
fn empty_file_is_all_defaults() {
    let (s, warnings) = parse("{}");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(s, Settings::default());
    assert_eq!(s.mic.modes.len(), 3);
    assert_eq!(s.mic.models[&MicMode::Standard], "gtcrn-vd");
    assert!(s.mixer.enabled);
    assert!(s.hotkeys.sounds);
    assert_eq!(s.ui.window_height, 640.0);
    // Defaults written then read back are unchanged, and the height is written as .NET writes 640.0.
    let out = s.to_json();
    assert!(out.contains("\"windowHeight\": 640,"));
    assert_eq!(parse(&out).0, s);
}

#[test]
fn bad_values_fall_back_one_by_one() {
    let text = r#"{
        "lastUsed": "nope",
        "ui": { "theme": 3, "useAccent": "yes", "language": "fr-FR" },
        "mic": { "modes": [], "models": { "standard": "gtcrn-hbpass", "voiceIsolation": "made-up" }, "enhancement": "loud" },
        "mixer": { "sources": ["x", null, "x", "y"], "volumes": { "x": 250, "y": -3 } },
        "hotkeys": { "bindings": { "ok": { "vk": 65, "mods": 2 }, "vk0": { "vk": 0, "mods": 0 }, "mods": { "vk": 65, "mods": 16 }, "gone": null } },
        "devices": {
            "0A1B2C3D4E5F": { "micMode": "voiceiso3", "duckPercent": 0, "lowLatency": true },
            "A0:B1:C2:D3:E4:F5": { "micMode": "Loud", "duckPercent": 95, "disableHandsFree": "no" },
            "not-a-mac": { "micMode": "Standard" }
        },
        "capabilities": { "0A1B2C3D4E5F": "EarDetection, Teleport", "A0B1C2D3E4F5": 5 },
        "stemModes": { "0A1B2C3D4E5F": "Transparency", "A0B1C2D3E4F5": "Off, Adaptive" },
        "micSide": { "0A1B2C3D4E5F": "Middle", "A0B1C2D3E4F5": 1 },
        "podSettings": { "0A1B2C3D4E5F": { "listeningMode": "Loud", "toneVolume": 300 } }
    }"#;
    let (s, warnings) = parse(text);

    assert_eq!(s.last_used, None);
    assert_eq!(s.ui.theme, "auto");
    assert!(!s.ui.use_accent);
    assert_eq!(s.ui.language, "fr-FR");

    assert_eq!(s.mic.modes.len(), 3, "an empty mode list enables every mode");
    assert_eq!(s.mic.models[&MicMode::Standard], "gtcrn-hbpass");
    assert_eq!(s.mic.models[&MicMode::VoiceIsolation], "dpdfnet8");
    assert_eq!(s.mic.models[&MicMode::WideSpectrum], "webrtc-ns");
    assert_eq!(s.mic.enhancement, None);

    assert_eq!(s.mixer.sources, ["x", "y"]);
    assert_eq!(s.mixer.volumes["x"], 100);
    assert_eq!(s.mixer.volumes["y"], 0);
    assert!(s.mixer.enabled);

    let bindings = s.hotkeys.bindings.as_ref().unwrap();
    assert_eq!(bindings.keys().collect::<Vec<_>>(), ["ok"]);

    assert_eq!(s.devices.len(), 2);
    assert_eq!(s.devices[&A].mic_mode, MicMode::VoiceIsolation);
    assert_eq!(s.devices[&A].duck_percent, DEFAULT_DUCK_PERCENT);
    assert!(s.devices[&A].low_latency);
    assert_eq!(s.devices[&B].mic_mode, MicMode::Standard);
    assert_eq!(s.devices[&B].duck_percent, MAX_DUCK_PERCENT);
    assert!(s.devices[&B].disable_hands_free);

    assert_eq!(s.capabilities.get(&A), None);
    assert_eq!(s.capabilities[&B].0, 5);
    assert_eq!(s.stem_modes.get(&A), None, "one mode alone is not a cycle");
    assert_eq!(s.stem_modes[&B].0, 0x09);
    assert_eq!(s.mic_side.get(&A), None);
    assert_eq!(s.mic_side[&B], MicSide::Right);
    assert_eq!(s.pod_settings[&A].listening_mode, None);
    assert_eq!(s.pod_settings[&A].tone_volume, None);

    for expected in ["ui.theme", "mic.modes", "voiceIsolation", "mic.enhancement", "not-a-mac", "Loud", "duckPercent", "Teleport", "stemModes", "micSide"] {
        assert!(warnings.iter().any(|w| w.contains(expected)), "no warning about {expected}: {warnings:#?}");
    }
}

#[test]
fn unreadable_files_fail_as_a_whole() {
    assert!(matches!(Settings::from_json("{ \"ui\": "), Err(LoadError::Json(_))));
    assert!(matches!(Settings::from_json("[]"), Err(LoadError::NotAnObject)));
    // A BOM, which other editors may add, is accepted.
    assert_eq!(parse("\u{FEFF}{}").0, Settings::default());
}

#[test]
fn writes_text_escaped_like_dotnet() {
    let mut s = Settings::default();
    s.models.insert(A, DeviceModel { number: "A2084".into(), name: "Café <Pro> & 'Max' `x` 🎧".into() });
    let out = s.to_json();
    let u = |hex: &str| format!("{}u{hex}", '\\');
    let escaped = format!(
        "\"name\": \"Caf{} {}Pro{} {} {}Max{} {}x{} {}{}\"",
        u("00E9"), u("003C"), u("003E"), u("0026"), u("0027"), u("0027"), u("0060"), u("0060"), u("D83C"), u("DFA7"),
    );
    assert!(!out.contains('é'));
    assert!(out.contains(&escaped), "{out}");
    assert_eq!(parse(&out).0, s);
}

#[test]
fn legacy_file_imports() {
    let jsonl = concat!(
        r#"{"mac":"0A:1B:2C:3D:4E:5F","disableHandsFreeMode":false,"lowLatencyMode":true,"micMode":"noiseCancelling"}"#,
        "\n\n",
        "not json\n",
        r#"{"mac":"A0B1C2D3E4F5"}"#,
        "\n",
    );
    let s = Settings::from_legacy(jsonl);
    assert_eq!(s.devices.len(), 2);
    let a = &s.devices[&A];
    assert!(!a.disable_hands_free);
    assert!(a.low_latency_mic);
    assert_eq!(a.mic_mode, MicMode::VoiceIsolation);
    assert_eq!(s.devices[&B], HostSettings::default());
}

#[test]
fn effective_mode_skips_disabled_modes() {
    let mic = |modes: &[MicMode]| MicConfig { modes: modes.iter().copied().collect(), ..MicConfig::default() };
    assert_eq!(mic(&MicMode::ALL).effective_mode(MicMode::WideSpectrum), MicMode::WideSpectrum);
    assert_eq!(mic(&[MicMode::WideSpectrum]).effective_mode(MicMode::VoiceIsolation), MicMode::WideSpectrum);
    assert_eq!(mic(&[MicMode::Standard, MicMode::WideSpectrum]).effective_mode(MicMode::VoiceIsolation), MicMode::Standard);
    assert_eq!(mic(&[MicMode::VoiceIsolation]).effective_mode(MicMode::WideSpectrum), MicMode::VoiceIsolation);
}

#[test]
fn keys_round_trip() {
    let keys = BTreeMap::from([
        (A, ProximityKeys { irk: [1; 16], enc_key: [2; 16] }),
        (B, ProximityKeys { irk: [3; 16], enc_key: [4; 16] }),
    ]);
    let plain = keys_plain(&keys);
    assert_eq!(plain.len(), 80);
    assert_eq!(&plain[..8], &A.to_le_bytes());
    assert_eq!(parse_keys(&plain), keys);
    // A cut-off record is ignored.
    assert_eq!(parse_keys(&plain[..60]).len(), 1);
}

/// A folder in the system temp folder, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("wair-core-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

/// Stands in for DPAPI in tests.
fn xor(data: &[u8]) -> Option<Vec<u8>> { Some(data.iter().map(|b| b ^ 0x5A).collect()) }

#[test]
fn store_saves_and_reopens() {
    let tmp = TempDir::new("store");
    let dir = tmp.0.join("WPods");
    let mut store = SettingsStore::open(&dir, None, xor);
    assert!(!store.load_failed);
    assert_eq!(store.settings, Settings::default());
    store.settings = parse(FIXTURE).0;
    store.keys.insert(A, ProximityKeys { irk: [7; 16], enc_key: [9; 16] });
    store.save().unwrap();
    store.save_keys(xor).unwrap();
    assert!(!dir.join("settings.json.tmp").exists());
    assert_eq!(lf(&fs::read_to_string(dir.join("settings.json")).unwrap()), lf(FIXTURE));

    let again = SettingsStore::open(&dir, None, xor);
    assert_eq!(again.settings, store.settings);
    assert_eq!(again.keys, store.keys);
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);

    let locked = SettingsStore::open(&dir, None, |_| None);
    assert!(locked.keys.is_empty());
    assert_eq!(locked.warnings.len(), 1);
}

#[test]
fn store_migrates_the_legacy_file_once() {
    let tmp = TempDir::new("legacy");
    let legacy = tmp.0.join("device_settings.jsonl");
    fs::write(&legacy, r#"{"mac":"0A1B2C3D4E5F","lowLatencyMode":true}"#).unwrap();
    let dir = tmp.0.join("WPods");
    let store = SettingsStore::open(&dir, Some(&legacy), xor);
    assert!(store.settings.devices[&A].low_latency_mic);
    assert!(dir.join("settings.json").exists(), "the import is saved");

    // With settings.json there, the legacy file is not read again.
    fs::write(&legacy, r#"{"mac":"A0B1C2D3E4F5"}"#).unwrap();
    let store = SettingsStore::open(&dir, Some(&legacy), xor);
    assert_eq!(store.settings.devices.keys().copied().collect::<Vec<_>>(), [A]);
}

#[test]
fn store_with_a_broken_file_uses_defaults() {
    let tmp = TempDir::new("broken");
    fs::write(tmp.0.join("settings.json"), "{ broken").unwrap();
    let store = SettingsStore::open(&tmp.0, None, xor);
    assert!(store.load_failed);
    assert_eq!(store.settings, Settings::default());
}

/// Reads this machine's real settings.json when `WAIR_REAL_SETTINGS` names it, and checks that
/// it loads without warnings and writes back the same values. A file saved by an older C# version
/// lacks newer fields, which are then written as null. Never commit that file: it holds Bluetooth
/// addresses.
#[test]
fn real_settings_file_when_given() {
    fn drop_new_nulls(written: &mut Value, original: &Value) {
        if let (Value::Object(w), Value::Object(o)) = (written, original) {
            w.retain(|k, v| !v.is_null() || o.contains_key(k));
            for (k, v) in w.iter_mut() {
                if let Some(ov) = o.get(k) {
                    drop_new_nulls(v, ov);
                }
            }
        }
    }
    let Some(path) = std::env::var_os("WAIR_REAL_SETTINGS") else { return };
    let text = fs::read_to_string(path).unwrap();
    let (s, warnings) = parse(&text);
    assert!(warnings.is_empty(), "{warnings:#?}");
    let mut written: Value = serde_json::from_str(&s.to_json()).unwrap();
    let original: Value = serde_json::from_str(&text).unwrap();
    drop_new_nulls(&mut written, &original);
    assert_eq!(written, original);
    assert_eq!(text.contains("\r\n"), s.to_json().contains("\r\n"));
}

#[test]
fn pairing_dates_as_dotnet_writes_them() {
    for (text, filetime) in [
        ("2025-01-15T10:20:30.1234567Z", 133_814_100_301_234_567),
        ("2024-02-29T23:59:59.5Z", 0),
        ("2000-03-01T00:00:00Z", 0),
        ("1970-01-01T00:00:00Z", 116_444_736_000_000_000),
    ] {
        let filetime = if filetime == 0 { parse_pairing_date(text).unwrap() } else { filetime };
        assert_eq!(pairing_date_text(filetime), text);
        assert_eq!(parse_pairing_date(text), Some(filetime));
    }
    assert_eq!(parse_pairing_date("2024-02-29T23:59:59.5Z"), Some(133_537_247_995_000_000));
    assert_eq!(parse_pairing_date("2000-03-01T00:00:00"), Some(125_963_424_000_000_000));
    for bad in ["", "2025-13-01T00:00:00Z", "2025-01-01", "2025-01-01T00:00:00.12345678Z", "2025-01-01T00:00:0xZ"] {
        assert_eq!(parse_pairing_date(bad), None, "{bad}");
    }
}
