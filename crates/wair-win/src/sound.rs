//! Short sounds on the default output (the C# `Sounds.Play`), for the hotkeys' cues: written in
//! the output's own shared-mode format (32-bit float at its rate), so Windows converts nothing,
//! after 300 ms of silence when nothing plays on it (an output that may be asleep would clip the
//! start). A newer sound stops the one playing.
//!
//! WASAPI rather than `PlaySound`, which would stop the low-latency keep-alive's loop.

use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::core::GUID;

use crate::com;

const WAKE_LEAD: Duration = Duration::from_millis(300);
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// The number of the last [`play`]; an older sound stops when it changes.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Plays the stereo samples (interleaved, -1 to 1) `render` makes at the output's rate; returns
/// at once. Failures are logged.
pub fn play(what: &'static str, render: impl FnOnce(u32) -> Vec<f32> + Send + 'static) {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let started = thread::Builder::new().name("sound".into()).spawn(move || {
        if let Err(e) = play_now(render, generation) {
            log::warn!("sound {what} not played: {e}");
        }
    });
    if let Err(e) = started {
        log::warn!("sound {what}: no thread: {e}");
    }
}

fn play_now(render: impl FnOnce(u32) -> Vec<f32>, generation: u64) -> windows::core::Result<()> {
    com::ensure_mta()?;
    // SAFETY: COM calls on live objects; the mix format is freed after use and the buffer is
    // written within the frames GetBuffer gave.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        // Nothing plays on the output, so it may be asleep.
        let silent = device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).and_then(|m| m.GetPeakValue()).is_ok_and(|p| p <= 0.0);
        let client = device.Activate::<IAudioClient>(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let format: WAVEFORMATEX = *mix;
        let float = format.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
            || (format.wFormatTag == WAVE_FORMAT_EXTENSIBLE && {
                let ext = mix.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned();
                let sub = ext.SubFormat;
                sub == SUBTYPE_IEEE_FLOAT
            });
        let (tag, bits) = (format.wFormatTag, format.wBitsPerSample);
        let (rate, channels) = (format.nSamplesPerSec, usize::from(format.nChannels));
        if !float || bits != 32 || channels == 0 {
            CoTaskMemFree(Some(mix.cast()));
            log::warn!("sound: output format tag 0x{tag:04X} is not 32-bit float");
            return Ok(());
        }
        let stereo = render(rate);
        let lead = if silent { (rate as u64 * WAKE_LEAD.as_millis() as u64 / 1000) as usize } else { 0 };
        let frames = lead + stereo.len() / 2;
        let duration = (frames as i64 + i64::from(rate / 10)) * 10_000_000 / i64::from(rate);
        let opened = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, duration, 0, mix, None);
        CoTaskMemFree(Some(mix.cast()));
        opened?;
        let out = client.GetService::<IAudioRenderClient>()?;
        let buffer = out.GetBuffer(frames as u32)?.cast::<f32>();
        let target = std::slice::from_raw_parts_mut(buffer, frames * channels);
        target.fill(0.0);
        for (i, pair) in stereo.as_chunks::<2>().0.iter().enumerate() {
            let at = (lead + i) * channels;
            if channels == 1 {
                target[at] = (pair[0] + pair[1]) / 2.0;
            } else {
                target[at] = pair[0];
                target[at + 1] = pair[1];
            }
        }
        out.ReleaseBuffer(frames as u32, 0)?;
        // A newer sound already started: this one is dropped.
        if GENERATION.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        client.Start()?;
        let end = Instant::now() + Duration::from_millis(frames as u64 * 1000 / u64::from(rate) + 100);
        while Instant::now() < end && GENERATION.load(Ordering::SeqCst) == generation {
            thread::sleep(Duration::from_millis(10));
        }
        client.Stop()?;
    }
    Ok(())
}
