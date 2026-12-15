//! LC3 encoder and decoder for the AirPods' HD voice: mono float PCM, resampled by liblc3 between
//! the codec rate and the PCM rate (as `native/helper/lc3.cpp` did). liblc3 1.1.3 is vendored in
//! `liblc3/` and linked statically by `build.rs`.

use std::ffi::{c_int, c_uint, c_void};

/// liblc3's frame size limits (LC3_MIN_FRAME_BYTES, LC3_MAX_FRAME_BYTES).
const MIN_FRAME_BYTES: usize = 20;
const MAX_FRAME_BYTES: usize = 400;

/// `enum lc3_pcm_format`'s LC3_PCM_FORMAT_FLOAT.
const PCM_FORMAT_FLOAT: c_int = 3;

unsafe extern "C" {
    fn lc3_decoder_size(dt_us: c_int, sr_hz: c_int) -> c_uint;
    fn lc3_setup_decoder(dt_us: c_int, sr_hz: c_int, sr_pcm_hz: c_int, mem: *mut c_void) -> *mut c_void;
    fn lc3_decode(decoder: *mut c_void, data: *const c_void, nbytes: c_int, fmt: c_int, pcm: *mut c_void, stride: c_int) -> c_int;
    fn lc3_encoder_size(dt_us: c_int, sr_hz: c_int) -> c_uint;
    fn lc3_setup_encoder(dt_us: c_int, sr_hz: c_int, sr_pcm_hz: c_int, mem: *mut c_void) -> *mut c_void;
    fn lc3_encode(encoder: *mut c_void, fmt: c_int, pcm: *const c_void, stride: c_int, nbytes: c_int, out: *mut c_void) -> c_int;
}

/// A codec's liblc3 state: `size` bytes, 16-byte aligned, and the handle liblc3 set up in them.
/// None for a frame duration other than 7.5 or 10 ms, or a configuration liblc3 refuses.
fn setup(frame_us: i32, size: c_uint, init: impl FnOnce(*mut c_void) -> *mut c_void) -> Option<(Box<[u128]>, *mut c_void)> {
    if !(frame_us == 7500 || frame_us == 10_000) || size == 0 {
        return None;
    }
    let mut mem = vec![0u128; (size as usize).div_ceil(16)].into_boxed_slice();
    let handle = init(mem.as_mut_ptr().cast());
    (!handle.is_null()).then_some((mem, handle))
}

/// PCM samples per frame, as liblc3's lc3_frame_samples (44.1 kHz runs as 48 kHz).
pub fn frame_samples(frame_us: i32, pcm_rate: i32) -> usize {
    let rate = if pcm_rate == 44_100 { 48_000 } else { pcm_rate };
    (i64::from(frame_us) * i64::from(rate) / 1_000_000).max(0) as usize
}

/// An LC3 decoder. `frame_us`: 7500 or 10000; `sample_rate`: the codec rate (8000, 16000, 24000,
/// 32000, 48000); `pcm_rate`: the rate of the PCM it outputs.
pub struct Lc3Decoder {
    handle: *mut c_void,
    samples: usize,
    _mem: Box<[u128]>,
}

// SAFETY: the liblc3 state is owned by this value alone and used by one caller at a time.
unsafe impl Send for Lc3Decoder {}

impl Lc3Decoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        // SAFETY: plain values; the state lives in `mem`, which the decoder keeps.
        let (mem, handle) = setup(frame_us, unsafe { lc3_decoder_size(frame_us, pcm_rate) }, |mem| unsafe {
            lc3_setup_decoder(frame_us, sample_rate, pcm_rate, mem)
        })
        .ok_or("The LC3 decoder could not be created.")?;
        Ok(Self { handle, samples: frame_samples(frame_us, pcm_rate), _mem: mem })
    }

    /// PCM samples per frame.
    pub fn frame_samples(&self) -> usize {
        self.samples
    }

    /// Decodes one frame into `pcm` (room for a frame); an empty frame conceals a lost one, and so
    /// does liblc3 for a frame that fails to decode. Returns the samples written, or -1.
    pub fn decode(&mut self, frame: &[u8], pcm: &mut [f32]) -> i32 {
        if pcm.len() < self.samples {
            return -1;
        }
        let data = if frame.is_empty() { std::ptr::null() } else { frame.as_ptr().cast() };
        // SAFETY: `pcm` holds a frame; `frame` is read for its length only. A frame that fails to
        // decode is concealed (result 1), which still fills `pcm`.
        if unsafe { lc3_decode(self.handle, data, frame.len() as c_int, PCM_FORMAT_FLOAT, pcm.as_mut_ptr().cast(), 1) } < 0 {
            return -1;
        }
        self.samples as i32
    }
}

/// An LC3 encoder; parameters as [`Lc3Decoder`], `pcm_rate` being the rate of the PCM it takes.
pub struct Lc3Encoder {
    handle: *mut c_void,
    samples: usize,
    _mem: Box<[u128]>,
}

// SAFETY: the liblc3 state is owned by this value alone and used by one caller at a time.
unsafe impl Send for Lc3Encoder {}

impl Lc3Encoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        // SAFETY: plain values; the state lives in `mem`, which the encoder keeps.
        let (mem, handle) = setup(frame_us, unsafe { lc3_encoder_size(frame_us, pcm_rate) }, |mem| unsafe {
            lc3_setup_encoder(frame_us, sample_rate, pcm_rate, mem)
        })
        .ok_or("The LC3 encoder could not be created.")?;
        Ok(Self { handle, samples: frame_samples(frame_us, pcm_rate), _mem: mem })
    }

    /// PCM samples per frame.
    pub fn frame_samples(&self) -> usize {
        self.samples
    }

    /// Encodes one frame of `pcm` into `frame` (its whole length, 20..400 bytes). False on an error.
    pub fn encode(&mut self, pcm: &[f32], frame: &mut [u8]) -> bool {
        if pcm.len() < self.samples || !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&frame.len()) {
            return false;
        }
        // SAFETY: `pcm` holds a frame, `frame` its byte count.
        unsafe { lc3_encode(self.handle, PCM_FORMAT_FLOAT, pcm.as_ptr().cast(), 1, frame.len() as c_int, frame.as_mut_ptr().cast()) >= 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::aac_decoder::tests::{sine, tone};

    #[test]
    fn frame_sizes_match_liblc3() {
        assert_eq!(frame_samples(7500, 48_000), 360);
        assert_eq!(frame_samples(10_000, 48_000), 480);
        assert_eq!(frame_samples(7500, 44_100), 360);
        assert_eq!(frame_samples(7500, 24_000), 180);
    }

    #[test]
    fn round_trip_keeps_a_tone_and_conceals() {
        let mut encoder = Lc3Encoder::new(7500, 24_000, 48_000).unwrap();
        let mut decoder = Lc3Decoder::new(7500, 24_000, 48_000).unwrap();
        assert!(Lc3Encoder::new(5000, 24_000, 48_000).is_err());
        let input = sine(1000.0, 0.3, 0, 360 * 140);
        let mut output = Vec::new();
        let mut frame = [0u8; 58];
        let mut pcm = [0f32; 360];
        for chunk in input.chunks(360) {
            assert!(encoder.encode(chunk, &mut frame));
            assert_eq!(decoder.decode(&frame, &mut pcm), 360);
            output.extend_from_slice(&pcm);
        }
        let (share, rms) = tone(&output[3600..], 1000.0);
        assert!(share > 0.97, "{share}");
        assert!((rms - 0.3 / 2f32.sqrt()).abs() < 0.03, "{rms}");
        // A lost frame is concealed: still a full frame, still the tone.
        assert_eq!(decoder.decode(&[], &mut pcm), 360);
        assert!(pcm.iter().any(|s| s.abs() > 0.05));
        assert!(!encoder.encode(&input[..100], &mut frame));
        assert_eq!(decoder.decode(&frame, &mut pcm[..100]), -1);
    }
}
