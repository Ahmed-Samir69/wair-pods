//! A loopback capture of what Windows plays to a pair (`mixer.cpp`'s `Loopback`), as mono
//! 48 kHz, pulled by the caller's own thread.

use windows::Win32::Foundation::{ERROR_NOT_FOUND, WAIT_FAILED};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, eRender,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{Error, GUID, HRESULT, Result};

use super::endpoints::{self, Event, WaveFormat, activate, find_pair_endpoint, init_legacy, init_low_latency};
use super::format::{Format, read_sample};

/// The capture's rate.
pub const LOOPBACK_RATE: u32 = 48_000;

/// Packets averaged to mono and, when Windows cannot convert the rate, resampled (linear).
#[derive(Default)]
struct Downmix {
    format: Format,
    /// Input frames per output sample.
    step: f64,
    frac: f64,
    previous: f32,
    /// Mono 48 kHz not yet read, from `next` on.
    pending: Vec<f32>,
    next: usize,
}

impl Downmix {
    fn new(format: Format) -> Self { Self { format, step: f64::from(format.rate) / f64::from(LOOPBACK_RATE), ..Self::default() } }

    fn push(&mut self, data: &[u8], frames: u32, silent: bool) {
        let channels = self.format.channels as usize;
        let scale = 1.0 / channels as f32;
        for f in 0..frames as usize {
            let mut sample = 0.0;
            if !silent {
                for c in 0..channels {
                    sample += read_sample(data, f * channels + c, &self.format);
                }
                sample *= scale;
            }
            if self.format.rate == LOOPBACK_RATE {
                self.pending.push(sample);
                continue;
            }
            // Output points between the previous input sample (0) and this one (1).
            while self.frac < 1.0 {
                self.pending.push(self.previous + (sample - self.previous) * self.frac as f32);
                self.frac += self.step;
            }
            self.frac -= 1.0;
            self.previous = sample;
        }
    }

    fn is_empty(&self) -> bool { self.next == self.pending.len() }

    fn take(&mut self, out: &mut [f32]) -> usize {
        let count = out.len().min(self.pending.len() - self.next).min(i32::MAX as usize);
        out[..count].copy_from_slice(&self.pending[self.next..self.next + count]);
        self.next += count;
        if self.next == self.pending.len() {
            self.pending.clear();
            self.next = 0;
        }
        count
    }
}

/// What Windows plays to a pair (its A2DP output, else its Hands-Free one) as mono float 48 kHz.
/// Used by one thread at a time; stopped when dropped.
pub struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
    period: u32,
    mix: Downmix,
}

// SAFETY: the WASAPI objects are free-threaded; the capture is used by one thread at a time.
unsafe impl Send for Loopback {}

impl Loopback {
    /// `container`: the pair's container ID ([`super::PairSource::container_id`]). Fails with
    /// `ERROR_NOT_FOUND` when the pair has no active output.
    pub fn open(container: Option<GUID>) -> Result<Self> {
        let enumerator = endpoints::enumerator()?;
        let device = match find_pair_endpoint(&enumerator, container, eRender, false)? {
            Some(d) => d,
            None => find_pair_endpoint(&enumerator, container, eRender, true)?
                .ok_or_else(|| Error::from(HRESULT::from_win32(ERROR_NOT_FOUND.0)))?,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_LOOPBACK;
        let mut client = activate(&device)?;
        let mix = WaveFormat::of(&client)?;
        let device_format = mix.parse();
        let format;
        let mut period;
        if let Some(df) = device_format
            && df.rate == LOOPBACK_RATE
        {
            format = df;
            period = init_low_latency(&client, flags, &mix);
            if period == 0 {
                client = activate(&device)?;
                period = init_legacy(&client, flags, &mix)?;
            }
        } else {
            // Windows converts to float32 at 48 kHz in the device's channels; else the device's
            // format is read as is.
            let channels = mix.header().nChannels;
            let mask = device_format.map_or(0, |f| f.mask);
            let wanted = WaveFormat::float(channels, LOOPBACK_RATE, mask);
            let convert = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client = activate(&device)?;
            match init_legacy(&client, flags | convert, &wanted) {
                Ok(p) => {
                    period = p;
                    format = Format { channels: channels.into(), rate: LOOPBACK_RATE, mask, bits: 32, float: true };
                }
                Err(_) => {
                    let df = device_format.ok_or_else(|| Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT))?;
                    client = activate(&device)?;
                    period = init_legacy(&client, flags, &mix)?;
                    format = df;
                }
            }
        }
        let event = Event::new()?;
        // SAFETY: COM calls on a live client.
        let capture = unsafe {
            client.SetEventHandle(event.handle())?;
            let capture: IAudioCaptureClient = client.GetService()?;
            capture
        };
        let period = (u64::from(period) * u64::from(LOOPBACK_RATE) / u64::from(format.rate)) as u32;
        // SAFETY: COM call on a live client.
        unsafe { client.Start()? };
        Ok(Self { client, capture, event, period, mix: Downmix::new(format) })
    }

    /// Samples per capture packet.
    pub fn period(&self) -> u32 { self.period }

    /// Waits up to `timeout_ms` for audio when none is buffered; returns the samples written to
    /// `out` (0 = none came, as while Windows plays nothing there), or an error when the stream
    /// failed (drop it and reopen).
    pub fn read(&mut self, out: &mut [f32], timeout_ms: u32) -> Result<usize> {
        // The event may still be set for a packet an earlier drain took: 0 only once the timeout
        // really ran out.
        // SAFETY: plain tick count.
        let deadline = unsafe { GetTickCount64() } + u64::from(timeout_ms);
        while self.mix.is_empty() {
            self.drain()?;
            if !self.mix.is_empty() {
                break;
            }
            // SAFETY: plain tick count.
            let now = unsafe { GetTickCount64() };
            if now >= deadline {
                return Ok(0);
            }
            // SAFETY: the event lives as long as self.
            if unsafe { WaitForSingleObject(self.event.handle(), (deadline - now) as u32) } == WAIT_FAILED {
                return Err(Error::from_thread());
            }
        }
        Ok(self.mix.take(out))
    }

    fn drain(&mut self) -> Result<()> {
        let block = self.mix.format.block();
        // SAFETY: COM calls on a live stream; the packet is read before it is released.
        unsafe {
            loop {
                if self.capture.GetNextPacketSize()? == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let bytes = if silent { &[][..] } else { std::slice::from_raw_parts(data, frames as usize * block) };
                self.mix.push(bytes, frames, silent);
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: COM call on a live client.
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float_bytes(samples: &[f32]) -> Vec<u8> { samples.iter().flat_map(|s| s.to_le_bytes()).collect() }

    #[test]
    fn stereo_48k_averages_to_mono() {
        let mut m = Downmix::new(Format { channels: 2, rate: 48_000, mask: 3, bits: 32, float: true });
        m.push(&float_bytes(&[1.0, 0.0, 0.5, 0.5, -1.0, -0.5]), 3, false);
        let mut out = [0.0; 8];
        assert_eq!(m.take(&mut out), 3);
        assert_eq!(&out[..3], [0.5, 0.5, -0.75]);
        assert!(m.is_empty());
        m.push(&[], 2, true);
        assert_eq!(m.take(&mut out[..1]), 1);
        assert_eq!(m.take(&mut out), 1);
        assert_eq!(out[0], 0.0);
    }

    #[test]
    fn other_rates_are_resampled_linearly() {
        // 16-bit mono 24 kHz: two outputs per input, the second halfway from the previous input.
        let mut m = Downmix::new(Format { channels: 1, rate: 24_000, mask: 0, bits: 16, float: false });
        let data: Vec<u8> = [16384i16, 0, -16384].iter().flat_map(|s| s.to_le_bytes()).collect();
        m.push(&data, 3, false);
        let mut out = [9.0; 8];
        assert_eq!(m.take(&mut out), 6);
        assert_eq!(&out[..6], [0.0, 0.25, 0.5, 0.25, 0.0, -0.25]);
        // 96 kHz: one output per two inputs.
        let mut m = Downmix::new(Format { channels: 1, rate: 96_000, mask: 0, bits: 32, float: true });
        m.push(&float_bytes(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0]), 6, false);
        let mut out = [0.0; 8];
        assert_eq!(m.take(&mut out), 3);
        assert_eq!(&out[..3], [0.0, 1.0, 3.0]);
    }
}
