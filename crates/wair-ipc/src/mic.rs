//! `\\.\pipe\WPods.Mic`: the virtual microphone ("Headset (A2DP, <name>)", or "Headset (HD, ...)"
//! for HD voice). One client at a time.

use crate::{DecodeError, i64_at, split, u64_at};

pub const DEVICE: u8 = 0x10;
pub const PCM: u8 = 0x11;
pub const CAPTURE: u8 = 0x12;

/// Flag of [`ToService::Device`]: the name came from the AirPods (else it is Windows' name, used
/// only while the service has none).
pub const FLAG_NAME_REPORTED: u8 = 1;
/// Flag of [`ToService::Device`]: the mic carries HD voice.
pub const FLAG_HD_VOICE: u8 = 2;

/// The most PCM bytes one message carries.
pub const MAX_PCM: usize = 65536;

/// App to service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToService<'a> {
    /// The pair whose mic to show, on connect and on change; address 0 = no mic.
    Device { address: u64, flags: u8, name: &'a str },
    /// Mono 48 kHz s16le PCM (even length, at most [`MAX_PCM`] bytes); `position` is the first
    /// sample's place on the AirPods' clock, in 48 kHz samples.
    Pcm { position: i64, pcm: &'a [u8] },
}

impl<'a> ToService<'a> {
    pub fn decode(m: &'a [u8]) -> Result<Self, DecodeError> {
        let (kind, _) = split(m, 0)?;
        match kind {
            DEVICE => {
                let b = split(m, 9)?.1;
                // The C# reader decodes the name leniently; an invalid name here is a bad message.
                let name = std::str::from_utf8(&b[9..]).map_err(|_| DecodeError::BadValue { kind })?;
                Ok(Self::Device { address: u64_at(b, 0), flags: b[8], name })
            }
            PCM => {
                let b = split(m, 8)?.1;
                if b.len() - 8 > MAX_PCM {
                    return Err(DecodeError::TooLong { kind, len: m.len() });
                }
                Ok(Self::Pcm { position: i64_at(b, 0), pcm: &b[8..] })
            }
            other => Err(DecodeError::UnknownKind(other)),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Self::Device { address, flags, name } => {
                let mut m = Vec::with_capacity(10 + name.len());
                m.push(DEVICE);
                m.extend_from_slice(&address.to_le_bytes());
                m.push(flags);
                m.extend_from_slice(name.as_bytes());
                m
            }
            Self::Pcm { position, pcm } => {
                let mut m = Vec::with_capacity(9 + pcm.len());
                m.push(PCM);
                m.extend_from_slice(&position.to_le_bytes());
                m.extend_from_slice(pcm);
                m
            }
        }
    }
}

/// Service to app: whether an app is recording from the mic, after connect and on change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capture(pub bool);

impl Capture {
    pub fn decode(m: &[u8]) -> Result<Self, DecodeError> {
        match split(m, 1)? {
            (CAPTURE, b) => Ok(Self(b[0] != 0)),
            (other, _) => Err(DecodeError::UnknownKind(other)),
        }
    }

    pub fn encode(self) -> [u8; 2] { [CAPTURE, u8::from(self.0)] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_layout_matches_virtual_mic_cs() {
        // VirtualMic.cs: 0x10, u64 LE address, flags, UTF-8 name.
        let m = ToService::Device { address: 0xA1B2_C3D4_E5F6, flags: FLAG_NAME_REPORTED | FLAG_HD_VOICE, name: "AirPods Pro" };
        let bytes = m.encode();
        assert_eq!(&bytes[..10], &[0x10, 0xF6, 0xE5, 0xD4, 0xC3, 0xB2, 0xA1, 0, 0, 3]);
        assert_eq!(&bytes[10..], "AirPods Pro".as_bytes());
        assert_eq!(ToService::decode(&bytes), Ok(m));
    }

    #[test]
    fn no_mic_is_address_zero_with_an_empty_name() {
        let m = ToService::Device { address: 0, flags: 0, name: "" };
        assert_eq!(m.encode(), [0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(ToService::decode(&m.encode()), Ok(m));
    }

    #[test]
    fn pcm_round_trips_and_is_capped() {
        let pcm = [1u8, 0, 2, 0, 0xFF, 0x7F];
        let m = ToService::Pcm { position: -48_000, pcm: &pcm };
        let bytes = m.encode();
        assert_eq!(&bytes[..9], &[0x11, 0x80, 0x44, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(ToService::decode(&bytes), Ok(m));
        let big = ToService::Pcm { position: 0, pcm: &vec![0; MAX_PCM + 2] }.encode();
        assert!(matches!(ToService::decode(&big), Err(DecodeError::TooLong { .. })));
    }

    #[test]
    fn capture() {
        assert_eq!(Capture(true).encode(), [0x12, 1]);
        assert_eq!(Capture::decode(&[0x12, 0]), Ok(Capture(false)));
        assert_eq!(Capture::decode(&[0x12]), Err(DecodeError::TooShort { kind: 0x12, len: 1 }));
    }
}
