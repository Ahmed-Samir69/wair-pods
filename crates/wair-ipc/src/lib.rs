//! The pipe contract between the service (LocalSystem) and the per-user app, byte for byte as the
//! C# side speaks it (`src/WPods.Service/Protocol.cs`), so either side can be the Rust one.
//!
//! Every pipe is local and in message mode: one `encode` is one pipe message, and `decode` takes one
//! whole message. Integers are little-endian. The first byte says what the message is, except on the
//! AAP pipe where the app's AAP packets go as they are.
//!
//! Decoders accept what the C# readers accept: a message at least as long as its fixed part, with
//! any extra bytes ignored.
//!
//! - [`aap`]: `\\.\pipe\WPods.Aap`, one AAP channel (L2CAP PSM 0x1001) to one pair per connection.
//! - [`mic`]: `\\.\pipe\WPods.Mic`, the virtual microphone.
//! - [`status`]: `\\.\pipe\WPods.Service`, the service's state and updates.

#![forbid(unsafe_code)]

pub mod aap;
pub mod mic;
pub mod status;

/// Pipe names, without the `\\.\pipe\` prefix.
pub const AAP_PIPE: &str = "WPods.Aap";
pub const MIC_PIPE: &str = "WPods.Mic";
pub const STATUS_PIPE: &str = "WPods.Service";

/// The Windows service that owns the pipes (the client checks the pipe's server process is it).
pub const SERVICE_NAME: &str = "WPodsService";

/// Win32 errors the service reports.
pub mod error {
    pub const SUCCESS: u32 = 0;
    /// No answer in time.
    pub const TIMEOUT: u32 = 121;
    /// The channel is already open by another client.
    pub const BUSY: u32 = 170;
    /// No ACL link to the pair (or the link was lost).
    pub const NOT_CONNECTED: u32 = 1167;
    /// The AirPods refused the channel.
    pub const REFUSED: u32 = 1225;
}

/// Why a message could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    /// The first byte names no message of this pipe and direction.
    UnknownKind(u8),
    /// Shorter than the message's fixed part.
    TooShort { kind: u8, len: usize },
    /// A field holds a value outside its range.
    BadValue { kind: u8 },
    /// Longer than the pipe allows.
    TooLong { kind: u8, len: usize },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty message"),
            Self::UnknownKind(k) => write!(f, "unknown message kind 0x{k:02X}"),
            Self::TooShort { kind, len } => write!(f, "message 0x{kind:02X} too short ({len} bytes)"),
            Self::BadValue { kind } => write!(f, "message 0x{kind:02X} holds an invalid value"),
            Self::TooLong { kind, len } => write!(f, "message 0x{kind:02X} too long ({len} bytes)"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Splits a message into its kind byte and the rest, checking the rest holds at least `min` bytes.
pub(crate) fn split(m: &[u8], min: usize) -> Result<(u8, &[u8]), DecodeError> {
    let (&kind, rest) = m.split_first().ok_or(DecodeError::Empty)?;
    if rest.len() < min {
        return Err(DecodeError::TooShort { kind, len: m.len() });
    }
    Ok((kind, rest))
}

pub(crate) fn u16_at(b: &[u8], i: usize) -> u16 { u16::from_le_bytes([b[i], b[i + 1]]) }
pub(crate) fn u32_at(b: &[u8], i: usize) -> u32 { u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) }
pub(crate) fn u64_at(b: &[u8], i: usize) -> u64 { u64::from_le_bytes(b[i..i + 8].try_into().unwrap()) }
pub(crate) fn i64_at(b: &[u8], i: usize) -> i64 { i64::from_le_bytes(b[i..i + 8].try_into().unwrap()) }

/// Formats a Bluetooth address as the settings and logs write it: 12 uppercase hex digits.
pub fn format_address(address: u64) -> String { format!("{address:012X}") }
