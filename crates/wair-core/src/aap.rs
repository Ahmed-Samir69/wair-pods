//! AAP (Apple's accessory protocol on L2CAP PSM 0x1001): the packets the app sends, and the
//! parser that applies inbound packets to a [`DeviceState`] (`Aap.cs`).
//!
//! Every packet after the handshake starts `04 00 04 00`, then a little-endian u16 opcode.

use crate::device::{Battery, BatteryStatus, Change, DeviceState, EarStatus, HeartRateStatus, ListeningMode};
use crate::models;
use crate::settings::{Capabilities, ProximityKeys};

/// Control-setting ids (opcode 0x09).
pub mod setting {
    pub const MIC_SIDE: u8 = 0x01;
    pub const EAR_DETECTION: u8 = 0x0A;
    pub const LISTENING_MODE: u8 = 0x0D;
    pub const PRESS_SPEED: u8 = 0x17;
    pub const HOLD_DURATION: u8 = 0x18;
    /// The stem press-and-hold cycle bitmask.
    pub const STEM_MODES: u8 = 0x1A;
    pub const ONE_BUD_ANC: u8 = 0x1B;
    pub const TONE_VOLUME: u8 = 0x1F;
    pub const PERSONALIZED_VOLUME: u8 = 0x26;
    pub const CONVERSATION_AWARENESS: u8 = 0x28;
    pub const HEARING_AID: u8 = 0x2C;
    pub const ADAPTIVE_STRENGTH: u8 = 0x2E;
    pub const HEART_RATE_STATE: u8 = 0x30;
    pub const HEARING_ASSIST: u8 = 0x33;
    pub const ALLOW_OFF: u8 = 0x34;
}

/// Battery components (opcode 0x04).
pub mod component {
    pub const HEADPHONE: u8 = 0x01;
    pub const RIGHT: u8 = 0x02;
    pub const LEFT: u8 = 0x04;
    pub const CASE: u8 = 0x08;
}

// Media Assist record (opcode 0x53): 04 00 04 00 53 00, length 84 00, version 02, voice enrolled,
// calls flag, media flag (01 on, 02 off), then four eight-float32 curves. Writes send the reported
// record back with only the two flags changed, as Apple hosts do.
pub const MEDIA_ASSIST_LENGTH: usize = 140;
pub const MEDIA_ASSIST_CALLS_OFFSET: usize = 10;
pub const MEDIA_ASSIST_MEDIA_OFFSET: usize = 11;

pub const HEART_RATE_SERVICE: u8 = 0x54;
pub const HEART_RATE_LEGACY_SERVICE: u8 = 0x13;

const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
const KEYS_OPCODE: u16 = 0x31;

pub const HANDSHAKE: [u8; 16] = [0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
pub const FEATURE_FLAGS: [u8; 14] = [0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00, 0, 0, 0, 0, 0, 0];
/// Key mask 0x0005 = IRK | ENC_KEY; the reply is opcode 0x31.
pub const REQUEST_KEYS: [u8; 8] = [0x04, 0x00, 0x04, 0x00, 0x30, 0x00, 0x05, 0x00];

pub const HEART_RATE_CONNECT_SERVICE_0: [u8; 16] = [0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
pub const HEART_RATE_CAPABILITIES_SERVICE_0: [u8; 7] = [0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
pub const HEART_RATE_CONNECT_SERVICE_4: [u8; 16] = [0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x03, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
pub const HEART_RATE_CAPABILITIES_SERVICE_4: [u8; 7] = [0x04, 0x00, 0x04, 0x00, 0x01, 0x00, 0x00];
pub const HEART_RATE_POWER_ON: [u8; 11] = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x30, 0x01, 0x00, 0x00, 0x00];

/// The 0x0F notification filter. Byte 8 tells the buds the host's Ear detection setting, as Apple
/// hosts do: FF on, FD off.
pub fn request_notifications(ear_detection: bool) -> [u8; 10] {
    [0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, if ear_detection { 0xFF } else { 0xFD }, 0xFF]
}

/// AAP booleans: 01 on, 02 off.
pub fn bool_byte(on: bool) -> u8 { if on { 0x01 } else { 0x02 } }

pub fn setting(id: u8, value: u8, extra: u8) -> [u8; 11] { [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, id, value, extra, 0x00, 0x00] }

/// 0x1F: byte 8 = 0x50 (live: 09 00 1F 50 50 00 00).
pub fn tone_volume(volume: u8) -> [u8; 11] { setting(setting::TONE_VOLUME, volume, 0x50) }

/// 0x2C: byte 7 = enrolled (always 01 when sent), byte 8 = enabled.
pub fn hearing_aid(on: bool) -> [u8; 11] { setting(setting::HEARING_AID, 0x01, bool_byte(on)) }

/// A reported 0x53 record with the calls and media flags set; every other byte unchanged.
pub fn media_assist(record: &[u8], calls: bool, media: bool) -> Vec<u8> {
    let mut p = record.to_vec();
    p[MEDIA_ASSIST_CALLS_OFFSET] = bool_byte(calls);
    p[MEDIA_ASSIST_MEDIA_OFFSET] = bool_byte(media);
    p
}

pub fn heart_rate_stream(sequence: u8, service: u8, period_us: u32) -> Vec<u8> {
    let mut p = vec![
        0x04, 0x00, 0x04, 0x00, 0x17, 0x00, 0x00, 0x00, 0x10, 0x00, 0x11, 0x00,
        0x08, sequence & 0x7F, 0x10, 0x02, 0x42, 0x0B, 0x08, service, 0x10, 0x02, 0x1A, 0x05, 0x01,
    ];
    p.extend_from_slice(&period_us.to_le_bytes());
    p
}

/// Only the Off, Noise Cancellation, Transparency and Adaptive bits, at least two of them.
pub fn is_valid_stem_modes(modes: u8) -> bool { crate::settings::StemModes(modes).is_valid() }

fn has_header(p: &[u8]) -> bool { p.len() >= 6 && p[..4] == HEADER }

fn opcode(p: &[u8]) -> u16 { u16::from_le_bytes([p[4], p[5]]) }

/// True for a 0x09 control-setting packet.
pub fn is_setting(p: &[u8]) -> bool { p.len() >= 8 && has_header(p) && opcode(p) == 0x09 }

/// Applies one inbound packet to `state`; returns what changed. `now_ms` is any monotonic clock.
pub fn apply(p: &[u8], state: &mut DeviceState, now_ms: u64) -> Change {
    if !has_header(p) {
        return Change::NONE;
    }
    match opcode(p) {
        0x04 if p.len() >= 7 => apply_battery(p, state),
        0x06 if p.len() >= 8 => apply_ear(p, state),
        // Bud role (apple-wireshark AACP dissector): 01 = left is primary, 02 = right is primary.
        0x08 if p.len() >= 7 && matches!(p[6], 0x01 | 0x02) => {
            state.set_primary_pod(if p[6] == 0x01 { component::LEFT } else { component::RIGHT }, true)
        }
        0x09 if p.len() >= 8 => {
            let changed = if p[6] == setting::LISTENING_MODE {
                if state.report_listening_mode(p[7], now_ms) { Change::LISTENING_MODE } else { Change::NONE }
            } else {
                apply_setting(p, state)
            };
            changed | state.observe(capability_of(p[6], p[7]))
        }
        0x17 => apply_heart_rate(p, state),
        0x1D if p.len() >= 12 => apply_device_info(p, state),
        0x4B if p.len() >= 10 => {
            if state.conversation_level == Some(p[9]) {
                return Change::NONE;
            }
            state.conversation_level = Some(p[9]);
            Change::CONVERSATION_LEVEL
        }
        0x53 if is_media_assist_record(p) => {
            let changed = if state.set_media_assist(p) { Change::SETTINGS } else { Change::NONE };
            changed | state.observe(Capabilities(Capabilities::MEDIA_ASSIST))
        }
        _ => Change::NONE,
    }
}

/// Parses the 0x31 reply: count, then {type u16, length u16, key} entries. `None` if this is not a
/// keys packet; `Some(None)` if it is but lacks the IRK or the ENC_KEY.
pub fn parse_keys(p: &[u8]) -> Option<Option<ProximityKeys>> {
    if p.len() < 7 || !has_header(p) || opcode(p) != KEYS_OPCODE {
        return None;
    }
    let (mut irk, mut enc_key) = (None, None);
    let mut offset = 7;
    for _ in 0..p[6] {
        if offset + 4 > p.len() {
            break;
        }
        let kind = u16::from_le_bytes([p[offset], p[offset + 1]]);
        let length = u16::from_le_bytes([p[offset + 2], p[offset + 3]]) as usize;
        offset += 4;
        if length > p.len() - offset {
            break;
        }
        let key = &p[offset..offset + length];
        offset += length;
        let Ok(key) = <[u8; 16]>::try_from(key) else { continue };
        match kind {
            0x0001 => irk = Some(key),
            0x0004 => enc_key = Some(key),
            _ => {}
        }
    }
    Some(irk.zip(enc_key).map(|(irk, enc_key)| ProximityKeys { irk, enc_key }))
}

fn apply_battery(p: &[u8], state: &mut DeviceState) -> Change {
    let mut changed = false;
    // The first pod component in the packet is the primary bud.
    let mut first_pod = 0;
    for i in 0..p[6] as usize {
        let offset = 7 + i * 5;
        if offset + 4 >= p.len() {
            break;
        }
        let level = p[offset + 2];
        // Level FF = component absent; status 04 = disconnected (level meaningless); 01/05 = charging.
        let battery = if level == 0xFF {
            Battery::default()
        } else {
            let level = Some(level.min(100));
            match p[offset + 3] {
                0x04 => Battery::new(None, BatteryStatus::Disconnected),
                0x01 | 0x05 => Battery::new(level, BatteryStatus::Charging),
                0x02 => Battery::new(level, BatteryStatus::Discharging),
                _ => Battery::new(level, BatteryStatus::Unknown),
            }
        };
        changed |= state.set_battery(p[offset], battery);
        if first_pod == 0 && matches!(p[offset], component::LEFT | component::RIGHT | component::HEADPHONE) {
            first_pod = p[offset];
        }
    }
    let change = if changed { Change::BATTERY } else { Change::NONE };
    if first_pod == 0 { change } else { change | state.set_primary_pod(first_pod, false) }
}

// Length 0x84, version 02 and enrolled/calls/media bytes 00..02; other 0x53 messages are ignored.
fn is_media_assist_record(p: &[u8]) -> bool {
    p.len() == MEDIA_ASSIST_LENGTH
        && p[6] == 0x84
        && p[7] == 0x00
        && p[8] == 0x02
        && p[9] <= 2
        && p[MEDIA_ASSIST_CALLS_OFFSET] <= 2
        && p[MEDIA_ASSIST_MEDIA_OFFSET] <= 2
}

fn apply_ear(p: &[u8], state: &mut DeviceState) -> Change {
    let primary = ear(p[6], state.primary_ear);
    let secondary = ear(p[7], state.secondary_ear);
    if primary == state.primary_ear && secondary == state.secondary_ear {
        return Change::NONE;
    }
    state.primary_ear = primary;
    state.secondary_ear = secondary;
    Change::EAR
}

// 04 = bud in motion (transitional): keep the previous state.
fn ear(value: u8, previous: Option<EarStatus>) -> Option<EarStatus> {
    Some(match value {
        0x00 => EarStatus::InEar,
        0x01 => EarStatus::OutOfEar,
        0x02 => EarStatus::InCase,
        0x03 => EarStatus::Disconnected,
        0x04 => return previous,
        _ => EarStatus::Unknown,
    })
}

/// Applies a 0x09 setting packet (inbound, or one the app wrote) without recording capabilities.
pub fn apply_setting(p: &[u8], state: &mut DeviceState) -> Change {
    if p.len() < 8 {
        return Change::NONE;
    }
    let (id, value) = (p[6], p[7]);
    use setting::*;
    match id {
        LISTENING_MODE => {
            if state.set_setting(id, value) { Change::LISTENING_MODE } else { Change::NONE }
        }
        HEARING_AID => {
            if p.len() < 9 {
                return Change::NONE;
            }
            // Both are applied, even when the first changed.
            let a = state.set_setting(id, value);
            let b = state.set_hearing_aid_enabled(p[8]);
            if a | b { Change::SETTINGS } else { Change::NONE }
        }
        MIC_SIDE | EAR_DETECTION | PRESS_SPEED | HOLD_DURATION | ONE_BUD_ANC | TONE_VOLUME | PERSONALIZED_VOLUME
        | CONVERSATION_AWARENESS | HEARING_ASSIST | ALLOW_OFF | STEM_MODES => {
            if state.set_setting(id, value) { Change::SETTINGS } else { Change::NONE }
        }
        _ => Change::NONE,
    }
}

fn capability_of(id: u8, value: u8) -> Capabilities {
    use setting::*;
    Capabilities(match id {
        LISTENING_MODE if value == ListeningMode::Adaptive as u8 => Capabilities::LISTENING_MODE | Capabilities::ADAPTIVE,
        LISTENING_MODE => Capabilities::LISTENING_MODE,
        ADAPTIVE_STRENGTH => Capabilities::ADAPTIVE,
        EAR_DETECTION => Capabilities::EAR_DETECTION,
        CONVERSATION_AWARENESS => Capabilities::CONVERSATION_AWARENESS,
        ONE_BUD_ANC => Capabilities::ONE_BUD_ANC,
        PERSONALIZED_VOLUME => Capabilities::PERSONALIZED_VOLUME,
        ALLOW_OFF => Capabilities::ALLOW_OFF,
        MIC_SIDE => Capabilities::MIC_SIDE,
        PRESS_SPEED => Capabilities::PRESS_SPEED,
        HOLD_DURATION => Capabilities::HOLD_DURATION,
        TONE_VOLUME => Capabilities::TONE_VOLUME,
        HEARING_AID => Capabilities::HEARING_AID,
        HEART_RATE_STATE => Capabilities::HEART_RATE,
        _ => 0,
    })
}

fn apply_device_info(p: &[u8], state: &mut DeviceState) -> Change {
    // Strings start at offset 11 (bytes 6..10 undecoded): name, model number, manufacturer, serial, ...
    let mut fields = p[11..].split(|&b| b == 0).map(|s| String::from_utf8_lossy(s).trim().to_string());
    let name = fields.next().unwrap_or_default();
    let number = fields.next().unwrap_or_default();
    if state.name.as_deref() == Some(name.as_str()) && state.model_number.as_deref() == Some(number.as_str()) {
        return Change::NONE;
    }
    let model = models::from_model_number(&number).unwrap_or(&models::UNKNOWN);
    state.name = Some(name);
    state.model_number = Some(number);
    state.model_name = Some(model.name.to_string());
    Change::IDENTITY | state.set_baseline(model.capabilities)
}

// ---- heart rate: a 0x17 RTBuddy frame with a protobuf payload ----

const MAX_PROTO_LENGTH: usize = 16 * 1024;
const MAX_PROTO_FIELDS: usize = 96;
const MAX_PROTO_FIELD_NUMBER: u64 = 4096;
const MAX_DEPTH: usize = 3;

fn apply_heart_rate(p: &[u8], state: &mut DeviceState) -> Change {
    let Some((bpm, confidence)) = parse_heart_rate(p) else { return Change::NONE };
    state.heart_rate_bpm = Some(bpm);
    state.heart_rate_confidence = confidence;
    state.heart_rate_available = true;
    if state.heart_rate != HeartRateStatus::Off {
        state.heart_rate = HeartRateStatus::Streaming;
    }
    Change::HEART_RATE | state.observe(Capabilities(Capabilities::HEART_RATE))
}

/// (bpm, confidence) from a heart-rate frame.
pub fn parse_heart_rate(p: &[u8]) -> Option<(u8, u8)> {
    if p.len() < 12 || p[8] != 0x10 || p[9] != 0x00 {
        return None;
    }
    let length = u16::from_le_bytes([p[10], p[11]]) as usize;
    let message = p.get(12..12 + length)?;
    if !is_message(message) {
        return None;
    }
    let log_type = fields(message).find(|f| f.number == 2 && f.wire == 0).map(|f| f.scalar);
    if !matches!(log_type, Some(1 | 3)) {
        return None;
    }
    fields(message).filter(|f| f.wire == 2).find_map(|f| find_command(f.bytes, 0))
}

// A message whose field 1 is a heart-rate service (19, 20, 84) carrying the reading in field 3.
fn find_command(data: &[u8], depth: usize) -> Option<(u8, u8)> {
    if depth > MAX_DEPTH || !is_message(data) {
        return None;
    }
    let service = fields(data).find(|f| f.number == 1 && f.wire == 0).map(|f| f.scalar);
    if matches!(service, Some(19 | 20 | 84))
        && let Some(r) = fields(data).filter(|f| f.number == 3 && f.wire == 2).find_map(|f| find_payload(f.bytes, 0))
    {
        return Some(r);
    }
    fields(data).filter(|f| f.wire == 2).find_map(|f| find_command(f.bytes, depth + 1))
}

fn find_payload(data: &[u8], depth: usize) -> Option<(u8, u8)> {
    if data.len() == 18
        && let Some(r) = reading(data)
    {
        return Some(r);
    }
    if depth >= MAX_DEPTH || !is_message(data) {
        return None;
    }
    fields(data).filter(|f| f.wire == 2).find_map(|f| find_payload(f.bytes, depth + 1))
}

fn reading(d: &[u8]) -> Option<(u8, u8)> {
    let (bpm, confidence) = (d[1], d[2]);
    if !(30..=220).contains(&bpm) || confidence < 0x80 {
        return None;
    }
    let tail = (d[15], d[16], d[17]);
    matches!(tail, (0x10, 0x00, 0x00 | 0x80) | (0x20, 0x00, 0x00) | (0x20, 0x80, 0x00) | (0x20, 0x02, 0x80) | (0x20, 0x82, 0x80))
        .then_some((bpm, confidence))
}

fn is_message(data: &[u8]) -> bool {
    if data.len() > MAX_PROTO_LENGTH {
        return false;
    }
    let mut pos = 0;
    let mut count = 0;
    while pos < data.len() {
        count += 1;
        if count > MAX_PROTO_FIELDS || read_field(data, &mut pos).is_none() {
            return false;
        }
    }
    true
}

struct Field<'a> {
    number: u64,
    wire: u8,
    scalar: u64,
    bytes: &'a [u8],
}

/// The fields of a protobuf message, stopping at the end or at malformed data.
fn fields(data: &[u8]) -> impl Iterator<Item = Field<'_>> {
    let mut pos = 0;
    std::iter::from_fn(move || read_field(data, &mut pos))
}

fn read_field<'a>(data: &'a [u8], pos: &mut usize) -> Option<Field<'a>> {
    if *pos >= data.len() {
        return None;
    }
    let key = read_varint(data, pos)?;
    let (number, wire) = (key >> 3, (key & 7) as u8);
    if number == 0 || number > MAX_PROTO_FIELD_NUMBER {
        return None;
    }
    let mut field = Field { number, wire, scalar: 0, bytes: &[] };
    match wire {
        0 => field.scalar = read_varint(data, pos)?,
        2 => {
            let length = read_varint(data, pos)?;
            if length > (data.len() - *pos) as u64 {
                return None;
            }
            field.bytes = &data[*pos..*pos + length as usize];
            *pos += length as usize;
        }
        1 | 5 => {
            let size = if wire == 1 { 8 } else { 4 };
            if data.len() - *pos < size {
                return None;
            }
            field.bytes = &data[*pos..*pos + size];
            *pos += size;
        }
        _ => return None,
    }
    Some(field)
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    while *pos < data.len() && shift < 64 {
        let b = data[*pos];
        *pos += 1;
        if shift == 63 && b > 1 {
            return None;
        }
        value |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests;
