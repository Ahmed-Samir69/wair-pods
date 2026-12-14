use super::*;
use crate::device::{LISTENING_MODE_QUIET_MS, SessionStatus};
use crate::settings::PodSettings;

fn state() -> DeviceState { DeviceState::new(Capabilities(0), Capabilities(0), PodSettings::default()) }

fn packet(opcode: u8, body: &[u8]) -> Vec<u8> { [&[0x04, 0x00, 0x04, 0x00, opcode, 0x00][..], body].concat() }

#[test]
fn outbound_packets() {
    assert_eq!(request_notifications(true), [0x04, 0, 0x04, 0, 0x0F, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
    assert_eq!(request_notifications(false)[8], 0xFD);
    assert_eq!(setting(setting::LISTENING_MODE, 2, 0), [0x04, 0, 0x04, 0, 0x09, 0, 0x0D, 0x02, 0, 0, 0]);
    assert_eq!(tone_volume(80)[6..9], [0x1F, 80, 0x50]);
    assert_eq!(hearing_aid(false)[6..9], [0x2C, 0x01, 0x02]);
    let hr = heart_rate_stream(0x85, HEART_RATE_SERVICE, 1_000_000);
    assert_eq!(hr.len(), 29);
    assert_eq!(hr[13], 0x05);
    assert_eq!(hr[19], 0x54);
    assert_eq!(hr[25..], 1_000_000u32.to_le_bytes());
    assert!(is_setting(&setting(0x0A, 1, 0)));
    assert!(!is_setting(&REQUEST_KEYS));
    assert!(is_valid_stem_modes(0x06));
    assert!(!is_valid_stem_modes(0x04));
    assert!(!is_valid_stem_modes(0x16));
}

#[test]
fn ignores_foreign_and_short_packets() {
    let mut s = state();
    assert_eq!(apply(&[0x01, 0x00, 0x04, 0x00, 0x04, 0x00, 0x01], &mut s, 0), Change::NONE);
    assert_eq!(apply(&packet(0x04, &[]), &mut s, 0), Change::NONE);
    assert_eq!(apply(&packet(0x09, &[0x0D]), &mut s, 0), Change::NONE);
    assert_eq!(apply(&packet(0x77, &[1, 2, 3]), &mut s, 0), Change::NONE);
    assert_eq!(s.status, SessionStatus::Initializing);
}

#[test]
fn battery_packet() {
    let mut s = state();
    // Three components: right (primary, first) 90 discharging, left 85 charging, case 65 status 05.
    let p = packet(0x04, &[0x03, 0x02, 0x01, 90, 0x02, 0x01, 0x04, 0x01, 85, 0x01, 0x01, 0x08, 0x01, 65, 0x05, 0x01]);
    let c = apply(&p, &mut s, 0);
    assert!(c.contains(Change::BATTERY));
    assert_eq!(s.right_battery(), Battery::new(Some(90), BatteryStatus::Discharging));
    assert_eq!(s.left_battery(), Battery::new(Some(85), BatteryStatus::Charging));
    assert_eq!(s.case_battery(), Battery::new(Some(65), BatteryStatus::Charging));
    // The same packet again changes nothing.
    assert_eq!(apply(&p, &mut s, 0), Change::NONE);
    // FF = absent, 04 = disconnected, levels over 100 clamp.
    let p = packet(0x04, &[0x03, 0x02, 0x01, 0xFF, 0x02, 0x01, 0x04, 0x01, 50, 0x04, 0x01, 0x08, 0x01, 150, 0x00, 0x01]);
    apply(&p, &mut s, 0);
    assert_eq!(s.right_battery(), Battery::default());
    assert_eq!(s.left_battery(), Battery::new(None, BatteryStatus::Disconnected));
    assert_eq!(s.case_battery(), Battery::new(Some(100), BatteryStatus::Unknown));
}

#[test]
fn ear_status_follows_the_primary_bud() {
    let mut s = state();
    // Primary in ear, secondary in case; primary unknown so far.
    assert_eq!(apply(&packet(0x06, &[0x00, 0x02]), &mut s, 0), Change::EAR);
    assert_eq!(s.left_ear(), None);
    // The battery order makes the right bud primary.
    let c = apply(&packet(0x04, &[0x01, 0x02, 0x01, 90, 0x02, 0x01]), &mut s, 0);
    assert!(c.contains(Change::EAR));
    assert_eq!(s.right_ear(), Some(EarStatus::InEar));
    assert_eq!(s.left_ear(), Some(EarStatus::InCase));
    // The 0x08 bud role (01 = left primary) wins, and later battery orders do not override it.
    assert!(apply(&packet(0x08, &[0x01]), &mut s, 0).contains(Change::EAR));
    assert_eq!(s.left_ear(), Some(EarStatus::InEar));
    apply(&packet(0x04, &[0x01, 0x02, 0x01, 91, 0x02, 0x01]), &mut s, 0);
    assert_eq!(s.left_ear(), Some(EarStatus::InEar));
    // 04 (in motion) keeps the previous status.
    assert_eq!(apply(&packet(0x06, &[0x04, 0x01]), &mut s, 0), Change::EAR);
    assert_eq!(s.primary_ear, Some(EarStatus::InEar));
    assert_eq!(s.secondary_ear, Some(EarStatus::OutOfEar));
}

#[test]
fn settings_and_capabilities() {
    let mut s = state();
    let c = apply(&setting(setting::CONVERSATION_AWARENESS, 0x01, 0), &mut s, 0);
    assert!(c.contains(Change::SETTINGS) && c.contains(Change::CAPABILITIES));
    assert_eq!(s.conversation_awareness(), Some(true));
    assert!(s.capabilities().has(Capabilities::CONVERSATION_AWARENESS));
    assert_eq!(apply(&setting(setting::CONVERSATION_AWARENESS, 0x01, 0), &mut s, 0), Change::NONE);

    apply(&setting(setting::MIC_SIDE, 0x02, 0), &mut s, 0);
    assert_eq!(s.mic_side(), Some(crate::settings::MicSide::Left));
    apply(&setting(setting::TONE_VOLUME, 0xC8, 0x50), &mut s, 0);
    assert_eq!(s.tone_volume(), Some(100));
    apply(&setting(setting::PRESS_SPEED, 0x05, 0), &mut s, 0);
    assert_eq!(s.press_speed(), None, "out of range");

    // Hearing aid: enrolled byte and enabled byte; enabled also needs Hearing Assist.
    assert!(apply(&setting(setting::HEARING_AID, 0x01, 0x01), &mut s, 0).contains(Change::SETTINGS));
    assert_eq!(s.hearing_aid_enrolled(), Some(true));
    assert!(!s.hearing_aid_enabled());
    apply(&setting(setting::HEARING_ASSIST, 0x01, 0), &mut s, 0);
    assert!(s.hearing_aid_enabled());

    // Adaptive strength only reveals the Adaptive feature.
    let c = apply(&setting(setting::ADAPTIVE_STRENGTH, 0x32, 0), &mut s, 0);
    assert_eq!(c, Change::CAPABILITIES);
    assert!(s.capabilities().has(Capabilities::ADAPTIVE));
}

#[test]
fn listening_mode_waits_for_sent_modes() {
    let mut s = state();
    // A report with nothing sent is shown, and listening mode 4 reveals Adaptive.
    let c = apply(&setting(setting::LISTENING_MODE, 4, 0), &mut s, 0);
    assert!(c.contains(Change::LISTENING_MODE));
    assert!(s.capabilities().has(Capabilities::LISTENING_MODE | Capabilities::ADAPTIVE));
    assert_eq!(s.listening_mode(), Some(ListeningMode::Adaptive));

    // The app sends NC then Transparency and shows the newest at once.
    let nc = s.push_listening_mode(2, 1000);
    let tr = s.push_listening_mode(3, 1100);
    s.set_setting(setting::LISTENING_MODE, 3);
    assert!(s.is_newest_listening_mode(tr) && !s.is_newest_listening_mode(nc));
    // The NC report clears NC but Transparency still waits: nothing changes on screen.
    assert_eq!(apply(&setting(setting::LISTENING_MODE, 2, 0), &mut s, 1200) & Change::LISTENING_MODE, Change::NONE);
    assert_eq!(s.listening_mode(), Some(ListeningMode::Transparency));
    // Transparency is never reported; after the quiet time the pair's last report (NC) wins.
    assert_eq!(s.expire_listening_modes(2000), (false, 1200 + LISTENING_MODE_QUIET_MS - 2000));
    assert_eq!(s.expire_listening_modes(1200 + LISTENING_MODE_QUIET_MS), (true, 0));
    assert_eq!(s.listening_mode(), Some(ListeningMode::NoiseCancellation));

    // A write that failed is dropped and the pair's mode shows again.
    let off = s.push_listening_mode(1, 5000);
    s.set_setting(setting::LISTENING_MODE, 1);
    assert!(s.drop_listening_mode(off));
    assert_eq!(s.listening_mode(), Some(ListeningMode::NoiseCancellation));
}

impl std::ops::BitAnd for Change {
    type Output = Change;
    fn bitand(self, rhs: Change) -> Change { Change(self.0 & rhs.0) }
}

#[test]
fn device_info_sets_identity_and_baseline() {
    let mut s = state();
    let mut body = vec![0x00; 5];
    body.extend_from_slice(b"Pods of Test\0A3063\0Apple Inc.\0SERIAL\0");
    let c = apply(&packet(0x1D, &body), &mut s, 0);
    assert!(c.contains(Change::IDENTITY) && c.contains(Change::CAPABILITIES));
    assert_eq!(s.name.as_deref(), Some("Pods of Test"));
    assert_eq!(s.model_number.as_deref(), Some("A3063"));
    assert_eq!(s.model_name.as_deref(), Some("AirPods Pro 3"));
    assert!(s.heart_rate_supported());
    assert_eq!(apply(&packet(0x1D, &body), &mut s, 0), Change::NONE);

    // An unknown model number falls back to plain AirPods with no baseline.
    let mut body = vec![0x00; 5];
    body.extend_from_slice(b"Other\0Z9999");
    apply(&packet(0x1D, &body), &mut s, 0);
    assert_eq!(s.model_name.as_deref(), Some("AirPods"));
    assert!(!s.heart_rate_supported());
}

#[test]
fn conversation_level_and_media_assist() {
    let mut s = state();
    assert_eq!(apply(&packet(0x4B, &[0, 0, 0, 0x03]), &mut s, 0), Change::CONVERSATION_LEVEL);
    assert_eq!(s.conversation_level, Some(3));
    assert_eq!(apply(&packet(0x4B, &[0, 0, 0, 0x03]), &mut s, 0), Change::NONE);

    let mut record = packet(0x53, &[0x84, 0x00, 0x02, 0x01, 0x01, 0x02]);
    record.resize(MEDIA_ASSIST_LENGTH, 0);
    let c = apply(&record, &mut s, 0);
    assert!(c.contains(Change::SETTINGS) && c.contains(Change::CAPABILITIES));
    assert_eq!(s.media_assist_calls(), Some(false), "needs Hearing Assist");
    apply(&setting(setting::HEARING_ASSIST, 1, 0), &mut s, 0);
    assert_eq!(s.media_assist_calls(), Some(true));
    assert_eq!(s.media_assist_media(), Some(false));
    let written = media_assist(s.media_assist_record().unwrap(), false, true);
    assert_eq!(written[10..12], [0x02, 0x01]);
    assert_eq!(written[12..], record[12..]);
    // A 0x53 of another length is not a record.
    assert_eq!(apply(&record[..100], &mut s, 0), Change::NONE);
}

#[test]
fn proximity_keys_reply() {
    let mut p = packet(0x31, &[0x03]);
    p.extend_from_slice(&[0x01, 0x00, 0x10, 0x00]);
    p.extend_from_slice(&[0x11; 16]);
    p.extend_from_slice(&[0x02, 0x00, 0x04, 0x00, 1, 2, 3, 4]);
    p.extend_from_slice(&[0x04, 0x00, 0x10, 0x00]);
    p.extend_from_slice(&[0x44; 16]);
    let keys = parse_keys(&p).unwrap().unwrap();
    assert_eq!(keys.irk, [0x11; 16]);
    assert_eq!(keys.enc_key, [0x44; 16]);
    // Without the ENC_KEY: a keys packet, but no keys.
    assert_eq!(parse_keys(&p[..p.len() - 20]), Some(None));
    assert_eq!(parse_keys(&REQUEST_KEYS), None);
}

/// A protobuf field: key varint then the value.
fn pb_varint(n: u64, v: u64) -> Vec<u8> { [varint(n << 3), varint(v)].concat() }
fn pb_bytes(n: u64, b: &[u8]) -> Vec<u8> { [varint(n << 3 | 2), varint(b.len() as u64), b.to_vec()].concat() }
fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

fn heart_rate_frame(bpm: u8, confidence: u8, log_type: u64) -> Vec<u8> {
    let mut reading = [0u8; 18];
    reading[1] = bpm;
    reading[2] = confidence;
    reading[15..].copy_from_slice(&[0x20, 0x00, 0x00]);
    let command = [pb_varint(1, 84), pb_bytes(3, &reading)].concat();
    let message = [pb_varint(2, log_type), pb_bytes(4, &command)].concat();
    let mut p = packet(0x17, &[0x00, 0x00, 0x10, 0x00]);
    p.extend_from_slice(&(message.len() as u16).to_le_bytes());
    p.extend_from_slice(&message);
    p
}

#[test]
fn heart_rate_readings() {
    assert_eq!(parse_heart_rate(&heart_rate_frame(72, 0x90, 1)), Some((72, 0x90)));
    assert_eq!(parse_heart_rate(&heart_rate_frame(72, 0x90, 2)), None, "log type");
    assert_eq!(parse_heart_rate(&heart_rate_frame(250, 0x90, 1)), None, "bpm out of range");
    assert_eq!(parse_heart_rate(&heart_rate_frame(72, 0x10, 3)), None, "low confidence");
    let mut cut = heart_rate_frame(72, 0x90, 1);
    cut.truncate(cut.len() - 3);
    assert_eq!(parse_heart_rate(&cut), None);

    let mut s = state();
    s.heart_rate = HeartRateStatus::Starting;
    let c = apply(&heart_rate_frame(64, 0xA0, 3), &mut s, 0);
    assert!(c.contains(Change::HEART_RATE));
    assert_eq!((s.heart_rate_bpm, s.heart_rate), (Some(64), HeartRateStatus::Streaming));
    assert!(s.heart_rate_supported());
}

#[test]
fn malformed_protobuf_is_refused() {
    // Field number 0, an unterminated varint, and a length past the end.
    for bad in [&[0x00, 0x01][..], &[0x08, 0xFF], &[0x0A, 0x05, 0x01]] {
        assert!(!is_message(bad), "{bad:02X?}");
    }
    assert!(is_message(&[]));
    assert!(is_message(&pb_varint(2, 300)));
}

#[test]
fn pod_settings_prefer_this_session() {
    let mut s = state();
    let fallback = PodSettings { listening_mode: Some(3), tone_volume: Some(50), hearing_aid_enabled: true, ..Default::default() };
    apply(&setting(setting::TONE_VOLUME, 80, 0x50), &mut s, 0);
    let p = s.pod_settings(&fallback);
    assert_eq!(p.listening_mode, Some(3));
    assert_eq!(p.tone_volume, Some(80));
    assert!(p.hearing_aid_enabled, "enabled comes from the fallback until 0x2C is reported");
}
