//! Automatic speech leveller (`Enhance/Leveller.cs`).

use super::level;
use crate::stage::{FRAME, MicStage};

/// RNNoise's voice probability (0..1) for one 480-sample frame given in RNNoise's 16-bit scale
/// (full scale = 32768). The C# leveller runs its own RNNoise state for this; here the caller
/// supplies it (from `models::rnnoise`), so this file needs no DLL. Creating it is what fails when
/// rnnoise.dll is missing.
pub type VoiceProbability = Box<dyn FnMut(&[f32; FRAME]) -> f32 + Send>;

const RNNOISE_SCALE: f32 = 32768.0;
const INITIAL_GAIN_DB: f32 = 0.0;
const MIN_GAIN_DB: f32 = -24.0;
/// Voice probability from which a frame counts as speech.
const SPEECH_THRESHOLD: f32 = 0.90;
const NOISE_THRESHOLD: f32 = 0.20;
/// Per voiced frame: ~0.5 s.
const SPEECH_ALPHA: f32 = 0.02;
const INITIAL_NOISE_DB: f32 = -60.0;
const NOISE_RISE_DB_PER_FRAME: f32 = 5.0 / 100.0;
const NOISE_FALL_ALPHA: f32 = 0.5;
const MAX_UP_DB_PER_FRAME: f32 = 6.0 / 100.0;
const MAX_DOWN_DB_PER_FRAME: f32 = 20.0 / 100.0;

/// Automatic speech leveller in the style of WebRTC AGC2 adaptive digital (own code): an RNNoise
/// voice probability per frame keys a speech level estimate (RMS of voiced frames, ~0.5 s average)
/// and a noise floor estimate (frames with almost no voice: falls fast, rises at most 5 dB/s so
/// keyboard clicks between words do not lift it; starts at -60 dBFS). Gain = target - speech level,
/// limited to [-24 dB, max gain] and capped so the noise floor never comes out above the noise
/// ceiling (AGC2 max_output_noise_level_dbfs). The gain moves at most 6 dB/s up (AGC2
/// max_gain_change_db_per_second) and 20 dB/s down, ramped per sample across the frame. Runs after
/// the pipeline's fixed x4 (like every stage), starts at 0 dB and sets the final speech level
/// itself; the gain range is relative to that x4 signal.
/// The audio does not pass through RNNoise: no latency. Works on whole 480-sample frames.
pub struct Leveller {
    vad: VoiceProbability,
    input: [f32; FRAME],
    target_db: f32,
    max_gain_db: f32,
    noise_ceiling_db: f32,
    speech_power: f32,
    noise_db: f32,
    gain_db: f32,
}

impl Leveller {
    /// AGC2 max_gain_db 30 at x1 = 18 after x4.
    pub const DEFAULT_MAX_GAIN_DB: f32 = 18.0;
    /// AGC2 max_output_noise_level_dbfs.
    pub const DEFAULT_NOISE_CEILING_DB: f32 = -50.0;

    /// `target_db`: speech RMS level to reach, dBFS. `max_gain_db`: largest gain on top of the x4,
    /// dB. `noise_ceiling_db`: highest output noise floor, dBFS.
    pub fn new(vad: VoiceProbability, target_db: f32, max_gain_db: f32, noise_ceiling_db: f32) -> Self {
        Self {
            vad,
            input: [0.0; FRAME],
            target_db,
            max_gain_db,
            noise_ceiling_db,
            // Start as if the speech level were already measured at the level that gives the
            // initial gain.
            speech_power: 10f32.powf((target_db - INITIAL_GAIN_DB) / 10.0),
            noise_db: INITIAL_NOISE_DB,
            gain_db: INITIAL_GAIN_DB,
        }
    }

    fn frame(&mut self, frame: &mut [f32]) {
        let mut power = 0.0;
        for (x, input) in frame.iter().zip(self.input.iter_mut()) {
            power += x * x;
            *input = x * RNNOISE_SCALE;
        }
        power /= FRAME as f32;
        let voice = (self.vad)(&self.input);
        if voice >= SPEECH_THRESHOLD {
            self.speech_power += SPEECH_ALPHA * (power - self.speech_power);
        } else if voice < NOISE_THRESHOLD {
            let frame_db = level::power_to_db(power);
            self.noise_db = if frame_db < self.noise_db {
                self.noise_db + NOISE_FALL_ALPHA * (frame_db - self.noise_db)
            } else {
                frame_db.min(self.noise_db + NOISE_RISE_DB_PER_FRAME)
            };
        }
        let target_gain_db = (self.target_db - level::power_to_db(self.speech_power))
            .clamp(MIN_GAIN_DB, self.max_gain_db)
            .min(self.noise_ceiling_db - self.noise_db);
        let start_gain = level::db_to_gain(self.gain_db);
        self.gain_db += (target_gain_db - self.gain_db).clamp(-MAX_DOWN_DB_PER_FRAME, MAX_UP_DB_PER_FRAME);
        let step = (level::db_to_gain(self.gain_db) - start_gain) / FRAME as f32;
        for (i, s) in frame.iter_mut().enumerate() {
            *s *= start_gain + step * (i + 1) as f32;
        }
    }
}

impl MicStage for Leveller {
    fn process(&mut self, frame: &mut [f32]) {
        for f in frame.as_chunks_mut::<FRAME>().0 {
            self.frame(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A leveller whose VAD reports a fixed probability and records the peak of its input.
    fn leveller(voice: Arc<Mutex<f32>>, peak: Arc<Mutex<f32>>, target_db: f32) -> Leveller {
        let vad: VoiceProbability = Box::new(move |f| {
            *peak.lock().unwrap() = f.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            *voice.lock().unwrap()
        });
        Leveller::new(vad, target_db, Leveller::DEFAULT_MAX_GAIN_DB, Leveller::DEFAULT_NOISE_CEILING_DB)
    }

    /// Runs `seconds` of a constant-level (dBFS RMS) square wave; returns the last frame's gain in dB.
    fn run(l: &mut Leveller, level_db: f32, seconds: f32) -> f32 {
        let x = level::db_to_gain(level_db);
        let mut gain = 0.0;
        for _ in 0..(seconds * 100.0) as usize {
            let mut f: [f32; FRAME] = std::array::from_fn(|i| if i % 2 == 0 { x } else { -x });
            l.process(&mut f);
            gain = 20.0 * (f[FRAME - 1].abs() / x).log10();
        }
        gain
    }

    #[test]
    fn levels_loud_speech_down_to_the_target() {
        let voice = Arc::new(Mutex::new(1.0));
        let peak = Arc::new(Mutex::new(0.0));
        let mut l = leveller(voice, peak.clone(), -23.6);
        assert!((*peak.lock().unwrap()).abs() < 1e-9);
        // Speech 3.6 dB above the target: the gain goes down to -3.6 dB.
        let g = run(&mut l, -20.0, 5.0);
        assert!((g + 3.6).abs() < 0.05, "{g}");
        // The VAD sees the input in 16-bit scale.
        assert!((*peak.lock().unwrap() - level::db_to_gain(-20.0) * 32768.0).abs() < 1.0);
    }

    #[test]
    fn rises_at_most_6_db_per_second_and_stops_at_the_noise_ceiling() {
        let voice = Arc::new(Mutex::new(1.0));
        let mut l = leveller(voice, Arc::new(Mutex::new(0.0)), -23.6);
        // Quiet speech wants +16.4 dB, but the noise floor (still at its initial -60 dBFS) may only
        // be raised to the -50 dBFS ceiling: +10 dB, reached at 6 dB/s.
        let g = run(&mut l, -40.0, 1.0);
        assert!((g - 6.0).abs() < 0.1, "{g}");
        let g = run(&mut l, -40.0, 4.0);
        assert!((g - 10.0).abs() < 0.05, "{g}");
    }

    #[test]
    fn a_lower_noise_floor_allows_more_gain_up_to_the_max() {
        let voice = Arc::new(Mutex::new(0.0));
        let mut l = leveller(voice.clone(), Arc::new(Mutex::new(0.0)), -23.6);
        // Noise frames at -90 dBFS pull the floor down fast.
        run(&mut l, -90.0, 0.5);
        *voice.lock().unwrap() = 1.0;
        // Speech at -50 dBFS wants +26.4 dB: limited to the 18 dB max gain.
        let g = run(&mut l, -50.0, 10.0);
        assert!((g - 18.0).abs() < 0.05, "{g}");
    }

    #[test]
    fn noise_floor_rises_slowly() {
        let voice = Arc::new(Mutex::new(0.0));
        let mut l = leveller(voice, Arc::new(Mutex::new(0.0)), -23.6);
        run(&mut l, -30.0, 1.0);
        // 1 s of -30 dBFS noise lifts the floor by 5 dB only.
        assert!((l.noise_db + 55.0).abs() < 0.01, "{}", l.noise_db);
    }
}
