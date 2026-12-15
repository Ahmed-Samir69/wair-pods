//! What Windows keeps in the registry for a paired device (`BluetoothRegistry.cs`): its cached SDP
//! records and per-radio service state. Also the thin `HKEY_LOCAL_MACHINE` key wrapper the service
//! reads and writes its own state with (what `Microsoft.Win32.Registry` gave the C# service).

// Called by the engine, radio link and mic device, which are ported after this module.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_BINARY, REG_DWORD, REG_EXPAND_SZ,
    REG_MULTI_SZ, REG_NONE, REG_OPTION_NON_VOLATILE, REG_QWORD, REG_SAM_FLAGS, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};

/// A string as a NUL-terminated UTF-16 buffer, for wide Win32 calls.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A UTF-16 buffer up to its first NUL (or its end).
pub(crate) fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// One registry value, typed as .NET's `RegistryKey.GetValue` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    /// `REG_SZ` or `REG_EXPAND_SZ` (not expanded), up to its first NUL.
    String(String),
    /// `REG_MULTI_SZ`.
    MultiString(Vec<String>),
    /// `REG_DWORD`.
    DWord(u32),
    /// `REG_QWORD`.
    QWord(u64),
    /// `REG_BINARY`, `REG_NONE` and any other type.
    Binary(Vec<u8>),
}

/// An open registry key below `HKEY_LOCAL_MACHINE`; closed on drop.
pub(crate) struct Key(HKEY);

// SAFETY: a registry key handle may be used and closed from any thread.
unsafe impl Send for Key {}
// SAFETY: the registry calls made through `&Key` are thread-safe on the same handle.
unsafe impl Sync for Key {}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by RegOpenKeyExW/RegCreateKeyExW and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn status(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn open_in(parent: HKEY, path: &str, access: REG_SAM_FLAGS) -> io::Result<Option<Key>> {
    let name = wide(path);
    let mut key: HKEY = ptr::null_mut();
    // SAFETY: `name` is NUL-terminated and outlives the call; `key` receives the opened handle.
    let code = unsafe { RegOpenKeyExW(parent, name.as_ptr(), 0, access, &mut key) };
    match code {
        ERROR_SUCCESS => Ok(Some(Key(key))),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        _ => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

impl Key {
    /// Opens `HKLM\path` for reading; `None` when it does not exist.
    pub(crate) fn open(path: &str) -> io::Result<Option<Key>> {
        open_in(HKEY_LOCAL_MACHINE, path, KEY_READ)
    }

    /// Opens `HKLM\path` for reading and writing; `None` when it does not exist.
    pub(crate) fn open_writable(path: &str) -> io::Result<Option<Key>> {
        open_in(HKEY_LOCAL_MACHINE, path, KEY_READ | KEY_WRITE)
    }

    /// Opens `HKLM\path` for reading and writing, creating it (and its parents) when missing.
    pub(crate) fn create(path: &str) -> io::Result<Key> {
        let name = wide(path);
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: `name` is NUL-terminated; the optional class, security and disposition are null.
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                name.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        };
        status(code)?;
        Ok(Key(key))
    }

    /// Opens a subkey for reading; `None` when it does not exist.
    pub(crate) fn open_sub(&self, name: &str) -> io::Result<Option<Key>> {
        open_in(self.0, name, KEY_READ)
    }

    /// Opens a subkey for reading and writing; `None` when it does not exist.
    pub(crate) fn open_sub_writable(&self, name: &str) -> io::Result<Option<Key>> {
        open_in(self.0, name, KEY_READ | KEY_WRITE)
    }

    /// The names of the key's subkeys.
    pub(crate) fn subkey_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut buffer = [0u16; 256];
        for index in 0.. {
            let mut length = buffer.len() as u32;
            // SAFETY: `buffer` holds `length` characters; class and time outputs are null.
            let code = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    buffer.as_mut_ptr(),
                    &mut length,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if code == ERROR_NO_MORE_ITEMS {
                break;
            }
            status(code)?;
            names.push(String::from_utf16_lossy(&buffer[..length as usize]));
        }
        Ok(names)
    }

    /// The names of the key's values.
    pub(crate) fn value_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut buffer = vec![0u16; 16384];
        for index in 0.. {
            let mut length = buffer.len() as u32;
            // SAFETY: `buffer` holds `length` characters; type and data outputs are null.
            let code = unsafe {
                RegEnumValueW(
                    self.0,
                    index,
                    buffer.as_mut_ptr(),
                    &mut length,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if code == ERROR_NO_MORE_ITEMS {
                break;
            }
            status(code)?;
            names.push(String::from_utf16_lossy(&buffer[..length as usize]));
        }
        Ok(names)
    }

    /// A value; `None` when it does not exist.
    pub(crate) fn value(&self, name: &str) -> io::Result<Option<Value>> {
        let name = wide(name);
        let mut data: Vec<u8> = vec![0; 256];
        loop {
            let mut kind = 0u32;
            let mut size = data.len() as u32;
            // SAFETY: `name` is NUL-terminated; `data` holds `size` bytes.
            let code = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut size,
                )
            };
            match code {
                ERROR_SUCCESS => {
                    data.truncate(size as usize);
                    return Ok(Some(decode(kind, data)));
                }
                ERROR_MORE_DATA => data.resize(size as usize + 2, 0),
                ERROR_FILE_NOT_FOUND => return Ok(None),
                _ => return Err(io::Error::from_raw_os_error(code as i32)),
            }
        }
    }

    /// A `REG_SZ` value (`GetValue(name) as string`); `None` when missing, unreadable or of another type.
    pub(crate) fn string(&self, name: &str) -> Option<String> {
        match self.value(name) {
            Ok(Some(Value::String(s))) => Some(s),
            _ => None,
        }
    }

    /// A `REG_DWORD` value (`GetValue(name) is int`); `None` when missing, unreadable or of another type.
    pub(crate) fn dword(&self, name: &str) -> Option<u32> {
        match self.value(name) {
            Ok(Some(Value::DWord(v))) => Some(v),
            _ => None,
        }
    }

    /// A `REG_QWORD` value (`GetValue(name) is long`); `None` when missing, unreadable or of another type.
    pub(crate) fn qword(&self, name: &str) -> Option<u64> {
        match self.value(name) {
            Ok(Some(Value::QWord(v))) => Some(v),
            _ => None,
        }
    }

    /// A `REG_MULTI_SZ` value (`GetValue(name) as string[]`); `None` when missing, unreadable or of another type.
    pub(crate) fn multi_string(&self, name: &str) -> Option<Vec<String>> {
        match self.value(name) {
            Ok(Some(Value::MultiString(v))) => Some(v),
            _ => None,
        }
    }

    fn set_raw(&self, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated; `data` is valid for its length.
        let code = unsafe {
            RegSetValueExW(
                self.0,
                name.as_ptr(),
                0,
                kind,
                data.as_ptr(),
                data.len() as u32,
            )
        };
        status(code)
    }

    /// Writes a `REG_SZ` value.
    pub(crate) fn set_string(&self, name: &str, value: &str) -> io::Result<()> {
        self.set_raw(name, REG_SZ, &utf16_bytes(&wide(value)))
    }

    /// Writes a `REG_MULTI_SZ` value.
    pub(crate) fn set_multi_string(&self, name: &str, values: &[String]) -> io::Result<()> {
        self.set_raw(name, REG_MULTI_SZ, &utf16_bytes(&multi_string_data(values)))
    }

    /// Writes a `REG_DWORD` value.
    pub(crate) fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
        self.set_raw(name, REG_DWORD, &value.to_le_bytes())
    }

    /// Writes a `REG_QWORD` value.
    pub(crate) fn set_qword(&self, name: &str, value: u64) -> io::Result<()> {
        self.set_raw(name, REG_QWORD, &value.to_le_bytes())
    }

    /// Deletes a value; a missing one is not an error.
    pub(crate) fn delete_value(&self, name: &str) -> io::Result<()> {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated.
        let code = unsafe { RegDeleteValueW(self.0, name.as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status(code)
    }
}

fn utf16_bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

/// `REG_MULTI_SZ` data: each string NUL-terminated, then one more NUL.
fn multi_string_data(values: &[String]) -> Vec<u16> {
    let mut units = Vec::new();
    for v in values {
        units.extend(v.encode_utf16());
        units.push(0);
    }
    units.push(0);
    units
}

fn decode(kind: u32, data: Vec<u8>) -> Value {
    let units = || -> Vec<u16> {
        data.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    };
    match kind {
        REG_SZ | REG_EXPAND_SZ => Value::String(from_wide(&units())),
        REG_MULTI_SZ => Value::MultiString(
            units()
                .split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .collect(),
        ),
        REG_DWORD if data.len() >= 4 => {
            Value::DWord(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
        }
        REG_QWORD if data.len() >= 8 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(&data[..8]);
            Value::QWord(u64::from_le_bytes(b))
        }
        REG_BINARY | REG_NONE => Value::Binary(data),
        _ => Value::Binary(data),
    }
}

const DEVICES: &str = r"SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices";
const HANDS_FREE_SERVICE: &str = "{0000111e-0000-1000-8000-00805f9b34fb}";
const HANDS_FREE_UUID: u16 = 0x111E;
const L2CAP_UUID: u16 = 0x0100;
const RFCOMM_UUID: u16 = 0x0003;
const AAP_PSM: i32 = 0x1001;

/// Whether Windows has the device's Hands-Free service enabled on `radio`, however it was set
/// (wair-pods or Windows' own settings); `None` when unknown.
pub(crate) fn hands_free_enabled(radio: u64, device: u64) -> Option<bool> {
    let read = || -> io::Result<Option<bool>> {
        let path = format!(r"{DEVICES}\{device:012x}\ServicesFor{radio:012x}\{HANDS_FREE_SERVICE}");
        let Some(service) = Key::open(&path)? else {
            return Ok(None);
        };
        let mut enabled = None;
        for name in service.subkey_names()? {
            let Some(instance) = service.open_sub(&name)? else {
                continue;
            };
            if let Some(Value::DWord(value)) = instance.value("Enabled")? {
                if value != 0 {
                    return Ok(Some(true));
                }
                enabled = Some(false);
            }
        }
        Ok(enabled)
    };
    read().unwrap_or_else(|e| {
        log::warn!(target: "hfp", "{device:012X}: Hands-Free state not readable: {e}");
        None
    })
}

/// From Windows' cached SDP records of the device: whether it offers AAP (L2CAP PSM 0x1001) and the
/// RFCOMM channel of its Hands-Free service (0 = none).
pub(crate) fn read_services(device: u64) -> (bool, u8) {
    let mut aap = false;
    let mut channel = 0u8;
    let mut read = || -> io::Result<()> {
        let Some(cached) = Key::open(&format!(r"{DEVICES}\{device:012x}\CachedServices"))? else {
            return Ok(());
        };
        for name in cached.value_names()? {
            if let Some(Value::Binary(record)) = cached.value(&name)? {
                read_record(&record, &mut aap, &mut channel);
            }
        }
        Ok(())
    };
    if let Err(e) = read() {
        log::warn!(target: "hfp", "{device:012X}: cached services not readable: {e}");
    }
    (aap, channel)
}

/// One SDP record: a sequence of attribute id (uint16) and value pairs. 0x0001 = service class ids,
/// 0x0004 = protocol descriptors (sequences of a protocol UUID and its parameter: L2CAP PSM, RFCOMM
/// channel).
fn read_record(mut record: &[u8], aap: &mut bool, channel: &mut u8) {
    let Some((6, mut attributes)) = try_element(&mut record) else {
        return;
    };
    let mut hands_free = false;
    let mut rfcomm = 0i32;
    while !attributes.is_empty() {
        let Some((id_type, id)) = try_element(&mut attributes) else {
            return;
        };
        let Some((value_type, mut value)) = try_element(&mut attributes) else {
            return;
        };
        if id_type != 1 || id.len() != 2 || value_type != 6 {
            continue;
        }
        let attribute = u16::from_be_bytes([id[0], id[1]]);
        if attribute == 0x0001 {
            while let Some((uuid_type, uuid)) = try_element(&mut value) {
                hands_free |= uuid_type == 3
                    && uuid.len() == 2
                    && u16::from_be_bytes([uuid[0], uuid[1]]) == HANDS_FREE_UUID;
            }
        } else if attribute == 0x0004 {
            while let Some((layer_type, mut layer)) = try_element(&mut value) {
                if layer_type != 6 {
                    continue;
                }
                let Some((3, uuid)) = try_element(&mut layer) else {
                    continue;
                };
                if uuid.len() != 2 {
                    continue;
                }
                let protocol = u16::from_be_bytes([uuid[0], uuid[1]]);
                let parameter = match try_element(&mut layer) {
                    Some((1, p)) => match p.len() {
                        1 => i32::from(p[0]),
                        2 => i32::from(u16::from_be_bytes([p[0], p[1]])),
                        _ => -1,
                    },
                    _ => -1,
                };
                *aap |= protocol == L2CAP_UUID && parameter == AAP_PSM;
                if protocol == RFCOMM_UUID && (1..=30).contains(&parameter) {
                    rfcomm = parameter;
                }
            }
        }
    }
    if hands_free && rfcomm != 0 {
        *channel = rfcomm as u8;
    }
}

/// One SDP data element: header byte (type << 3 | size index), then the size (index 5..7: 1, 2 or
/// 4 bytes, big-endian) and the content. Advances `data` past it.
fn try_element<'a>(data: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let d = *data;
    let header = *d.first()?;
    let kind = header >> 3;
    let index = header & 7;
    let mut at = 1usize;
    let size: u64 = if index < 5 {
        if kind == 0 { 0 } else { 1 << index }
    } else {
        let width = 1usize << (index - 5);
        if d.len() < 1 + width {
            return None;
        }
        let size = match width {
            1 => u64::from(d[1]),
            2 => u64::from(u16::from_be_bytes([d[1], d[2]])),
            _ => u64::from(u32::from_be_bytes([d[1], d[2], d[3], d[4]])),
        };
        at += width;
        size
    };
    if size > (d.len() - at) as u64 {
        return None;
    }
    let size = size as usize;
    *data = &d[at + size..];
    Some((kind, &d[at..at + size]))
}

#[cfg(test)]
mod tests {
    use super::*;

    // SDP element builders: unsigned int (type 1), UUID-16 (type 3), sequence (type 6).
    fn uint16(v: u16) -> Vec<u8> {
        let mut b = vec![0x09];
        b.extend(v.to_be_bytes());
        b
    }
    fn uint8(v: u8) -> Vec<u8> {
        vec![0x08, v]
    }
    fn uuid16(v: u16) -> Vec<u8> {
        let mut b = vec![0x19];
        b.extend(v.to_be_bytes());
        b
    }
    fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = parts.concat();
        let mut b = vec![0x35, body.len() as u8];
        b.extend(body);
        b
    }

    fn services(records: &[Vec<u8>]) -> (bool, u8) {
        let (mut aap, mut channel) = (false, 0);
        for r in records {
            read_record(r, &mut aap, &mut channel);
        }
        (aap, channel)
    }

    fn hands_free_record(channel: u8) -> Vec<u8> {
        seq(&[
            uint16(0x0001),
            seq(&[uuid16(0x111E), uuid16(0x1203)]),
            uint16(0x0004),
            seq(&[
                seq(&[uuid16(L2CAP_UUID)]),
                seq(&[uuid16(RFCOMM_UUID), uint8(channel)]),
            ]),
        ])
    }

    fn aap_record() -> Vec<u8> {
        seq(&[
            uint16(0x0001),
            seq(&[uuid16(0x1234)]),
            uint16(0x0004),
            seq(&[seq(&[uuid16(L2CAP_UUID), uint16(0x1001)])]),
        ])
    }

    #[test]
    fn hands_free_channel_and_aap() {
        assert_eq!(services(&[hands_free_record(8)]), (false, 8));
        assert_eq!(services(&[aap_record()]), (true, 0));
        assert_eq!(services(&[aap_record(), hands_free_record(3)]), (true, 3));
    }

    #[test]
    fn rfcomm_without_hands_free_class_is_ignored() {
        let headset = seq(&[
            uint16(0x0001),
            seq(&[uuid16(0x1108)]),
            uint16(0x0004),
            seq(&[
                seq(&[uuid16(L2CAP_UUID)]),
                seq(&[uuid16(RFCOMM_UUID), uint8(2)]),
            ]),
        ]);
        assert_eq!(services(&[headset]), (false, 0));
    }

    #[test]
    fn channel_out_of_range_is_ignored() {
        assert_eq!(services(&[hands_free_record(31)]), (false, 0));
        assert_eq!(services(&[hands_free_record(0)]), (false, 0));
        assert_eq!(services(&[hands_free_record(30)]), (false, 30));
    }

    #[test]
    fn long_sizes_and_truncation() {
        // Sequence with a 2-byte size (index 6), holding the same attributes.
        let body = hands_free_record(5)[2..].to_vec();
        let mut long = vec![0x36];
        long.extend((body.len() as u16).to_be_bytes());
        long.extend(&body);
        assert_eq!(services(std::slice::from_ref(&long)), (false, 5));
        // A truncated record yields nothing.
        assert_eq!(services(&[long[..long.len() - 1].to_vec()]), (false, 0));
        // Not a sequence at the top.
        assert_eq!(services(&[uint16(1)]), (false, 0));
    }

    #[test]
    fn element_sizes() {
        let mut nil: &[u8] = &[0x00, 0xFF];
        assert_eq!(try_element(&mut nil), Some((0, &[][..])));
        assert_eq!(nil, &[0xFF]);
        let mut four: &[u8] = &[0x0A, 1, 2, 3, 4];
        assert_eq!(try_element(&mut four), Some((1, &[1, 2, 3, 4][..])));
        let mut text: &[u8] = &[0x25, 2, b'h', b'i'];
        assert_eq!(try_element(&mut text), Some((4, &b"hi"[..])));
        let mut wide4: &[u8] = &[0x37, 0, 0, 0, 1, 9];
        assert_eq!(try_element(&mut wide4), Some((6, &[9][..])));
        let mut short: &[u8] = &[0x36, 0];
        assert_eq!(try_element(&mut short), None);
        let mut empty: &[u8] = &[];
        assert_eq!(try_element(&mut empty), None);
    }

    #[test]
    fn value_decoding() {
        let sz: Vec<u8> = utf16_bytes(&wide("WinUSB"));
        assert_eq!(decode(REG_SZ, sz), Value::String("WinUSB".into()));
        let multi = utf16_bytes(&multi_string_data(&["a".into(), "bc".into()]));
        assert_eq!(
            decode(REG_MULTI_SZ, multi),
            Value::MultiString(vec!["a".into(), "bc".into()])
        );
        assert_eq!(decode(REG_DWORD, vec![1, 0, 0, 0]), Value::DWord(1));
        assert_eq!(decode(REG_BINARY, vec![1, 2]), Value::Binary(vec![1, 2]));
        assert_eq!(from_wide(&[0x41, 0, 0x42]), "A");
    }

    /// Reads Windows' cached services of every paired device (read-only). Addresses are masked.
    #[test]
    #[ignore = "reads this machine's registry"]
    fn live_read_paired_devices() {
        let Some(devices) = Key::open(DEVICES).unwrap() else {
            println!("no paired devices key");
            return;
        };
        let names = devices.subkey_names().unwrap();
        println!("{} paired devices", names.len());
        for (i, name) in names.iter().enumerate() {
            let Ok(device) = u64::from_str_radix(name, 16) else {
                continue;
            };
            let (aap, channel) = read_services(device);
            let radios: Vec<u64> = devices
                .open_sub(name)
                .ok()
                .flatten()
                .and_then(|k| k.subkey_names().ok())
                .unwrap_or_default()
                .iter()
                .filter_map(|n| n.strip_prefix("ServicesFor"))
                .filter_map(|r| u64::from_str_radix(r, 16).ok())
                .collect();
            let hands_free: Vec<Option<bool>> = radios
                .iter()
                .map(|&r| hands_free_enabled(r, device))
                .collect();
            println!(
                "device #{i} (xx:xx:xx:xx:xx:xx): aap {aap}, hands-free channel {channel}, hands-free enabled per radio {hands_free:?}"
            );
        }
    }
}
