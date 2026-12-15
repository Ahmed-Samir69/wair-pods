//! Windows' audio endpoints as the mixer uses them (`mixer.cpp`): listing them, a pair's A2DP or
//! Hands-Free endpoint, WPods' virtual mic, and opening shared-mode streams.

use std::ptr;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_LOCATE_DEVNODE_PHANTOM, CM_Locate_DevNodeW, CR_BUFFER_SMALL, CR_SUCCESS, MAX_DEVICE_ID_LEN,
};
use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_ContainerId, PKEY_Device_FriendlyName};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_HardwareIds, DEVPKEY_Device_Parent, DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST, DEVPROPTYPE,
};
use windows::Win32::Foundation::{CloseHandle, DEVPROPKEY, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATEMASK_ALL, EDataFlow, IAudioClient, IAudioClient3, IConnector, IDeviceTopology,
    IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eAll, eRender,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::System::Variant::{VT_CLSID, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, Result};

use super::format::{EXTENSIBLE_EXTRA, Format, RawFormat, SubFormat, TAG_EXTENSIBLE};
use super::{MixerDevice, MixerFlow, MixerState};

/// The WPods virtual mic's USB hardware ID.
const OWN_MIC_HARDWARE_ID: &str = "USB\\VID_1209&PID_0001";
/// Its KS filter path, lowercase.
const OWN_MIC_FILTER: &str = "\\\\?\\usb#vid_1209&pid_0001";
/// `DEVPKEY_Device_LastKnownParent` (a string), missing from the SDK's devpkey.h.
const LAST_KNOWN_PARENT: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29), pid: 10 };

/// An auto-reset Win32 event, closed when dropped.
pub(crate) struct Event(HANDLE);

// SAFETY: an event handle may be used and closed from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: a plain unnamed auto-reset event.
        unsafe { CreateEventW(None, false, false, PCWSTR::null()).map(Self) }
    }

    pub fn handle(&self) -> HANDLE { self.0 }

    pub fn set(&self) {
        // SAFETY: the handle lives as long as self.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: owned since `new`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(crate) fn enumerator() -> Result<IMMDeviceEnumerator> {
    super::ensure_mta()?;
    // SAFETY: a plain activation.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// A COM-allocated string, freed after reading.
pub(crate) fn take_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated string the callee allocated with CoTaskMemAlloc.
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// An endpoint's ID.
pub(crate) fn endpoint_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: COM call on a live device.
    unsafe { device.GetId().map(take_string) }
}

/// A fresh client per attempt: one whose Initialize failed may not take another.
pub(crate) fn activate(device: &IMMDevice) -> Result<IAudioClient> {
    // SAFETY: COM call on a live device.
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

/// An endpoint mix format: its `WAVEFORMATEX` and extension bytes.
#[derive(Clone)]
pub(crate) struct WaveFormat(Vec<u8>);

impl WaveFormat {
    pub fn of(client: &IAudioClient) -> Result<Self> {
        // SAFETY: GetMixFormat returns a CoTaskMemAlloc'd WAVEFORMATEX(+cbSize bytes); copied, then freed.
        unsafe {
            let p = client.GetMixFormat()?;
            let header = ptr::read_unaligned(p);
            let size = size_of::<WAVEFORMATEX>() + usize::from(header.cbSize);
            let bytes = std::slice::from_raw_parts(p.cast::<u8>(), size).to_vec();
            CoTaskMemFree(Some(p as _));
            Ok(Self(bytes))
        }
    }

    /// Float32 at `rate` in `channels` (and `mask`), as WAVEFORMATEXTENSIBLE.
    pub fn float(channels: u16, rate: u32, mask: u32) -> Self {
        let mut w = WAVEFORMATEXTENSIBLE::default();
        w.Format.wFormatTag = TAG_EXTENSIBLE;
        w.Format.nChannels = channels;
        w.Format.nSamplesPerSec = rate;
        w.Format.wBitsPerSample = 32;
        w.Format.nBlockAlign = channels * 4;
        w.Format.nAvgBytesPerSec = rate * u32::from(channels) * 4;
        w.Format.cbSize = EXTENSIBLE_EXTRA;
        w.Samples.wValidBitsPerSample = 32;
        w.dwChannelMask = mask;
        w.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        // SAFETY: a plain-old-data struct viewed as its bytes.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const w).cast::<u8>(), size_of::<WAVEFORMATEXTENSIBLE>()) };
        Self(bytes.to_vec())
    }

    pub fn as_ptr(&self) -> *const WAVEFORMATEX { self.0.as_ptr().cast() }

    pub fn header(&self) -> WAVEFORMATEX {
        // SAFETY: the buffer holds at least a WAVEFORMATEX; read unaligned.
        unsafe { ptr::read_unaligned(self.as_ptr()) }
    }

    pub fn raw(&self) -> RawFormat {
        let h = self.header();
        let extensible = (self.0.len() >= size_of::<WAVEFORMATEXTENSIBLE>()).then(|| {
            // SAFETY: the buffer is long enough; read unaligned.
            let x = unsafe { ptr::read_unaligned(self.0.as_ptr().cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = { x.SubFormat };
            let sub = if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                SubFormat::Float
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                SubFormat::Pcm
            } else {
                SubFormat::Other
            };
            (sub, { x.dwChannelMask })
        });
        RawFormat {
            tag: h.wFormatTag,
            channels: h.nChannels,
            rate: h.nSamplesPerSec,
            bits: h.wBitsPerSample,
            block_align: h.nBlockAlign,
            extra: h.cbSize,
            extensible,
        }
    }

    pub fn parse(&self) -> Option<Format> { Format::parse(&self.raw()) }
}

/// IAudioClient3 shared stream at the engine's minimum period for this format; returns that
/// period in frames, or 0 when IAudioClient3 is missing or refuses (e.g. another stream holds the
/// engine at a different period).
pub(crate) fn init_low_latency(client: &IAudioClient, flags: u32, format: &WaveFormat) -> u32 {
    let Ok(client3) = client.cast::<IAudioClient3>() else { return 0 };
    let (mut default, mut fundamental, mut min, mut max) = (0, 0, 0, 0);
    // SAFETY: COM calls on a live client with a valid format.
    unsafe {
        if client3.GetSharedModeEnginePeriod(format.as_ptr(), &mut default, &mut fundamental, &mut min, &mut max).is_err()
            || client3.InitializeSharedAudioStream(flags, min, format.as_ptr(), None).is_err()
        {
            return 0;
        }
    }
    min
}

/// Legacy shared stream with the smallest buffer the engine allows; returns the engine period in
/// this format's frames.
pub(crate) fn init_legacy(client: &IAudioClient, flags: u32, format: &WaveFormat) -> Result<u32> {
    let mut device_period = 0i64;
    // SAFETY: COM calls on a live client with a valid format.
    unsafe {
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, format.as_ptr(), None)?;
        client.GetDevicePeriod(Some(&mut device_period), None)?;
    }
    let rate = i64::from(format.header().nSamplesPerSec);
    Ok(((device_period * rate + 5_000_000) / 10_000_000) as u32)
}

fn container_of(properties: &IPropertyStore) -> Option<GUID> {
    // SAFETY: the PROPVARIANT is read by its tag and cleared after.
    unsafe {
        let mut value = properties.GetValue(&PKEY_Device_ContainerId).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let id = (inner.vt == VT_CLSID && !inner.Anonymous.puuid.is_null()).then(|| *inner.Anonymous.puuid);
        let _ = PropVariantClear(&mut value);
        id
    }
}

fn friendly_name(properties: &IPropertyStore) -> String {
    // SAFETY: the PROPVARIANT is read by its tag and cleared after.
    unsafe {
        let Ok(mut value): Result<PROPVARIANT> = properties.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let inner = &value.Anonymous.Anonymous;
        let name = if inner.vt == VT_LPWSTR { inner.Anonymous.pwszVal.to_string().unwrap_or_default() } else { String::new() };
        let _ = PropVariantClear(&mut value);
        name
    }
}

/// The endpoint's KS filter (its device interface path, lowercase), or empty when it has none
/// (not present).
fn filter_of(endpoint: &IMMDevice) -> String {
    // SAFETY: COM calls on live objects.
    unsafe {
        let Ok(topology) = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else { return String::new() };
        let Ok(connector): Result<IConnector> = topology.GetConnector(0) else { return String::new() };
        connector.GetDeviceIdConnectedTo().map(take_string).unwrap_or_default().to_lowercase()
    }
}

/// The pair's ACTIVE endpoint of this flow whose KS filter is Hands-Free (BTHHFENUM) or A2DP
/// (BTHENUM); `container`: the pair's container ID, `None` when the pair has none.
pub(crate) fn find_pair_endpoint(
    enumerator: &IMMDeviceEnumerator,
    container: Option<GUID>,
    flow: EDataFlow,
    hands_free: bool,
) -> Result<Option<IMMDevice>> {
    let Some(container) = container else { return Ok(None) };
    // SAFETY: COM calls on live objects.
    unsafe {
        let endpoints = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        for i in 0..endpoints.GetCount()? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            let Ok(properties) = endpoint.OpenPropertyStore(STGM_READ) else { continue };
            if container_of(&properties) != Some(container) {
                continue;
            }
            // "bthenum" is no substring of "bthhfenum".
            let kind = if hands_free { "\\\\?\\bthhfenum" } else { "\\\\?\\bthenum" };
            if filter_of(&endpoint).contains(kind) {
                return Ok(Some(endpoint));
            }
        }
    }
    Ok(None)
}

fn string_property(node: u32, key: &DEVPROPKEY) -> Option<Vec<u16>> {
    let mut buffer = [0u16; MAX_DEVICE_ID_LEN as usize];
    let mut kind = DEVPROPTYPE::default();
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: the buffer is `size` bytes.
    let r = unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, Some(buffer.as_mut_ptr().cast()), &mut size, 0) };
    (r == CR_SUCCESS && kind == DEVPROP_TYPE_STRING).then(|| {
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        buffer[..end].iter().copied().chain([0]).collect()
    })
}

fn has_hardware_id(node: u32, hardware_id: &str) -> bool {
    let mut kind = DEVPROPTYPE::default();
    let mut size = 0u32;
    // SAFETY: a size query, then a read into a buffer of that size plus a zero tail.
    unsafe {
        if CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_HardwareIds, &mut kind, None, &mut size, 0) != CR_BUFFER_SMALL {
            return false;
        }
        // Zero tail: always double-terminated.
        let mut ids = vec![0u16; size as usize / 2 + 2];
        if CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_HardwareIds, &mut kind, Some(ids.as_mut_ptr().cast()), &mut size, 0) != CR_SUCCESS
            || kind != DEVPROP_TYPE_STRING_LIST
        {
            return false;
        }
        ids.split(|&c| c == 0)
            .take_while(|id| !id.is_empty())
            .any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(hardware_id))
    }
}

fn locate(id: &[u16]) -> Option<u32> {
    let mut node = 0u32;
    // SAFETY: `id` is NUL-terminated.
    let r = unsafe { CM_Locate_DevNodeW(&mut node, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_PHANTOM) };
    (r == CR_SUCCESS).then_some(node)
}

/// The endpoint is the WPods virtual mic's: its KS filter is on the mic's USB device, known as
/// soon as Windows lists a new endpoint; else (not present) its devnode (`SWD\MMDEVAPI\<endpoint
/// ID>`) has the mic's devnode among its ancestors, a non-present devnode having only a
/// LastKnownParent.
pub(crate) fn is_own_mic(endpoint: &IMMDevice, endpoint_id: &str) -> bool {
    let filter = filter_of(endpoint);
    if !filter.is_empty() {
        return filter.contains(OWN_MIC_FILTER);
    }
    let instance: Vec<u16> = format!("SWD\\MMDEVAPI\\{endpoint_id}").encode_utf16().chain([0]).collect();
    let Some(mut node) = locate(&instance) else { return false };
    loop {
        if has_hardware_id(node, OWN_MIC_HARDWARE_ID) {
            return true;
        }
        let Some(parent) = string_property(node, &DEVPKEY_Device_Parent).or_else(|| string_property(node, &LAST_KNOWN_PARENT)) else {
            return false;
        };
        let Some(next) = locate(&parent) else { return false };
        node = next;
    }
}

fn state_of(raw: u32) -> MixerState {
    match raw {
        1 => MixerState::Active,
        2 => MixerState::Disabled,
        8 => MixerState::Unplugged,
        _ => MixerState::NotPresent,
    }
}

/// Every audio endpoint in any state, except the render endpoints of the pairs in `pairs` (a
/// pair's own output would play back into itself); `pairs`: container ID and address.
pub(crate) fn enum_devices(pairs: &[(GUID, u64)]) -> Result<Vec<MixerDevice>> {
    let enumerator = enumerator()?;
    let mut found = Vec::new();
    // SAFETY: COM calls on live objects.
    unsafe {
        let endpoints = enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATEMASK_ALL))?;
        for i in 0..endpoints.GetCount()? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            let Ok(id) = endpoint_id(&endpoint) else { continue };
            let Ok(direction) = endpoint.cast::<IMMEndpoint>() else { continue };
            let (Ok(flow), Ok(state), Ok(properties)) = (direction.GetDataFlow(), endpoint.GetState(), endpoint.OpenPropertyStore(STGM_READ))
            else {
                continue;
            };
            let pair = container_of(&properties).and_then(|c| pairs.iter().find(|(p, _)| *p == c)).map_or(0, |(_, a)| *a);
            if pair != 0 && flow == eRender {
                continue;
            }
            let name = friendly_name(&properties);
            let own_mic = is_own_mic(&endpoint, &id);
            let flow = if flow == eRender { MixerFlow::Output } else { MixerFlow::Input };
            found.push(MixerDevice { id, name, flow, state: state_of(state.0), pair, own_mic });
        }
    }
    Ok(found)
}

/// An endpoint by ID.
pub(crate) fn device(enumerator: &IMMDeviceEnumerator, id: &str) -> Result<IMMDevice> {
    // SAFETY: COM call on a live enumerator.
    unsafe { enumerator.GetDevice(&HSTRING::from(id)) }
}

/// The endpoint is ACTIVE.
pub(crate) fn is_active(enumerator: &IMMDeviceEnumerator, id: &str) -> bool {
    // SAFETY: COM call on a live device.
    device(enumerator, id).and_then(|d| unsafe { d.GetState() }).is_ok_and(|s| s == DEVICE_STATE_ACTIVE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: lists every endpoint like the Mixer page (no pairs given). Reads only.
    #[test]
    #[ignore = "live: reads Windows' audio endpoints"]
    fn live_lists_endpoints() {
        let devices = enum_devices(&[]).expect("endpoints");
        println!("{} endpoint(s)", devices.len());
        for d in &devices {
            println!("  {:?} {:?} own_mic={} {} [{}]", d.flow, d.state, d.own_mic, d.name, d.id);
        }
        assert!(!devices.is_empty());
    }

    /// Live: the default render endpoint's mix format parses (the engine requires float output).
    #[test]
    #[ignore = "live: reads the default output's mix format"]
    fn live_default_output_format_parses() {
        use windows::Win32::Media::Audio::eConsole;
        let e = enumerator().unwrap();
        // SAFETY: COM call on a live enumerator.
        let device = unsafe { e.GetDefaultAudioEndpoint(eRender, eConsole) }.expect("default output");
        let format = WaveFormat::of(&activate(&device).unwrap()).unwrap();
        let parsed = format.parse();
        println!("mix format {:?} -> {parsed:?}", format.raw());
        assert!(parsed.is_some_and(|f| f.float));
    }
}
