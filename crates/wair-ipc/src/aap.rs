//! `\\.\pipe\WPods.Aap`: one connection is one AAP channel (L2CAP PSM 0x1001) to one pair.
//!
//! 1. The app sends [`hello`] ("AP" + the pair's address).
//! 2. The service answers [`FromService::OpenResult`] with a Win32 error; nonzero closes the pipe.
//! 3. Then each app message is one AAP packet ([`ToService::Packet`]) or an HD voice message, and the
//!    service sends inbound packets, the channel's end, call-audio and voice-link changes.
//!
//! Closing the pipe closes the channel.

use crate::{DecodeError, split, u16_at, u32_at, u64_at};

pub const DATA: u8 = 0x00;
pub const ENDED: u8 = 0x01;
pub const OPEN_RESULT: u8 = 0x02;
pub const CALL_AUDIO: u8 = 0x03;
pub const VOICE_STATE: u8 = 0x04;
pub const VOICE_DATA: u8 = 0x05;
pub const VOICE_CONTROL: u8 = 0xF1;
pub const VOICE_DOWNLINK: u8 = 0xF2;
pub const VOICE_SILENCE: u8 = 0xF3;

/// The longest AAP packet one message may carry.
pub const MAX_PACKET: usize = 1691;
pub const HELLO_LEN: usize = 10;

/// The app's first message: "AP" + the pair's Bluetooth address.
pub fn hello(address: u64) -> [u8; HELLO_LEN] {
    let mut m = [0; HELLO_LEN];
    m[..2].copy_from_slice(b"AP");
    m[2..].copy_from_slice(&address.to_le_bytes());
    m
}

/// The address in a hello, or `None` when the message is not one.
pub fn parse_hello(m: &[u8]) -> Option<u64> {
    (m.len() >= HELLO_LEN && m.starts_with(b"AP")).then(|| u64_at(m, 2))
}

/// State of the HD voice link (SCO/eSCO the service runs with the pair).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceLinkState {
    Down = 0,
    Up = 1,
    Failed = 2,
}

/// The voice link's parameters, sent on every change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceLink {
    pub state: VoiceLinkState,
    /// HFP codec ID (1 CVSD, 2 mSBC, 3 LC3-SWB).
    pub codec: u16,
    /// Interval in slots of 0.625 ms.
    pub interval: u8,
    pub packet_in: u16,
    pub packet_out: u16,
}

/// Service to app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FromService<'a> {
    /// One inbound AAP packet.
    Data(&'a [u8]),
    /// The channel ended: 1167 link lost, 0 closed by the AirPods. The pipe closes after it.
    Ended(u32),
    /// Answer to the hello: 0 open, else a Win32 error (see [`crate::error`]).
    OpenResult(u32),
    /// Hands-Free call audio starting or up (`true`) or ended (`false`).
    CallAudio(bool),
    VoiceState(VoiceLink),
    /// Uplink voice data as it came over the air, in whole packets.
    VoiceData(&'a [u8]),
}

impl<'a> FromService<'a> {
    pub fn decode(m: &'a [u8]) -> Result<Self, DecodeError> {
        let (kind, rest) = split(m, 0)?;
        Ok(match kind {
            DATA => Self::Data(rest),
            ENDED => Self::Ended(u32_at(split(m, 4)?.1, 0)),
            OPEN_RESULT => Self::OpenResult(u32_at(split(m, 4)?.1, 0)),
            CALL_AUDIO => Self::CallAudio(split(m, 1)?.1[0] != 0),
            VOICE_STATE => {
                let b = split(m, 8)?.1;
                let state = match b[0] {
                    0 => VoiceLinkState::Down,
                    1 => VoiceLinkState::Up,
                    2 => VoiceLinkState::Failed,
                    _ => return Err(DecodeError::BadValue { kind }),
                };
                Self::VoiceState(VoiceLink { state, codec: u16_at(b, 1), interval: b[3], packet_in: u16_at(b, 4), packet_out: u16_at(b, 6) })
            }
            VOICE_DATA => Self::VoiceData(rest),
            other => return Err(DecodeError::UnknownKind(other)),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Self::Data(p) => with_kind(DATA, p),
            Self::Ended(e) => with_kind(ENDED, &e.to_le_bytes()),
            Self::OpenResult(e) => with_kind(OPEN_RESULT, &e.to_le_bytes()),
            Self::CallAudio(on) => vec![CALL_AUDIO, u8::from(on)],
            Self::VoiceState(v) => {
                let mut m = vec![VOICE_STATE, v.state as u8];
                m.extend_from_slice(&v.codec.to_le_bytes());
                m.push(v.interval);
                m.extend_from_slice(&v.packet_in.to_le_bytes());
                m.extend_from_slice(&v.packet_out.to_le_bytes());
                m
            }
            Self::VoiceData(d) => with_kind(VOICE_DATA, d),
        }
    }
}

/// App to service, once the channel is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToService<'a> {
    /// One outbound AAP packet, sent as it is (AAP packets never start with 0xF1..0xF3).
    Packet(&'a [u8]),
    /// Start (`true`) or stop the HD voice link.
    VoiceControl(bool),
    /// Downlink voice data in the link's framing, queued and sent at the link's pace.
    VoiceDownlink(&'a [u8]),
    /// One framed silent unit, sent whenever the downlink queue is empty.
    VoiceSilence(&'a [u8]),
}

impl<'a> ToService<'a> {
    pub fn decode(m: &'a [u8]) -> Result<Self, DecodeError> {
        let (kind, rest) = split(m, 0)?;
        if m.len() > MAX_PACKET {
            return Err(DecodeError::TooLong { kind, len: m.len() });
        }
        Ok(match kind {
            VOICE_CONTROL => Self::VoiceControl(split(m, 1)?.1[0] != 0),
            VOICE_DOWNLINK => Self::VoiceDownlink(rest),
            VOICE_SILENCE => Self::VoiceSilence(rest),
            _ => Self::Packet(m),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Self::Packet(p) => p.to_vec(),
            Self::VoiceControl(on) => vec![VOICE_CONTROL, u8::from(on)],
            Self::VoiceDownlink(d) => with_kind(VOICE_DOWNLINK, d),
            Self::VoiceSilence(d) => with_kind(VOICE_SILENCE, d),
        }
    }
}

fn with_kind(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(1 + body.len());
    m.push(kind);
    m.extend_from_slice(body);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: u64 = 0x0011_2233_4455;

    #[test]
    fn hello_is_ap_then_the_address() {
        assert_eq!(hello(ADDRESS), [b'A', b'P', 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0, 0]);
        assert_eq!(parse_hello(&hello(ADDRESS)), Some(ADDRESS));
        assert_eq!(parse_hello(b"XP\0\0\0\0\0\0\0\0"), None);
        assert_eq!(parse_hello(b"AP\0"), None);
    }

    #[test]
    fn open_result_matches_the_csharp_reader() {
        // ServicePipes.OpenAap: exactly 5 bytes, 0x02 + i32 LE.
        assert_eq!(FromService::OpenResult(1167).encode(), [0x02, 0x8F, 0x04, 0, 0]);
        assert_eq!(FromService::decode(&[0x02, 0xC9, 0x04, 0, 0]), Ok(FromService::OpenResult(1225)));
        assert_eq!(FromService::decode(&[0x02, 0, 0]), Err(DecodeError::TooShort { kind: 0x02, len: 3 }));
    }

    #[test]
    fn service_messages_round_trip() {
        let packet = [0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x00, 0x55];
        let voice = VoiceLink { state: VoiceLinkState::Up, codec: 2, interval: 12, packet_in: 60, packet_out: 60 };
        for m in [
            FromService::Data(&packet),
            FromService::Ended(0),
            FromService::Ended(1167),
            FromService::OpenResult(0),
            FromService::CallAudio(true),
            FromService::CallAudio(false),
            FromService::VoiceState(voice),
            FromService::VoiceData(&[1, 2, 3]),
        ] {
            assert_eq!(FromService::decode(&m.encode()), Ok(m));
        }
    }

    #[test]
    fn voice_state_layout() {
        let v = VoiceLink { state: VoiceLinkState::Failed, codec: 0x0302, interval: 6, packet_in: 0x003C, packet_out: 0x0078 };
        assert_eq!(FromService::VoiceState(v).encode(), [0x04, 2, 0x02, 0x03, 6, 0x3C, 0, 0x78, 0]);
        assert_eq!(FromService::decode(&[0x04, 9, 0, 0, 0, 0, 0, 0, 0]), Err(DecodeError::BadValue { kind: 0x04 }));
    }

    #[test]
    fn app_messages_round_trip_and_aap_packets_pass_unchanged() {
        let packet = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00];
        assert_eq!(ToService::Packet(&packet).encode(), packet);
        for m in [ToService::Packet(&packet), ToService::VoiceControl(true), ToService::VoiceDownlink(&[9; 60]), ToService::VoiceSilence(&[0; 60])] {
            assert_eq!(ToService::decode(&m.encode()), Ok(m));
        }
        let long = vec![0u8; MAX_PACKET + 1];
        assert!(matches!(ToService::decode(&long), Err(DecodeError::TooLong { .. })));
    }

    #[test]
    fn extra_bytes_are_ignored_like_the_csharp_readers() {
        assert_eq!(FromService::decode(&[0x03, 1, 0xFF, 0xFF]), Ok(FromService::CallAudio(true)));
        assert_eq!(FromService::decode(&[0x01, 0, 0, 0, 0, 7]), Ok(FromService::Ended(0)));
    }
}
