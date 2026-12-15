//! LC3 encoder and decoder (liblc3) for the AirPods' HD voice: mono float PCM, resampled by liblc3
//! between the codec rate and the PCM rate (`native/helper/lc3.cpp`). liblc3 is reached through the
//! `wpn_lc3_*` exports of wpods_native.dll, loaded at run time; that DLL is replaced in a later
//! phase.

use std::ffi::{c_int, c_void};
use std::path::Path;
use std::sync::Mutex;

use libloading::Library;

use super::ffmpeg::symbol;

pub const NATIVE_DLL: &str = "wpods_native.dll";

/// liblc3's frame size limits (LC3_MIN_FRAME_BYTES, LC3_MAX_FRAME_BYTES).
const MIN_FRAME_BYTES: usize = 20;
const MAX_FRAME_BYTES: usize = 400;

struct Native {
    decoder_create: unsafe extern "C" fn(c_int, c_int, c_int) -> *mut c_void,
    decode: unsafe extern "C" fn(*mut c_void, *const u8, c_int, *mut f32) -> c_int,
    decoder_free: unsafe extern "C" fn(*mut c_void),
    encoder_create: unsafe extern "C" fn(c_int, c_int, c_int) -> *mut c_void,
    encode: unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut u8) -> c_int,
    encoder_free: unsafe extern "C" fn(*mut c_void),
    _library: Library,
}

static LOADED: Mutex<Option<&'static Native>> = Mutex::new(None);

/// Loads wpods_native.dll's LC3 functions once per process, from `dir` or (None) the standard DLL
/// search (the executable's folder first). Codecs created later use them; a failed load is retried
/// on the next call.
pub fn load(dir: Option<&Path>) -> Result<(), String> {
    native(dir).map(|_| ())
}

fn native(dir: Option<&Path>) -> Result<&'static Native, String> {
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = *loaded {
        return Ok(n);
    }
    let path = dir.map_or_else(|| NATIVE_DLL.into(), |d| d.join(NATIVE_DLL));
    // SAFETY: wpods_native's DllMain does nothing that could conflict with this process.
    let library = unsafe { Library::new(&path) }.map_err(|e| format!("{NATIVE_DLL} not loaded: {e}"))?;
    let n = Native {
        decoder_create: symbol!(library, wpn_lc3_decoder_create),
        decode: symbol!(library, wpn_lc3_decode),
        decoder_free: symbol!(library, wpn_lc3_decoder_free),
        encoder_create: symbol!(library, wpn_lc3_encoder_create),
        encode: symbol!(library, wpn_lc3_encode),
        encoder_free: symbol!(library, wpn_lc3_encoder_free),
        _library: library,
    };
    let n: &'static Native = Box::leak(Box::new(n));
    *loaded = Some(n);
    Ok(n)
}

/// PCM samples per frame, as liblc3's lc3_frame_samples (44.1 kHz runs as 48 kHz).
pub fn frame_samples(frame_us: i32, pcm_rate: i32) -> usize {
    let rate = if pcm_rate == 44_100 { 48_000 } else { pcm_rate };
    (i64::from(frame_us) * i64::from(rate) / 1_000_000).max(0) as usize
}

/// An LC3 decoder. `frame_us`: 7500 or 10000; `sample_rate`: the codec rate (8000, 16000, 24000,
/// 32000, 48000); `pcm_rate`: the rate of the PCM it outputs.
pub struct Lc3Decoder {
    native: &'static Native,
    handle: *mut c_void,
    samples: usize,
}

// SAFETY: the liblc3 state is owned by this value alone and used by one caller at a time.
unsafe impl Send for Lc3Decoder {}

impl Lc3Decoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        let native = native(None)?;
        // SAFETY: plain values; null on a bad config.
        let handle = unsafe { (native.decoder_create)(frame_us, sample_rate, pcm_rate) };
        if handle.is_null() {
            return Err("The LC3 decoder could not be created.".into());
        }
        Ok(Self { native, handle, samples: frame_samples(frame_us, pcm_rate) })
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
        let data = if frame.is_empty() { std::ptr::null() } else { frame.as_ptr() };
        // SAFETY: `pcm` holds a frame; `frame` is read for its length only.
        unsafe { (self.native.decode)(self.handle, data, frame.len() as c_int, pcm.as_mut_ptr()) }
    }
}

impl Drop for Lc3Decoder {
    fn drop(&mut self) {
        // SAFETY: made by wpn_lc3_decoder_create, freed once.
        unsafe { (self.native.decoder_free)(self.handle) };
    }
}

/// An LC3 encoder; parameters as [`Lc3Decoder`], `pcm_rate` being the rate of the PCM it takes.
pub struct Lc3Encoder {
    native: &'static Native,
    handle: *mut c_void,
    samples: usize,
}

// SAFETY: the liblc3 state is owned by this value alone and used by one caller at a time.
unsafe impl Send for Lc3Encoder {}

impl Lc3Encoder {
    pub fn new(frame_us: i32, sample_rate: i32, pcm_rate: i32) -> Result<Self, String> {
        let native = native(None)?;
        // SAFETY: plain values; null on a bad config.
        let handle = unsafe { (native.encoder_create)(frame_us, sample_rate, pcm_rate) };
        if handle.is_null() {
            return Err("The LC3 encoder could not be created.".into());
        }
        Ok(Self { native, handle, samples: frame_samples(frame_us, pcm_rate) })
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
        unsafe { (self.native.encode)(self.handle, pcm.as_ptr(), frame.len() as c_int, frame.as_mut_ptr()) == 0 }
    }
}

impl Drop for Lc3Encoder {
    fn drop(&mut self) {
        // SAFETY: made by wpn_lc3_encoder_create, freed once.
        unsafe { (self.native.encoder_free)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::aac_decoder::tests::{sine, tone};
    use crate::codec::ffmpeg::test_dir;

    #[test]
    fn frame_sizes_match_liblc3() {
        assert_eq!(frame_samples(7500, 48_000), 360);
        assert_eq!(frame_samples(10_000, 48_000), 480);
        assert_eq!(frame_samples(7500, 44_100), 360);
        assert_eq!(frame_samples(7500, 24_000), 180);
    }

    #[test]
    #[ignore = "needs wpods_native.dll of the C# build"]
    fn round_trip_keeps_a_tone_and_conceals() {
        load(Some(&test_dir())).unwrap();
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
