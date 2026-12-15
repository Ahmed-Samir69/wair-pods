//! Split-band de-esser (`Enhance/DeEsser.cs`).

use super::level::{self, SAMPLE_RATE};
use crate::dsp::biquad::{Biquad, Q_BUTTERWORTH};
use crate::stage::{FRAME, MicStage};

/// Split-band de-esser: the side chain is the 5-9 kHz band (high-pass + low-pass), followed by a
/// peak envelope (1 ms attack, 50 ms release); above the threshold the part of the signal above the
/// 5 kHz split (signal - low-pass 5 kHz, so the bands always sum back to the input) is turned down
/// by (1 - 1/ratio) dB per dB, at most the max reduction. Everything below 5 kHz is untouched. IIR,
/// no latency.
pub struct DeEsser {
    split: Biquad,
    side_high_pass: Biquad,
    side_low_pass: Biquad,
    low: [f32; FRAME],
    side: [f32; FRAME],
    threshold_db: f32,
    /// Envelope (amplitude) at the threshold; at or below it nothing is reduced.
    threshold_lin: f32,
    slope: f32,
    max_reduction_db: f32,
    attack: f32,
    release: f32,
    envelope: f32,
}

impl DeEsser {
    pub const DEFAULT_RATIO: f32 = 4.0;
    pub const DEFAULT_MAX_REDUCTION_DB: f32 = 6.0;

    pub fn new(threshold_db: f32, ratio: f32, max_reduction_db: f32) -> Self {
        Self {
            split: Biquad::low_pass(SAMPLE_RATE, 5000.0, Q_BUTTERWORTH),
            side_high_pass: Biquad::high_pass(SAMPLE_RATE, 5000.0, Q_BUTTERWORTH),
            side_low_pass: Biquad::low_pass(SAMPLE_RATE, 9000.0, Q_BUTTERWORTH),
            low: [0.0; FRAME],
            side: [0.0; FRAME],
            threshold_db,
            threshold_lin: level::db_to_gain(threshold_db),
            slope: 1.0 - 1.0 / ratio,
            max_reduction_db,
            attack: level::coefficient(1.0),
            release: level::coefficient(50.0),
            envelope: 0.0,
        }
    }

    /// One block of at most [`FRAME`] samples.
    fn block(&mut self, frame: &mut [f32]) {
        let low = &mut self.low[..frame.len()];
        let side = &mut self.side[..frame.len()];
        low.copy_from_slice(frame);
        self.split.process(low);
        side.copy_from_slice(frame);
        self.side_high_pass.process(side);
        self.side_low_pass.process(side);
        for i in 0..frame.len() {
            let magnitude = side[i].abs();
            let c = if magnitude > self.envelope { self.attack } else { self.release };
            self.envelope = magnitude + c * (self.envelope - magnitude);
            if self.envelope <= self.threshold_lin {
                continue;
            }
            let over_db = level::POWER_DB_PER_LOG2 * (self.envelope * self.envelope + 1e-12).log2() - self.threshold_db;
            if over_db > 0.0 {
                let gain = (-(over_db * self.slope).min(self.max_reduction_db) * level::LOG2_PER_DB).exp2();
                frame[i] = low[i] + (frame[i] - low[i]) * gain;
            }
        }
    }
}

impl MicStage for DeEsser {
    fn process(&mut self, frame: &mut [f32]) {
        for block in frame.chunks_mut(FRAME) {
            self.block(block);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(hz: f32, level_db: f32, n: usize) -> Vec<f32> {
        let a = level::db_to_gain(level_db) * 2f32.sqrt();
        (0..n).map(|i| a * (2.0 * std::f32::consts::PI * hz * i as f32 / SAMPLE_RATE).sin()).collect()
    }

    fn rms_db(x: &[f32]) -> f32 {
        10.0 * (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).log10()
    }

    fn run(d: &mut DeEsser, x: &mut [f32]) {
        for f in x.chunks_mut(FRAME) {
            d.process(f);
        }
    }

    #[test]
    fn turns_down_sibilance() {
        let mut d = DeEsser::new(-42.0, DeEsser::DEFAULT_RATIO, DeEsser::DEFAULT_MAX_REDUCTION_DB);
        let input = sine(7000.0, -12.0, 48_000);
        let mut x = input.clone();
        run(&mut d, &mut x);
        let reduction = rms_db(&input[24_000..]) - rms_db(&x[24_000..]);
        // The high band is turned down by the max reduction; the 7 kHz tone is mostly in it.
        assert!(reduction > 3.0 && reduction < 9.0, "{reduction}");
    }

    #[test]
    fn leaves_voice_below_the_split_untouched() {
        let mut d = DeEsser::new(-42.0, DeEsser::DEFAULT_RATIO, DeEsser::DEFAULT_MAX_REDUCTION_DB);
        let input = sine(1000.0, -24.0, 48_000);
        let mut x = input.clone();
        run(&mut d, &mut x);
        assert_eq!(x, input);
    }

    #[test]
    fn reduction_follows_the_ratio_below_the_max() {
        // A 7 kHz tone just over the threshold: the reduction stays under the max.
        let mut gentle = DeEsser::new(-20.0, 2.0, 30.0);
        let mut steep = DeEsser::new(-20.0, 100.0, 30.0);
        let input = sine(7000.0, -16.0, 24_000);
        let (mut a, mut b) = (input.clone(), input.clone());
        run(&mut gentle, &mut a);
        run(&mut steep, &mut b);
        let (ra, rb) = (rms_db(&input[12_000..]) - rms_db(&a[12_000..]), rms_db(&input[12_000..]) - rms_db(&b[12_000..]));
        assert!(ra > 0.5 && rb > ra + 0.5, "{ra} {rb}");
    }
}
