//! Voice enhancements built from the enhancement blocks (`Enhance/VoiceEnhancements.cs`).
//!
//! Fixed chains, run after the mode's model on the x4 signal like every stage. Thresholds are tuned
//! for the measured AirPods speech level (about -36 dBFS RMS at x1, so about -24 dBFS after x4).
//! Every chain is loudness matched to enhancement Off at that level: chains without leveller end in
//! a fixed make-up [`Gain`]; chains with leveller level speech to the loudness of Off and end in a
//! make-up gain for the compression after the leveller. All blocks are IIR or envelope based: no
//! latency.

use super::compressor::Compressor;
use super::de_esser::DeEsser;
use super::equalizer::Equalizer;
use super::expander::Expander;
use super::gain::Gain;
use super::level::SAMPLE_RATE;
use super::leveller::{Leveller, VoiceProbability};
use crate::dsp::biquad::{Biquad, Q_BUTTERWORTH};
use crate::stage::Chain;

/// Without leveller.
pub fn clean_eq() -> Chain {
    Chain(vec![Box::new(Equalizer::new(vec![hp(80.0), peak(275.0, 1.0, -3.0), peak(3500.0, 0.9, 2.5)])), Box::new(Gain::new(0.5))])
}

/// With leveller: the target puts speech at the loudness of Off; a trailing make-up gain restores
/// what the compressor after it takes off (raising the target instead would only push the
/// compressor harder). `vad` is the leveller's RNNoise voice probability.
pub fn apple_inspired(vad: VoiceProbability) -> Chain {
    Chain(vec![
        Box::new(Equalizer::new(vec![hp(90.0), peak(300.0, 1.0, -2.0), peak(3000.0, 0.7, 2.0), high_shelf(10_000.0, 1.5)])),
        Box::new(Leveller::new(vad, -23.6, Leveller::DEFAULT_MAX_GAIN_DB, Leveller::DEFAULT_NOISE_CEILING_DB)),
        Box::new(DeEsser::new(-42.0, DeEsser::DEFAULT_RATIO, DeEsser::DEFAULT_MAX_REDUCTION_DB)),
        Box::new(Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0)),
        Box::new(Expander::new(-48.0, 2.0, -10.0, Expander::DEFAULT_HOLD_MS, Expander::DEFAULT_RELEASE_DB_PER_SECOND)),
        Box::new(Gain::new(3.9)),
    ])
}

fn hp(hz: f32) -> Biquad {
    Biquad::high_pass(SAMPLE_RATE, hz, Q_BUTTERWORTH)
}

fn peak(hz: f32, q: f32, gain_db: f32) -> Biquad {
    Biquad::peaking(SAMPLE_RATE, hz, q, gain_db)
}

fn high_shelf(hz: f32, gain_db: f32) -> Biquad {
    Biquad::high_shelf(SAMPLE_RATE, hz, Q_BUTTERWORTH, gain_db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::{FRAME, MicStage};

    fn sine_gain_db(stage: &mut dyn MicStage, hz: f32, level: f32) -> f32 {
        let mut out = Vec::new();
        for k in 0..200 {
            let mut f: [f32; FRAME] = std::array::from_fn(|i| level * (2.0 * std::f32::consts::PI * hz * (k * FRAME + i) as f32 / SAMPLE_RATE).sin());
            stage.process(&mut f);
            if k >= 100 {
                out.extend_from_slice(&f);
            }
        }
        let rms = (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).sqrt();
        20.0 * (rms / (level / 2f32.sqrt())).log10()
    }

    #[test]
    fn clean_eq_shapes_and_makes_up() {
        // 1 kHz: between the cut and the lift, about the make-up gain.
        let g = sine_gain_db(&mut clean_eq(), 1000.0, 0.06);
        assert!((g - 0.5).abs() < 0.6, "{g}");
        // 3.5 kHz: the lift plus the make-up.
        let g = sine_gain_db(&mut clean_eq(), 3500.0, 0.06);
        assert!((g - 3.0).abs() < 0.3, "{g}");
        // 20 Hz rumble is cut by the 80 Hz high-pass.
        assert!(sine_gain_db(&mut clean_eq(), 20.0, 0.06) < -20.0);
    }

    #[test]
    fn apple_inspired_runs_and_stays_finite() {
        let mut chain = apple_inspired(Box::new(|_| 1.0));
        let g = sine_gain_db(&mut chain, 1000.0, 0.09);
        assert!(g.is_finite() && g.abs() < 12.0, "{g}");
        let mut silence = [0.0f32; FRAME];
        apple_inspired(Box::new(|_| 0.0)).process(&mut silence);
        assert!(silence.iter().all(|s| *s == 0.0));
    }
}
