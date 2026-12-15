//! A pair's Windows audio (the helper DLL's `wpn_audio_is_default_output`, `wpn_bt_connect_audio`,
//! `wpn_bt_disconnect_audio` and `wpn_bt_disconnect_handsfree`): whether it is the default output,
//! and the Bluetooth audio driver's one-shot connect and disconnect. A pair's audio endpoints
//! share the container ID of its `BTHENUM\DEV_<address>` devnode.

use std::io;
use std::ptr;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_ContainerId;
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AudioSessionStateActive, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    DEVICE_STATE_UNPLUGGED, IAudioClient, IAudioSessionManager2, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eAll,
    eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0_0, KSPROPERTY_BTAUDIO, KSPROPERTY_ONESHOT_DISCONNECT, KSPROPERTY_ONESHOT_RECONNECT,
    KSPROPERTY_TYPE_GET, KSPROPSETID_BtAudio,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Variant::VT_CLSID;
use windows::core::{GUID, HRESULT, PCWSTR};

use crate::{bluetooth, com, wide};

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    com::ensure_mta()?;
    // SAFETY: a plain activation.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn other(e: windows::core::Error) -> io::Error { io::Error::other(e) }

fn container_of(endpoint: &IMMDevice) -> Option<GUID> {
    // SAFETY: COM calls on a live endpoint; the PROPVARIANT is cleared after reading it.
    unsafe {
        let store = endpoint.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_Device_ContainerId).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let id = (inner.vt == VT_CLSID && !inner.Anonymous.puuid.is_null()).then(|| *inner.Anonymous.puuid);
        let _ = PropVariantClear(&mut value);
        id
    }
}

fn same(a: &GUID, b: &windows_sys::core::GUID) -> bool { a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4 }

/// The pair is Windows' default sound output.
pub fn is_default_output(address: u64) -> io::Result<bool> {
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM call on a live enumerator.
    let endpoint = match unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) } {
        Ok(e) => e,
        Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => return Ok(false),
        Err(e) => return Err(other(e)),
    };
    let Some(container) = container_of(&endpoint) else { return Ok(false) };
    Ok(bluetooth::container_id(address).is_some_and(|c| same(&container, &c)))
}

/// Some app records from one of the pair's active microphone endpoints (its Hands-Free mic): an
/// audio session on it is active. The app's own capture of the virtual mic is not on these.
pub fn hands_free_mic_in_use(address: u64) -> io::Result<bool> {
    let Some(container) = bluetooth::container_id(address) else { return Ok(false) };
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM calls on live objects.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).map_err(other)?;
        for i in 0..endpoints.GetCount().map_err(other)? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let Ok(manager) = endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                if sessions.GetSession(j).and_then(|s| s.GetState()).is_ok_and(|state| state == AudioSessionStateActive) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Asks Windows to connect the pair's audio (A2DP and Hands-Free): pages it.
pub fn connect(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_RECONNECT, false) }

/// Asks Windows to drop the pair's audio link.
pub fn disconnect(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_DISCONNECT, false) }

/// Drops only the pair's Hands-Free link (A2DP stays): turning Hands-Free off while it is in use
/// would leave the A2DP stream paused for good.
pub fn disconnect_hands_free(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_DISCONNECT, true) }

/// The KS filters (BTHENUM = A2DP, BTHHFENUM = Hands-Free) wired to the pair's audio endpoints;
/// only the Hands-Free ones when `hands_free_only`.
fn filters(devices: &IMMDeviceEnumerator, address: u64, hands_free_only: bool) -> windows::core::Result<Vec<String>> {
    let Some(container) = bluetooth::container_id(address) else { return Ok(Vec::new()) };
    let mut filters = Vec::new();
    // SAFETY: COM calls on live objects; the connected-to ID is freed after copying it.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))?;
        for i in 0..endpoints.GetCount()? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let Ok(topology) = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else { continue };
            let Ok(connector) = topology.GetConnector(0) else { continue };
            let Ok(id) = connector.GetDeviceIdConnectedTo() else { continue };
            let filter = id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id.0.cast()));
            let lower = filter.to_ascii_lowercase();
            let hands_free = lower.contains(r"\\?\bthhfenum");
            if (hands_free || (!hands_free_only && lower.contains(r"\\?\bthenum"))) && !filters.contains(&filter) {
                filters.push(filter);
            }
        }
    }
    Ok(filters)
}

/// What the check of a pair's speaker endpoint found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderFormat {
    /// No active speaker endpoint of the pair.
    NoEndpoint,
    /// Windows can open the endpoint in its format.
    Ok { rate: u32 },
    /// Issue #29: the endpoint's stored format does not match the link, so nothing plays.
    /// `link_rates` are the rates the endpoint takes in exclusive mode instead.
    Mismatch { rate: u32, link_rates: Vec<u32> },
}

/// Opens the pair's active speaker endpoint in shared mode, as any player would, without
/// playing. When that fails with AUDCLNT_E_UNSUPPORTED_FORMAT the endpoint's stored format
/// (Sound settings > device > format) differs from the A2DP link's: the rates the endpoint takes
/// are probed, to log what would repair it.
pub fn check_render_format(address: u64) -> io::Result<RenderFormat> {
    let Some(container) = bluetooth::container_id(address) else { return Ok(RenderFormat::NoEndpoint) };
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM calls on live objects; the mix format is freed after use.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(other)?;
        for i in 0..endpoints.GetCount().map_err(other)? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let client = endpoint.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(other)?;
            let mix = client.GetMixFormat().map_err(other)?;
            let format = *mix;
            // 1 s of buffer; the client is released unstarted.
            let opened = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, mix, None);
            CoTaskMemFree(Some(mix.cast()));
            return Ok(match opened {
                Ok(()) => RenderFormat::Ok { rate: format.nSamplesPerSec },
                Err(e) if e.code() == AUDCLNT_E_UNSUPPORTED_FORMAT => {
                    let link_rates = [44_100u32, 48_000]
                        .into_iter()
                        .filter(|&rate| rate != format.nSamplesPerSec && takes_pcm(&endpoint, rate))
                        .collect();
                    RenderFormat::Mismatch { rate: format.nSamplesPerSec, link_rates }
                }
                Err(e) => return Err(other(e)),
            });
        }
    }
    Ok(RenderFormat::NoEndpoint)
}

/// The endpoint takes 16-bit stereo PCM at `rate` in exclusive mode.
fn takes_pcm(endpoint: &IMMDevice, rate: u32) -> bool {
    let format = WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: 2,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: a fresh client per probe; the format outlives the call.
    unsafe {
        endpoint
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .map(|c| c.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &format, None) == windows::Win32::Foundation::S_OK)
            .unwrap_or(false)
    }
}

fn one_shot(address: u64, property: KSPROPERTY_BTAUDIO, hands_free_only: bool) -> io::Result<()> {
    let devices = enumerator().map_err(other)?;
    let filters = filters(&devices, address, hands_free_only).map_err(other)?;
    if filters.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no Bluetooth audio endpoint for the pair"));
    }
    let mut failure = None;
    let mut issued = false;
    for filter in filters {
        let id = wide(&filter);
        let mut request = KSIDENTIFIER::default();
        request.Anonymous.Anonymous = KSIDENTIFIER_0_0 { Set: KSPROPSETID_BtAudio, Id: property.0 as u32, Flags: KSPROPERTY_TYPE_GET };
        let mut returned = 0u32;
        // SAFETY: the ID is NUL-terminated; the request is a whole KSPROPERTY with no data.
        let r = unsafe {
            devices.GetDevice(PCWSTR(id.as_ptr())).and_then(|d| d.Activate::<IKsControl>(CLSCTX_ALL, None)).and_then(|c| {
                c.KsProperty(&request, size_of::<KSIDENTIFIER>() as u32, ptr::null_mut(), 0, &mut returned)
            })
        };
        match r {
            Ok(()) => issued = true,
            Err(e) => failure = Some(e),
        }
    }
    match (issued, failure) {
        (true, _) | (false, None) => Ok(()),
        (false, Some(e)) => Err(other(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only: the default output and the pair's audio filters.
    /// `WAIR_AAP_ADDRESS=AABBCCDDEEFF cargo test -p wair-win live_audio -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a paired pair"]
    fn live_audio_reads_the_pairs_endpoints() {
        let address = u64::from_str_radix(&std::env::var("WAIR_AAP_ADDRESS").expect("WAIR_AAP_ADDRESS"), 16).unwrap();
        println!("container: {:?}", bluetooth::container_id(address).map(|g| g.data1));
        println!("default output: {:?}", is_default_output(address));
        println!("filters: {:?}", filters(&enumerator().unwrap(), address, false));
        println!("render format: {:?}", check_render_format(address));
        println!("hands-free mic in use: {:?}", hands_free_mic_in_use(address));
    }
}
