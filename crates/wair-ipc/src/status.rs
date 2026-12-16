//! `\\.\pipe\WPods.Service`: the service's state and updates, and the app's requests.

use crate::{DecodeError, split, u64_at};

pub const STATE: u8 = 0x20;
pub const RETRY: u8 = 0x21;
pub const UPDATE_INFO: u8 = 0x22;
pub const SET_AUTO_UPDATE: u8 = 0x23;
pub const CHECK_UPDATE: u8 = 0x24;
pub const UPDATE_NOW: u8 = 0x25;
pub const APP_STARTED: u8 = 0x26;
pub const SET_HD_VOICE: u8 = 0x27;
pub const ADVERT: u8 = 0x28;

/// Flags of [`FromService::UpdateInfo`].
pub const UPDATE_FLAG_AUTO: u8 = 1;
pub const UPDATE_FLAG_CHECKED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// Taking over the adapter.
    Starting = 0,
    /// The adapter runs through the service; every feature works.
    Running = 1,
    /// The Guard gave the adapter back to Windows' own driver after repeated failures (error B2).
    Native = 2,
    /// No adapter to take over. Detail: "not-usb" (error B3), "none", or "usbip-missing".
    Unsupported = 3,
    /// An update is installing: the app closes and the new service reopens it.
    Updating = 4,
}

impl ServiceState {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Starting,
            1 => Self::Running,
            2 => Self::Native,
            3 => Self::Unsupported,
            4 => Self::Updating,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    Idle = 0,
    Checking = 1,
    Downloading = 2,
    /// Downloaded and verified; installs at the next app or Windows start, or on "Update now".
    Ready = 3,
    Installing = 4,
}

impl UpdateStatus {
    /// Unknown values read as `Idle`, as the C# app's enum cast would show nothing for them.
    fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::Checking,
            2 => Self::Downloading,
            3 => Self::Ready,
            4 => Self::Installing,
            _ => Self::Idle,
        }
    }
}

/// The update state; strings are empty when not set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub status: UpdateStatus,
    pub auto: bool,
    /// A check has finished since the service started.
    pub checked: bool,
    pub installed: String,
    pub available: String,
    pub notes_url: String,
    pub error: String,
}

/// An AirPods proximity advert as the radio heard it, the way Windows' advertisement watcher would
/// report it: Windows' own watcher may hear nothing while the service sees every advert pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advert {
    pub address: u64,
    /// 1 for a random address, else 0.
    pub kind: u8,
    pub rssi: i16,
    /// Apple's manufacturer data after the company ID: type 0x07 first.
    pub data: Vec<u8>,
}

/// Service to app, after connect and on every change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FromService {
    State { state: ServiceState, detail: String },
    UpdateInfo(UpdateInfo),
    Advert(Advert),
}

impl FromService {
    pub fn decode(m: &[u8]) -> Result<Self, DecodeError> {
        let (kind, _) = split(m, 0)?;
        match kind {
            STATE => {
                let b = split(m, 1)?.1;
                let state = ServiceState::from_byte(b[0]).ok_or(DecodeError::BadValue { kind })?;
                Ok(Self::State { state, detail: String::from_utf8_lossy(&b[1..]).into_owned() })
            }
            UPDATE_INFO => {
                let b = split(m, 2)?.1;
                // "installed\0available\0notes URL\0error"; missing fields are empty.
                let text = String::from_utf8_lossy(&b[2..]);
                let mut f = text.split('\0').map(str::to_owned);
                Ok(Self::UpdateInfo(UpdateInfo {
                    status: UpdateStatus::from_byte(b[0]),
                    auto: b[1] & UPDATE_FLAG_AUTO != 0,
                    checked: b[1] & UPDATE_FLAG_CHECKED != 0,
                    installed: f.next().unwrap_or_default(),
                    available: f.next().unwrap_or_default(),
                    notes_url: f.next().unwrap_or_default(),
                    error: f.next().unwrap_or_default(),
                }))
            }
            ADVERT => {
                // Address (8, little-endian), kind, RSSI (2, little-endian), data.
                let b = split(m, 11)?.1;
                Ok(Self::Advert(Advert {
                    address: u64_at(b, 0),
                    kind: b[8],
                    rssi: i16::from_le_bytes([b[9], b[10]]),
                    data: b[11..].to_vec(),
                }))
            }
            other => Err(DecodeError::UnknownKind(other)),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::State { state, detail } => [&[STATE, *state as u8], detail.as_bytes()].concat(),
            Self::UpdateInfo(u) => {
                let flags = (if u.auto { UPDATE_FLAG_AUTO } else { 0 }) | (if u.checked { UPDATE_FLAG_CHECKED } else { 0 });
                let text = format!("{}\0{}\0{}\0{}", u.installed, u.available, u.notes_url, u.error);
                [&[UPDATE_INFO, u.status as u8, flags], text.as_bytes()].concat()
            }
            Self::Advert(a) => encode_advert(a.address, a.kind, a.rssi, &a.data),
        }
    }
}

/// [`FromService::Advert`] without copying the data first.
pub fn encode_advert(address: u64, kind: u8, rssi: i16, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(12 + data.len());
    m.push(ADVERT);
    m.extend_from_slice(&address.to_le_bytes());
    m.push(kind);
    m.extend_from_slice(&rssi.to_le_bytes());
    m.extend_from_slice(data);
    m
}

/// App to service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToService {
    /// Retry the adapter takeover after the Guard handed it back.
    Retry,
    SetAutoUpdate(bool),
    CheckUpdate,
    UpdateNow,
    /// The app started: a downloaded update installs now.
    AppStarted,
    /// HD voice for a pair, kept across restarts.
    SetHdVoice { address: u64, on: bool },
}

impl ToService {
    pub fn decode(m: &[u8]) -> Result<Self, DecodeError> {
        let (kind, _) = split(m, 0)?;
        Ok(match kind {
            RETRY => Self::Retry,
            SET_AUTO_UPDATE => Self::SetAutoUpdate(split(m, 1)?.1[0] != 0),
            CHECK_UPDATE => Self::CheckUpdate,
            UPDATE_NOW => Self::UpdateNow,
            APP_STARTED => Self::AppStarted,
            SET_HD_VOICE => {
                let b = split(m, 9)?.1;
                Self::SetHdVoice { address: u64_at(b, 0), on: b[8] != 0 }
            }
            other => return Err(DecodeError::UnknownKind(other)),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Self::Retry => vec![RETRY],
            Self::SetAutoUpdate(on) => vec![SET_AUTO_UPDATE, u8::from(on)],
            Self::CheckUpdate => vec![CHECK_UPDATE],
            Self::UpdateNow => vec![UPDATE_NOW],
            Self::AppStarted => vec![APP_STARTED],
            Self::SetHdVoice { address, on } => {
                let mut m = vec![SET_HD_VOICE];
                m.extend_from_slice(&address.to_le_bytes());
                m.push(u8::from(on));
                m
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_with_detail() {
        let m = FromService::State { state: ServiceState::Unsupported, detail: "usbip-missing".into() };
        assert_eq!(m.encode(), b"\x20\x03usbip-missing");
        assert_eq!(FromService::decode(&m.encode()), Ok(m));
        assert_eq!(FromService::decode(&[0x20, 5]), Err(DecodeError::BadValue { kind: 0x20 }));
    }

    #[test]
    fn update_info_as_pipes_cs_writes_it() {
        // Pipes.cs, no update known: [0x22, 0, auto, "installed\0\0\0"].
        let idle = FromService::decode(b"\x22\x00\x01v0.4.4\0\0\0").unwrap();
        assert_eq!(idle, FromService::UpdateInfo(UpdateInfo {
            status: UpdateStatus::Idle,
            auto: true,
            checked: false,
            installed: "v0.4.4".into(),
            available: String::new(),
            notes_url: String::new(),
            error: String::new(),
        }));
        let ready = UpdateInfo {
            status: UpdateStatus::Ready,
            auto: false,
            checked: true,
            installed: "0.4.4".into(),
            available: "0.5.0".into(),
            notes_url: "https://example.org/notes".into(),
            error: String::new(),
        };
        let bytes = FromService::UpdateInfo(ready.clone()).encode();
        assert_eq!(&bytes[..3], &[0x22, 3, 2]);
        assert_eq!(FromService::decode(&bytes), Ok(FromService::UpdateInfo(ready)));
    }

    #[test]
    fn update_info_with_fewer_fields_fills_empty_strings() {
        let FromService::UpdateInfo(u) = FromService::decode(b"\x22\x01\x03").unwrap() else { panic!() };
        assert_eq!((u.status, u.auto, u.checked, u.installed.as_str(), u.error.as_str()), (UpdateStatus::Checking, true, true, "", ""));
    }

    #[test]
    fn advert_round_trip() {
        let a = Advert { address: 0x40DA_5C66_8CB3, kind: 1, rssi: -61, data: vec![0x07, 0x19, 0x01, 0x14, 0x20] };
        let bytes = FromService::Advert(a.clone()).encode();
        assert_eq!(&bytes[..12], &[0x28, 0xB3, 0x8C, 0x66, 0x5C, 0xDA, 0x40, 0, 0, 1, 0xC3, 0xFF]);
        assert_eq!(FromService::decode(&bytes), Ok(FromService::Advert(a)));
        assert_eq!(FromService::decode(&bytes[..11]), Err(DecodeError::TooShort { kind: 0x28, len: 11 }));
    }

    #[test]
    fn requests_round_trip() {
        for m in [
            ToService::Retry,
            ToService::SetAutoUpdate(true),
            ToService::SetAutoUpdate(false),
            ToService::CheckUpdate,
            ToService::UpdateNow,
            ToService::AppStarted,
            ToService::SetHdVoice { address: 0x40DA_5C66_8CB3, on: true },
        ] {
            assert_eq!(ToService::decode(&m.encode()), Ok(m));
        }
        assert_eq!(ToService::SetHdVoice { address: 1, on: false }.encode(), [0x27, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    }
}
