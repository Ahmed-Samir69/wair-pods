//! WebRTC AudioProcessing (`WebRtcApm.cs`) and the voice enhancements built on its AGC2
//! (`Enhance/WebRtcEnhancements.cs`).

use std::ffi::{c_int, c_void};
use std::io;
use std::path::Path;

use libloading::Library;

use super::catalog;
use crate::enhance::gain::Gain;
use crate::enhance::voice;
use crate::stage::{Chain, MicStage};

type Create = unsafe extern "C" fn(c_int, c_int) -> *mut c_void;
type CreateAgc2 = unsafe extern "C" fn(c_int, c_int, f32, f32, f32, f32, f32, f32) -> *mut c_void;
type Process = unsafe extern "C" fn(*mut c_void, *mut f32) -> c_int;
type Destroy = unsafe extern "C" fn(*mut c_void);

/// WebRTC AudioProcessing capture path (webrtc_apm.dll = webrtc-audio-processing 2.1 + WPods C wrapper) in one of
/// two setups, see [`noise_suppressor`](Self::noise_suppressor) and [`agc2`](Self::agc2). 480-sample 48 kHz frames,
/// floats in -1..1, in place, no latency. The factories fail when webrtc_apm.dll is missing or the config is
/// invalid. One caller at a time.
pub struct WebRtcApm {
    state: *mut c_void,
    process: Process,
    destroy: Destroy,
    _library: Library,
}

// SAFETY: an AudioProcessing instance is used by one caller at a time and is not tied to the creating thread.
unsafe impl Send for WebRtcApm {}

impl WebRtcApm {
    /// WebRTC's high-pass filter, then the stationary noise suppressor at kVeryHigh (Wiener-type gain from a
    /// quantile noise estimate and a speech/noise likelihood model, computed on the 0-8 kHz band and applied to the
    /// upper bands too). No AEC, no AGC. webrtc_apm.dll comes from `dir`.
    pub fn noise_suppressor(dir: &Path) -> io::Result<Self> {
        // Level: AudioProcessing::Config::NoiseSuppression::Level (kLow 0, kModerate 1, kHigh 2, kVeryHigh 3).
        Self::open(dir, "WebRTC audio processing", |library| unsafe {
            // SAFETY: the wrapper's C signature.
            let create = *catalog::symbol::<Create>(library, b"wapm_create\0")?;
            Ok(create(3, 1))
        })
    }

    /// WebRTC AGC2 (AudioProcessing GainController2): the adaptive digital controller (RNN voice activity detector,
    /// speech level estimator, saturation protector, noise level guard; gain only raises speech, 0 to max gain,
    /// towards -(headroom + saturation margin) dBFS), then the AGC2 limiter. No noise suppression.
    /// `headroom_db`: target margin below 0 dBFS on top of the saturation margin (WebRTC 5). `initial_gain_db`: gain
    /// before the first speech (WebRTC 15).
    pub fn agc2(dir: &Path, headroom_db: f32, initial_gain_db: f32) -> io::Result<Self> {
        // No high-pass, adaptive on; max gain 50 dB, gain slew 6 dB/s, max output noise -50 dBFS (the WebRTC
        // defaults); no fixed digital gain.
        Self::open(dir, "WebRTC AGC2", |library| unsafe {
            // SAFETY: the wrapper's C signature.
            let create = *catalog::symbol::<CreateAgc2>(library, b"wapm_create_agc2\0")?;
            Ok(create(0, 1, headroom_db, 50.0, initial_gain_db, 6.0, -50.0, 0.0))
        })
    }

    fn open(dir: &Path, what: &str, create: impl FnOnce(&Library) -> io::Result<*mut c_void>) -> io::Result<Self> {
        let library = catalog::load_library(dir, "webrtc_apm.dll")?;
        // SAFETY: the wrapper's C signatures; the pointers live as long as the library, which the state keeps.
        let (process, destroy) = unsafe {
            (
                *catalog::symbol::<Process>(&library, b"wapm_process\0")?,
                *catalog::symbol::<Destroy>(&library, b"wapm_destroy\0")?,
            )
        };
        let state = create(&library)?;
        if state.is_null() {
            return Err(io::Error::other(format!("{what} could not be initialized")));
        }
        Ok(Self { state, process, destroy, _library: library })
    }
}

impl MicStage for WebRtcApm {
    fn process(&mut self, frame: &mut [f32]) {
        assert_eq!(frame.len(), crate::stage::FRAME, "WebRTC APM takes 480-sample frames");
        // SAFETY: live state; the frame holds the 480 samples the wrapper's stream config expects.
        let _ = unsafe { (self.process)(self.state, frame.as_mut_ptr()) };
    }
}

impl Drop for WebRtcApm {
    fn drop(&mut self) {
        // SAFETY: the state came from the wrapper and is destroyed once.
        unsafe { (self.destroy)(self.state) }
    }
}

// Voice enhancements built on WebRTC AGC2 (in webrtc_apm.dll). Like `enhance::voice` they run after the mode's model
// on the x4 signal and are loudness matched to enhancement Off at the measured AirPods speech level (about -24 dBFS
// RMS after x4) through their target (headroom). AGC2's adaptive gain never goes below 0 dB, so two families: on the
// x4 signal (raises only speech quieter than Off, starts at 0 dB) and full range (the x4 undone first, as AGC2 would
// see the raw microphone: raises and lowers, starts at the WebRTC default 15 dB). No latency.

/// On the x4 signal: a booster for quiet speech, Off-level speech passes at 0 dB.
pub fn agc2_clean_eq(dir: &Path) -> io::Result<Chain> {
    let agc2 = WebRtcApm::agc2(dir, 8.0, 0.0)?;
    Ok(Chain(vec![Box::new(voice::clean_eq()), Box::new(agc2)]))
}

/// Full range: input back at the x1 level, AGC2 sets the final level.
pub fn agc2_full_clean_eq(dir: &Path) -> io::Result<Chain> {
    let agc2 = WebRtcApm::agc2(dir, 6.8, 15.0)?;
    let stages: Vec<Box<dyn MicStage>> = vec![Box::new(Gain::new(-12.04)), Box::new(voice::clean_eq()), Box::new(agc2)];
    Ok(Chain(stages))
}
